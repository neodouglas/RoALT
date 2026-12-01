//! Moving accounts off a crowded server (`Settings.crowd_hop_pct`, 0: off). Every `EVERY_S` the
//! tracker loop hands `check` the clients that may be moved (`Tracker::crowd_candidates`: in a
//! public server of the game they were sent to, by a rule a crowded server goes against). Per
//! game, one account's cookie reads the server list from the emptiest up (`OccupancyAsc`, full ones
//! included), a page of 100 at a time, until each client's server is found or the list is past the
//! line (at most `MAX_PAGES`). A server at `pct`% of its seats or more, while the list has a roomier
//! one, is a strike (`Tracker::set_crowd`); `CROWD_STRIKES` in a row and `take_rejoins` hands the
//! client out as `Crowded`. `instances::rejoin` then moves it like a restart, to a server picked by
//! its batch's rule (Most empty when it had none) under the line, never the one it left. Only
//! HTTP, a few requests every two minutes while clients qualify: no polling of the clients.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{AppHandle, Manager};

use crate::App;
use crate::error::AppError;
use crate::launcher::target::is_uuid;
use crate::model::{GameServer, LaunchTarget, SameServer, ServerOrder};

/// How often the servers are looked at, in tracker ticks (seconds).
pub const EVERY_S: u64 = 120;
/// Pages of 100 servers read per game and check, at most.
const MAX_PAGES: usize = 4;
/// One check at a time: a slow network doesn't pile them up.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// A client whose server is looked at.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub account_id: i64,
    pub place_id: i64,
    pub job_id: String,
}

/// The game a client was sent to, when it is a public one (a game or one of its servers).
pub fn target_place(target: &LaunchTarget) -> Option<i64> {
    match target {
        LaunchTarget::Place { place_id, .. } | LaunchTarget::Server { place_id, .. } => Some(*place_id),
        _ => None,
    }
}

/// The rule a client is moved by when its server gets crowded (pure): its batch's (Most empty,
/// Closest, Random), or Most empty for one sent to a game with no batch rule. None: it isn't moved,
/// it wants a full server (Most full), its own private one, or the one server it was sent to.
pub fn hop_mode(target: &LaunchTarget, spread: Option<SameServer>) -> Option<SameServer> {
    match (spread, target) {
        (Some(m @ (SameServer::MostEmpty | SameServer::Closest | SameServer::RandomPublic)), _) => Some(m),
        (Some(_), _) => None,
        (None, LaunchTarget::Place { .. }) => Some(SameServer::MostEmpty),
        (None, _) => None,
    }
}

/// `playing` of `max` seats is at `pct`% or more (pure).
pub fn is_crowded(playing: i32, max: i32, pct: u8) -> bool {
    max > 0 && i64::from(playing) * 100 >= i64::from(pct) * i64::from(max)
}

/// A server a moved client may go to (pure): a public one under the line with a spare seat.
pub fn roomy(s: &GameServer, pct: u8) -> bool {
    is_uuid(&s.id) && s.playing >= 0 && i64::from(s.playing) + 2 <= i64::from(s.max_players) && !is_crowded(s.playing, s.max_players, pct)
}

/// Whether `job` is crowded (pure), from the servers read so far, emptiest first. Some(true): at
/// `pct`% or more while another server is roomy; Some(false): not, or no roomier one to go to;
/// None: not known (yet: more pages may list it; or not listed at all: a reserved server, or shut down).
pub fn verdict(servers: &[GameServer], job: &str, pct: u8) -> Option<bool> {
    let other = || servers.iter().any(|s| !s.id.eq_ignore_ascii_case(job) && roomy(s, pct));
    match servers.iter().find(|s| s.id.eq_ignore_ascii_case(job)) {
        Some(me) => Some(is_crowded(me.playing, me.max_players, pct) && other()),
        // Not listed yet, and the list is past the line already: it holds at least as many.
        None => servers.last().filter(|l| is_crowded(l.playing, l.max_players, pct)).map(|_| other()),
    }
}

/// One look at the candidates' servers, on the async runtime; the result goes to the tracker.
pub fn check(app: &AppHandle, pct: u8, skip: Vec<String>) {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let s = app.state::<App>();
        let found = look(&s, pct, &skip).await;
        if !found.is_empty() {
            s.tracker.set_crowd(&found);
        }
        RUNNING.store(false, Ordering::Relaxed);
    });
}

async fn look(s: &App, pct: u8, skip: &[String]) -> Vec<(String, String, Option<bool>)> {
    let mut by_place: BTreeMap<i64, Vec<Candidate>> = BTreeMap::new();
    for c in s.tracker.crowd_candidates(skip, crate::commands::now_ms()) {
        by_place.entry(c.place_id).or_default().push(c);
    }
    if by_place.is_empty() || crate::network::blocked(s).is_some() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (place, list) in by_place {
        let servers = read(s, &list, place, pct).await;
        for c in list {
            let v = servers.as_ref().and_then(|servers| verdict(servers, &c.job_id, pct));
            if v == Some(true) {
                log::info!("instance {}: server {} of place {place} is {pct}% full or more", c.id, c.job_id);
            }
            out.push((c.id, c.job_id, v));
        }
    }
    out
}

/// The servers of `place`, emptiest first, as far as needed for `list`; None when they can't be read.
async fn read(s: &App, list: &[Candidate], place: i64, pct: u8) -> Option<Vec<GameServer>> {
    // Any of the accounts there whose cookie reads.
    let (account, cookie) = list.iter().find_map(|c| crate::launcher::account_cookie(s, c.account_id).ok().map(|k| (c.account_id, k)))?;
    let (mut servers, mut cursor) = (Vec::new(), None::<String>);
    for _ in 0..MAX_PAGES {
        let page = match s.api.servers_public(account, Some(&cookie), place, ServerOrder::OccupancyAsc, false, 100, cursor.as_deref()).await {
            Ok(p) => p,
            // Roblox refused that order for this account: no way to tell, this time.
            Err(AppError::Invalid(e)) => {
                log::debug!("crowded servers: place {place} can't be read emptiest first: {e}");
                return None;
            }
            Err(e) => {
                log::debug!("crowded servers: servers of place {place} could not be read: {e}");
                return (!servers.is_empty()).then_some(servers);
            }
        };
        servers.extend(page.servers);
        cursor = page.next_cursor.filter(|c| !c.is_empty());
        if cursor.is_none() || list.iter().all(|c| verdict(&servers, &c.job_id, pct).is_some()) {
            break;
        }
    }
    Some(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: &str, playing: i32, max: i32) -> GameServer {
        GameServer { id: id.into(), playing, max_players: max, fps: None, ping: None, friend_count: None }
    }

    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";
    const C: &str = "33333333-3333-4333-8333-333333333333";

    #[test]
    fn crowded_from_the_line_up() {
        assert!(!is_crowded(15, 20, 80));
        assert!(is_crowded(16, 20, 80));
        assert!(is_crowded(20, 20, 100));
        assert!(!is_crowded(19, 20, 100));
        assert!(!is_crowded(5, 0, 80), "no seats known: never");
    }

    #[test]
    fn verdict_needs_a_roomier_server() {
        let list = [server(B, 2, 20), server(C, 9, 20), server(A, 17, 20)];
        assert_eq!(verdict(&list, A, 80), Some(true));
        assert_eq!(verdict(&list, &A.to_uppercase(), 80), Some(true), "job ids compare without case");
        assert_eq!(verdict(&list, C, 80), Some(false));
        assert_eq!(verdict(&[server(B, 18, 20), server(A, 19, 20)], A, 80), Some(false), "nowhere roomier to go");
    }

    #[test]
    fn verdict_from_a_list_past_the_line() {
        let page = [server(B, 1, 20), server(C, 16, 20)];
        assert_eq!(verdict(&page, A, 80), Some(true), "not listed yet: at least 16");
        let low = [server(B, 1, 20), server(C, 3, 20)];
        assert_eq!(verdict(&low, A, 80), None, "more pages to read, or not listed at all");
        assert_eq!(verdict(&[], A, 80), None);
    }

    #[test]
    fn hop_mode_follows_the_batch() {
        let place = LaunchTarget::Place { place_id: 1, launch_data: None };
        let job = LaunchTarget::Server { place_id: 1, job_id: A.into() };
        assert_eq!(hop_mode(&place, None), Some(SameServer::MostEmpty));
        assert_eq!(hop_mode(&job, None), None, "a server picked by hand stays");
        assert_eq!(hop_mode(&job, Some(SameServer::Closest)), Some(SameServer::Closest));
        assert_eq!(hop_mode(&job, Some(SameServer::MostFull)), None);
        assert_eq!(hop_mode(&LaunchTarget::FollowUser { user_id: 1 }, None), None);
    }

    #[test]
    fn roomy_leaves_out_crowded_and_full() {
        assert!(roomy(&server(A, 5, 20), 80));
        assert!(!roomy(&server(A, 16, 20), 80));
        assert!(!roomy(&server(A, 19, 20), 100), "no spare seat");
        assert!(!roomy(&server("not-a-guid", 1, 20), 80));
    }
}
