//! Bulk launch: one batch at a time, strictly one account after another.
//!
//! The runner, per batch:
//! 1. Same server (both modes): resolve the target with the first account's cookie
//!    (`super::resolve`); a `Join::Game` means a public game. Any other `Join` (a job, a
//!    private server, a user) already is one server: same-server is ignored. A target that
//!    can't be resolved here: ignored, with a note.
//!    `PickFirst`: `pick_server` reads one page of the place's servers (Recommended, 100, full
//!    ones left out, first account's cookie; OccupancyDesc if Roblox refuses Recommended) and
//!    `choose_server` picks one; every account is
//!    sent there as `LaunchTarget::Server { place_id, job_id }` (launch data is dropped,
//!    RequestGameJob has none). No server with room, or no list → `FollowFirst`, with a note.
//!    `FollowFirst`: the first account that starts a client launches with the target as given;
//!    its server is read from its tracked instance (`Instance.job_id`, up to 90 s), else from
//!    its own presence (its own cookie, `game_id`); the rest are sent there. Not found → the
//!    rest launch with the target as given, with a note.
//!    Spreading (`OwnPrivate`, `RandomPublic`, `Closest`, `MostFull`, `MostEmpty`): one page of
//!    the place's public servers (`BestLatency` for `Closest`, by player count for `MostFull` and
//!    `MostEmpty`, else Recommended and shuffled), each with room for one more and a spare seat
//!    (`spread_list`). Each account, once before its launch, gets
//!    a private server it owns (`OwnPrivate`: its first page of private servers, its cookie),
//!    else the next public server, else the target as given (with a note).
//! 2. Per account: stage `Ticket`, then `commands::launch_tracked`, then `Starting` with its instance id; later stages
//!    mirror that instance (`stage_of`; a disconnect is `Done` for an account that allows it).
//! 3. Between launches: wait until the previous client is through signing in and joining (its
//!    instance left `starting` and `joining`, at most 30 s), then `delay_ms` ± 1 s (`jittered`).
//!    After the last launch, keep mirroring until every started client is in game or ended (at
//!    most 120 s), then `done = true`.
//!    Roblox refusing an account with a 403 (its ticket, or its client's sign-in: that client is
//!    closed) doubles the delay for the rest of the batch (`Pace`) and tries that account once
//!    more; a second 403 in a row stops the batch.
//!    Roblox wanting a human check (`AppError::Challenge` at the ticket) fails only that account
//!    and slows the batch like a 403, without a retry; a second refusal or check in a row stops it.
//!    A human check inside a started client fails only its item, and its client stays open for it.
//! 4. Stops: `AppError::Locked` (the vault locked mid-batch), multi-instance turned off mid-batch,
//!    or an instance note saying it signed in as another account → that item `Failed`, the rest
//!    `Cancelled`, `stopped` says why and what to do. An account removed, replaced (same id, another
//!    user), signed out (Invalid) or found Challenged mid-batch fails only its item.
//!    `CookieInvalid` and other errors fail only that item; the batch goes on. Cancel stops
//!    after the current step (never mid-launch): the rest `Cancelled`, `stopped = "Cancelled"`.
//!    A stopped batch is done at once (its started clients stay in the instances list).
//! 5. Every change emits `bulk://progress` with the whole `BulkProgress`, and `Bulk` keeps the
//!    latest copy for `bulk_current`.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;

use super::Join;
use super::target::is_uuid;
use crate::App;
use crate::error::{AppError, Result};
use crate::instances::rejoin::backoff;
use crate::instances::{auth_failed, challenged, wrong_account};
use crate::network::with_vpn_hint;
use crate::roblox_api::types::UserPresence;
use crate::model::{
    AccountStatus, AccountSummary, BulkItem, BulkProgress, BulkRequest, BulkStage, GameServer, Instance,
    InstanceState, LaunchTarget, PrivateServer, SameServer, ServerOrder,
};
use crate::vault::Secret;

const EVENT: &str = "bulk://progress";
const MIN_DELAY: u32 = 2_000;
const MAX_DELAY: u32 = 60_000;
fn cancelled() -> String {
    tr!("Cancelled")
}
fn rejoining() -> String {
    tr!("A rejoin is in progress, try again in a moment.")
}
fn launching() -> String {
    tr!("Another launch is in progress, try again in a moment.")
}
/// How often a wait looks at the clients and the cancel flag.
const TICK: Duration = Duration::from_millis(500);
const BIND_WAIT: Duration = Duration::from_secs(30);
const FOLLOW_WAIT: Duration = Duration::from_secs(90);
const SETTLE_WAIT: Duration = Duration::from_secs(120);
/// For a client closed after a 403 to count as gone, so that its account can launch again.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// How long a 403 from Roblox keeps launches slower when nothing has got through since.
const REFUSAL_LASTS: Duration = Duration::from_secs(10 * 60);

/// The running or last batch.
pub struct Bulk {
    inner: Mutex<Option<Batch>>,
    /// Auto-rejoins closing or launching (set and checked under `inner`'s lock, so a batch and
    /// a rejoin never overlap).
    rejoining: AtomicUsize,
    /// Launches in flight (`commands::launch_tracked`).
    launches: AtomicUsize,
    /// When the last launch was let through (`cooldown`).
    last_launch: Mutex<Option<Instant>>,
    /// Bumped by Kill all (`kill`): a launch or rejoin that saw another value stops.
    kills: AtomicU64,
    /// Roblox's 403s since a client last reached a game, and the last one's time.
    refusals: Mutex<(u32, Option<Instant>)>,
}

/// A launch slot taken by `cooldown`; give it back with `release` when no client started.
pub struct Slot {
    at: Instant,
    prev: Option<Instant>,
}

/// Holds a count of `Bulk` up while alive.
pub struct Busy<'a>(&'a AtomicUsize);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn busy(n: &AtomicUsize) -> Busy<'_> {
    n.fetch_add(1, Ordering::SeqCst);
    Busy(n)
}

struct Batch {
    progress: BulkProgress,
    cancel: Arc<AtomicBool>,
}

impl Bulk {
    pub fn new() -> Bulk {
        Bulk {
            inner: Mutex::new(None),
            rejoining: AtomicUsize::new(0),
            launches: AtomicUsize::new(0),
            last_launch: Mutex::new(None),
            kills: AtomicU64::new(0),
            refusals: Mutex::new((0, None)),
        }
    }

    /// Roblox refused a launch with a 403, from any path: the next ones of any path wait longer.
    pub fn refused(&self) {
        let mut r = self.refusals.lock().unwrap_or_else(|e| e.into_inner());
        *r = (r.0.saturating_add(1), Some(Instant::now()));
    }

    /// A client reached a game: launches go at their usual pace again.
    pub fn got_through(&self) {
        *self.refusals.lock().unwrap_or_else(|e| e.into_inner()) = (0, None);
    }

    /// The time between launches for a delay of `delay_ms`: doubled per recent 403 (`refused`), up to
    /// the most a delay can be, less the jitter's second, so a batch's own jittered wait never adds to it.
    pub fn launch_gap(&self, delay_ms: u32, now: Instant) -> Duration {
        let (n, at) = *self.refusals.lock().unwrap_or_else(|e| e.into_inner());
        let n = if at.is_some_and(|t| now.duration_since(t) < REFUSAL_LASTS) { n } else { 0 };
        let wanted = if n > 0 { backoff(delay_ms, n).min(MAX_DELAY) } else { delay_ms };
        Duration::from_millis(u64::from(wanted.saturating_sub(1_000)))
    }

    /// The launch cooldown: reserves the next launch slot at least `gap` after the last one and
    /// returns how long to wait for it (zero when the gap already passed). Every launch takes a
    /// slot (`commands::launch_tracked`), so launches from any path are spaced out.
    pub fn cooldown(&self, gap: Duration) -> (Duration, Slot) {
        self.reserve(Instant::now(), gap)
    }

    fn reserve(&self, now: Instant, gap: Duration) -> (Duration, Slot) {
        let mut last = self.last_launch.lock().unwrap_or_else(|e| e.into_inner());
        let at = last.map_or(now, |l| (l + gap).max(now));
        let prev = last.replace(at);
        (at - now, Slot { at, prev })
    }

    /// Gives back a slot whose launch failed before its client started, unless a later launch
    /// already queued behind it.
    pub fn release(&self, slot: Slot) {
        let mut last = self.last_launch.lock().unwrap_or_else(|e| e.into_inner());
        if *last == Some(slot.at) {
            *last = slot.prev;
        }
    }

    /// Panic button: the running batch (if any) stops after its current step, and launches or
    /// rejoins in flight stop at their next check (`kills`).
    pub fn kill(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
        if let Some(b) = self.batch().as_ref() {
            b.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// How many times Kill all was pressed.
    pub fn kills(&self) -> u64 {
        self.kills.load(Ordering::SeqCst)
    }

    /// A copy of the running or last batch.
    pub fn current(&self) -> Option<BulkProgress> {
        self.batch().as_ref().map(|b| b.progress.clone())
    }

    /// A batch is still running.
    pub fn running(&self) -> bool {
        self.batch().as_ref().is_some_and(|b| !b.progress.done)
    }

    /// Marks an auto-rejoin in flight until the guard drops; None while a batch runs.
    pub fn begin_rejoin(&self) -> Option<Busy<'_>> {
        let batch = self.batch();
        (!batch.as_ref().is_some_and(|b| !b.progress.done)).then(|| busy(&self.rejoining))
    }

    /// Marks a launch in flight until the guard drops.
    pub fn begin_launch(&self) -> Busy<'_> {
        busy(&self.launches)
    }

    /// Why a single launch can't start now: a batch or an auto-rejoin is running.
    pub fn check_single_launch(&self) -> Result<()> {
        if self.running() {
            Err(AppError::Invalid(tr!("A batch is still running.")))
        } else if self.rejoining.load(Ordering::SeqCst) > 0 {
            Err(AppError::Invalid(rejoining()))
        } else {
            Ok(())
        }
    }

    /// Starts a single launch (button, tray): refused while a batch, an auto-rejoin or another
    /// launch runs, so launches go one at a time. In flight until the guard drops.
    pub fn begin_single_launch(&self) -> Result<Busy<'_>> {
        self.check_single_launch()?;
        // Taken atomically, so two launches asked for at once can't both start.
        self.launches.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).map_err(|_| AppError::Invalid(launching()))?;
        Ok(Busy(&self.launches))
    }

    /// A batch, launch or auto-rejoin is running.
    pub fn any_busy(&self) -> bool {
        self.running() || self.rejoining.load(Ordering::SeqCst) > 0 || self.launches.load(Ordering::SeqCst) > 0
    }

    /// Asks the running batch to stop after its current step. `NotFound` when `batch_id` isn't
    /// the current batch; Ok (no-op) when it already finished.
    pub fn cancel(&self, batch_id: &str) -> Result<()> {
        match self.batch().as_ref() {
            Some(b) if b.progress.batch_id == batch_id => {
                b.cancel.store(true, Ordering::SeqCst);
                Ok(())
            }
            _ => Err(AppError::NotFound),
        }
    }

    fn batch(&self) -> MutexGuard<'_, Option<Batch>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for Bulk {
    fn default() -> Self {
        Self::new()
    }
}

/// Validates `req` and starts the runner (module docs) on the async runtime; returns the new
/// batch id (a UUID). Fails before anything starts when:
/// - `account_ids` is empty or has duplicates → `Invalid`;
/// - an id isn't a stored account with a valid cookie → `Invalid("<name> can't launch: ...")`
///   (`NotFound` for an unknown id);
/// - a batch is still running → `Invalid("A batch is already running.")`;
/// - an auto-rejoin is closing or launching → `Invalid("A rejoin is in progress, ...")`;
/// - an account already has a client starting, joining or in game → `Invalid`;
/// - more than one account while multi-instance isn't active (after trying to take it, see
///   `commands::retake_multi`) → `Invalid("Turn on multi-instance to launch several accounts.")`
///   or the lock's own message when Roblox is running;
/// - the vault is locked → `Locked`.
///
/// `delay_ms` is clamped to 2 000..=60 000.
pub fn start(app: AppHandle, mut req: BulkRequest) -> Result<String> {
    req.fps_cap = crate::commands::launch_fps(req.fps_cap)?;
    let s = app.state::<App>();
    let ids = &req.account_ids;
    if ids.is_empty() {
        return Err(AppError::Invalid(tr!("Pick at least one account.")));
    }
    if ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id)) {
        return Err(AppError::Invalid(tr!("An account is in the list twice.")));
    }
    if s.vault.is_locked() {
        return Err(AppError::Locked);
    }
    if s.update.installing() {
        return Err(AppError::Invalid(crate::commands::installing()));
    }
    let mut accounts = Vec::with_capacity(ids.len());
    // The ones the window layout places: the accounts the user plays (full quality) keep their window.
    let played = crate::instances::limits::played(&s);
    let mut laid_out = Vec::new();
    for &id in ids {
        let a = s.db.effective(id)?;
        if !played.contains(&id) {
            laid_out.push(id);
        }
        let name = name_of(&a);
        if let Some(why) = cant_launch(a.status) {
            return Err(AppError::Invalid(tr!("{name} can't launch: {why}", name = name, why = why)));
        }
        if s.tracker.has_live_client(id) {
            return Err(AppError::Invalid(tr!("{name} is already running. Untick it or close its client first.", name = name)));
        }
        accounts.push(Account { id, user_id: a.user_id, name, allow_disconnect: a.allow_disconnect });
    }
    if ids.len() > 1 && !s.multi.is_active() {
        let v = s.db.settings()?;
        if !v.multi_instance {
            return Err(AppError::Invalid(tr!("Turn on multi-instance to launch several accounts.")));
        }
        s.multi.enable()?;
    }

    let progress = new_progress(Uuid::new_v4().to_string(), &req, &accounts);
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut batch = s.bulk.batch();
        if batch.as_ref().is_some_and(|b| !b.progress.done) {
            return Err(AppError::Invalid(tr!("A batch is already running.")));
        }
        if s.bulk.rejoining.load(Ordering::SeqCst) > 0 {
            return Err(AppError::Invalid(rejoining()));
        }
        let last = batch.replace(Batch { progress: progress.clone(), cancel: cancel.clone() });
        // After registering: an install starting now sees this batch, one already running is seen here.
        if s.update.installing() {
            *batch = last;
            return Err(AppError::Invalid(crate::commands::installing()));
        }
    }
    // Layout slots up front, in list order: clients reach a game in whatever order they load.
    if s.db.settings().is_ok_and(|v| v.window_layout != crate::model::WindowLayout::Off) {
        s.tracker.reserve_slots(&laid_out, true);
    }
    let _ = app.emit(EVENT, &progress);
    s.remote.notify_bulk_progress(progress.clone());
    log::info!("bulk batch {}: {} account(s)", progress.batch_id, accounts.len());
    let run = Run { app: app.clone(), batch_id: progress.batch_id.clone(), cancel, accounts };
    tauri::async_runtime::spawn(run.run(req));
    Ok(progress.batch_id)
}

/// The fullest server that still fits `n` more players with one seat to spare; else the
/// fullest that fits exactly; None when none fits. Ids that aren't GUIDs are skipped.
pub fn choose_server(servers: &[GameServer], n: usize) -> Option<String> {
    let n = i64::try_from(n).ok()?;
    let fullest = |spare: i64| {
        servers
            .iter()
            .filter(|s| is_uuid(&s.id) && s.playing >= 0)
            .filter(|s| i64::from(s.playing) + n + spare <= i64::from(s.max_players))
            .min_by_key(|s| std::cmp::Reverse(s.playing))
    };
    fullest(1).or_else(|| fullest(0)).map(|s| s.id.clone())
}

/// `delay_ms` (clamped 2 000..=60 000) plus a random ±1 s, never below 1 s.
pub fn jittered(delay_ms: u32) -> Duration {
    let jitter = (Uuid::new_v4().as_u128() % 2_001) as i64 - 1_000;
    let ms = i64::from(delay_ms.clamp(MIN_DELAY, MAX_DELAY)) + jitter;
    Duration::from_millis(ms.max(1_000) as u64)
}

/// The batch stage a started client is at: `starting` → `Starting`, `joining` → `Joining`,
/// `inGame` → `InGame`, `disconnected` → `Done` when its account allows disconnects, else
/// `Failed` with the instance's note (or "Disconnected"); `exited` → `Failed` with the note
/// (or "Closed").
pub fn stage_of(instance: &Instance, allow_disconnect: bool) -> BulkStage {
    let failed = |default: fn() -> String| BulkStage::Failed { message: instance.note.clone().unwrap_or_else(default) };
    match instance.state {
        InstanceState::Starting => BulkStage::Starting,
        InstanceState::Joining => BulkStage::Joining,
        InstanceState::InGame => BulkStage::InGame,
        InstanceState::Disconnected if allow_disconnect => BulkStage::Done,
        InstanceState::Disconnected => failed(|| tr!("Disconnected")),
        InstanceState::Exited => failed(crate::instances::closed),
    }
}

/// How a batch answers Roblox's 403s (pure). ponytail: only this batch slows down, not the launches
/// and rejoins after it; a shared cooldown if logs show those get refused too.
#[derive(Default)]
struct Pace {
    /// Refusals so far: the delay stays doubled for each.
    refusals: u32,
    /// Refusals since an account last got through.
    in_a_row: u32,
}

impl Pace {
    fn delay(&self, delay_ms: u32) -> u32 {
        backoff(delay_ms, self.refusals)
    }

    /// One more refusal; true when the batch has to stop.
    fn refused(&mut self) -> bool {
        self.refusals += 1;
        self.in_a_row += 1;
        self.in_a_row >= 2
    }

    fn got_through(&mut self) {
        self.in_a_row = 0;
    }
}

/// One account of a batch, as the runner needs it.
struct Account {
    id: i64,
    user_id: i64,
    name: String,
    allow_disconnect: bool,
}

/// A running batch: owns nothing but its id; progress lives in `App.bulk`.
struct Run {
    app: AppHandle,
    batch_id: String,
    cancel: Arc<AtomicBool>,
    accounts: Vec<Account>,
}

impl Run {
    async fn run(self, req: BulkRequest) {
        let stop = match self.launch_all(&req).await {
            Some(why) => Some(why),
            None => self.wait(SETTLE_WAIT, || self.progress().is_none_or(|p| settled(&p))).await,
        };
        if let Some(why) = &stop {
            log::warn!("bulk batch {} stopped early: {why}", self.batch_id);
        }
        // Accounts that never started give their layout slots up; a Fit grid closes up. Before `done`:
        // a batch started after that must not have its own up-front slots cleared by this one.
        crate::instances::layout_batch_done(&self.app);
        self.update(|p| {
            if let Some(why) = stop {
                halt(p, why);
            }
            p.done = true;
        });
        if let Some(p) = self.progress().filter(|p| p.batch_id == self.batch_id) {
            crate::discord::batch_done(&self.app, &p);
        }
    }

    /// Every launch in order; `Some(why)` when the batch has to stop.
    async fn launch_all(&self, req: &BulkRequest) -> Option<String> {
        let (mut server, mut follow, mut spread) = (None, None, None);
        if req.same_server.spreads() {
            self.set_stage(0, BulkStage::Ticket);
            spread = self.spread(req).await;
        } else if req.same_server != SameServer::Off {
            self.set_stage(0, BulkStage::Ticket);
            (server, follow) = self.same_server(req).await;
            if let Some(found) = &server {
                self.update(|p| p.job_id = Some(found.1.clone()));
            }
        }
        let mut pace = Pace::default();
        for (i, a) in self.accounts.iter().enumerate() {
            if i > 0
                && let Some(why) = self.wait(jittered(pace.delay(req.delay_ms)), || false).await
            {
                return Some(why);
            }
            if self.cancel.load(Ordering::SeqCst) {
                return Some(cancelled());
            }
            let s = self.app.state::<App>();
            if i > 0 && !s.multi.is_active() {
                return Some(tr!("Multi-instance was turned off. Turn it on."));
            }
            // Ids are reused: the account picked must still be this one, with a valid cookie.
            match s.db.account(a.id) {
                Ok(x) if x.user_id == a.user_id => {
                    if let Some(why) = cant_launch(x.status) {
                        log::debug!("bulk batch {}: account {} can't launch: {why}", self.batch_id, a.id);
                        self.set_stage(i, BulkStage::Failed { message: why });
                        continue;
                    }
                }
                r => {
                    if let Some(e) = r.as_ref().err().filter(|e| !matches!(e, AppError::NotFound)) {
                        log::warn!("bulk batch {}: account {} could not be read: {e}", self.batch_id, a.id);
                    }
                    self.set_stage(i, BulkStage::Failed { message: tr!("Removed during the batch") });
                    continue;
                }
            }

            self.set_stage(i, BulkStage::Ticket);
            // Once per account: a retry after a 403 must not take a second server.
            let target = match spread.as_mut() {
                Some(sp) => self.spread_target(a, sp, req).await,
                None => target_for(&req.target, server.as_ref()),
            };
            loop {
                self.set_stage(i, BulkStage::Ticket);
                let refused = match crate::commands::launch_tracked(&self.app, &s, a.id, target.clone(), Some(req.delay_ms), req.fps_cap, true).await {
                    Ok((info, inst)) => {
                        // A rejoin or restart of this client picks its next server by the same rule.
                        if spread.is_some() && matches!(target, LaunchTarget::Server { .. }) {
                            s.tracker.set_spread(&inst.id, Some(req.same_server));
                        }
                        self.update(|p| {
                            p.items[i].instance_id = Some(inst.id.clone());
                            p.items[i].stage = BulkStage::Starting;
                            if p.note.is_none() {
                                p.note = info.warning;
                            }
                        });
                        let refused = |x: &Instance| x.note.as_deref().is_some_and(|n| n == auth_failed());
                        let through = || self.instance(&inst.id).is_none_or(|x| refused(&x) || !matches!(x.state, InstanceState::Starting | InstanceState::Joining));
                        if let Some(why) = self.wait(BIND_WAIT, through).await {
                            return Some(why);
                        }
                        if self.instance(&inst.id).is_some_and(|x| refused(&x)) {
                            if let Some(why) = self.close_refused(i, &inst.id).await {
                                return Some(why);
                            }
                            true
                        } else {
                            // The first client that gets through leads when the rest follow it.
                            if let Some(place_id) = follow.take() {
                                match self.followed(a, &inst.id, place_id).await {
                                    Err(why) => return Some(why),
                                    Ok(Some(found)) => {
                                        self.update(|p| p.job_id = Some(found.1.clone()));
                                        server = Some(found);
                                    }
                                    Ok(None) => self.note(tr!(
                                        "{name}'s server couldn't be read, so the rest were matched by Roblox on their own.",
                                        name = a.name
                                    )),
                                }
                            }
                            false
                        }
                    }
                    Err(e) => {
                        log::warn!("bulk batch {}: account {} failed: {e}", self.batch_id, a.id);
                        if !e.is_forbidden() {
                            self.set_stage(i, BulkStage::Failed { message: e.message() });
                            if matches!(e, AppError::Challenge) {
                                if pace.refused() {
                                    return Some(with_vpn_hint(tr!("Roblox wants human checks from several accounts in a row. Wait a few minutes.")));
                                }
                                break;
                            }
                            if let Some(why) = stop_reason(&e) {
                                return Some(why);
                            }
                        }
                        e.is_forbidden()
                    }
                };
                if !refused {
                    pace.got_through();
                    break;
                }
                if pace.refused() {
                    self.set_stage(i, BulkStage::Failed { message: auth_failed() });
                    return Some(with_vpn_hint(tr!("Roblox keeps refusing sign-ins (error 403). Wait a few minutes.")));
                }
                self.set_stage(i, BulkStage::Queued);
                self.note(with_vpn_hint(tr!("Roblox refused {name} (error 403). Trying it once more, with more time between launches.", name = a.name)));
                if let Some(why) = self.wait(jittered(pace.delay(req.delay_ms)), || false).await {
                    return Some(why);
                }
            }
        }
        None
    }

    /// Closes a client Roblox refused and waits until it counts as gone, so that its account can
    /// launch again. `Some(why)` when the batch has to stop meanwhile.
    async fn close_refused(&self, i: usize, id: &str) -> Option<String> {
        self.update(|p| p.items[i].instance_id = None);
        let s = self.app.state::<App>();
        if let Some((pid, started)) = s.tracker.mark_closing(id) {
            match tauri::async_runtime::spawn_blocking(move || crate::instances::process::close(pid, started, true, Duration::ZERO)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => log::warn!("could not close refused client {pid}: {e}"),
                Err(e) => log::warn!("close of refused client {pid} failed: {e}"),
            }
        }
        self.wait(CLOSE_WAIT, || self.instance(id).is_none_or(|x| x.state == InstanceState::Exited)).await
    }

    /// The server everyone is sent to (`PickFirst`), or the place whose server the rest follow
    /// the first started client into (module docs, step 1).
    async fn same_server(&self, req: &BulkRequest) -> (Option<(i64, String)>, Option<i64>) {
        let Some((place_id, cookie)) = self.resolve_place(req).await else { return (None, None) };
        let s = self.app.state::<App>();
        let first = &self.accounts[0];
        if req.same_server == SameServer::FollowFirst {
            return (None, Some(place_id));
        }
        let n = self.accounts.len();
        let why = match pick_server(&s.api, first.id, &cookie, place_id, n).await {
            Ok(Some(job_id)) => return (Some((place_id, job_id)), None),
            Ok(None) => trn!(n, "No server had room for all {n} accounts", "No server had room for all {n} accounts"),
            Err(e) => tr!("The server list couldn't be read ({why})", why = e.message()),
        };
        self.note(tr!("{why}, so the rest follow the first account's server.", why = why));
        (None, Some(place_id))
    }

    /// The public game the target names, resolved with the first account's cookie, and that
    /// cookie. None when the target already names one server, or couldn't be checked (a note).
    async fn resolve_place(&self, req: &BulkRequest) -> Option<(i64, Secret)> {
        let s = self.app.state::<App>();
        let first = &self.accounts[0];
        let resolved = match super::account_cookie(&s, first.id) {
            Ok(cookie) => super::resolve(&s.api, first.id, &cookie, &req.target).await.map(|(join, _)| (join, cookie)),
            Err(e) => Err(e),
        };
        match resolved {
            Ok((Join::Game { place_id, .. }, cookie)) => Some((place_id, cookie)),
            Ok(_) => None,
            Err(e) => {
                self.note(tr!("The target couldn't be checked ({why}), so each account joins on its own.", why = e.message()));
                None
            }
        }
    }

    /// The game and the public servers a spreading batch hands out (module docs, step 1).
    async fn spread(&self, req: &BulkRequest) -> Option<Spread> {
        let (place_id, cookie) = self.resolve_place(req).await?;
        let s = self.app.state::<App>();
        let order = order_for(req.same_server);
        let public = match server_page(&s.api, self.accounts[0].id, &cookie, place_id, order).await {
            Ok(list) => fresh_first(spread_list(list, req.same_server), &self.recent_servers(place_id)),
            Err(e) => {
                self.note(tr!("The server list couldn't be read ({why}), so accounts were matched by Roblox on their own.", why = e.message()));
                VecDeque::new()
            }
        };
        Some(Spread { place_id, public })
    }

    /// The servers of the game the user's accounts are in now or joined in the last hour: a
    /// spreading batch hands those out last (`fresh_first`). Unreadable history counts as none.
    fn recent_servers(&self, place_id: i64) -> HashSet<String> {
        recent_servers(&self.app.state::<App>(), place_id)
    }

    /// One account's server in a spreading batch: a private server it owns (`OwnPrivate`), else
    /// the next public one, else the target as given.
    async fn spread_target(&self, a: &Account, sp: &mut Spread, req: &BulkRequest) -> LaunchTarget {
        if req.same_server == SameServer::OwnPrivate {
            match self.own_private(a, sp.place_id).await {
                Some(access_code) => return LaunchTarget::PrivateAccess { place_id: sp.place_id, access_code },
                None => self.note(tr!("{name} has no private server of this game, so it joins a public one.", name = a.name)),
            }
        }
        match sp.public.pop_front() {
            Some(job_id) => LaunchTarget::Server { place_id: sp.place_id, job_id },
            None => {
                self.note(tr!("Not enough servers with room were listed, so the rest were matched by Roblox on their own."));
                req.target.clone()
            }
        }
    }

    /// The access code of a private server `a` owns of `place_id`.
    async fn own_private(&self, a: &Account, place_id: i64) -> Option<String> {
        let s = self.app.state::<App>();
        let cookie = super::account_cookie(&s, a.id)
            .inspect_err(|e| log::warn!("bulk batch {}: cookie of account {} could not be read: {e}", self.batch_id, a.id))
            .ok()?;
        // shortcut: first page of the list only, enough unless an account owns a page's worth of servers of one game.
        match s.api.private_servers(a.id, &cookie, place_id, None).await {
            Ok(page) if !page.join_restricted => own_server(&page.servers, a.user_id),
            Ok(_) => None,
            Err(e) => {
                log::warn!("bulk batch {}: private servers of account {} could not be read: {e}", self.batch_id, a.id);
                None
            }
        }
    }

    /// The server the leading client went to: from its log (up to 90 s), else from its own
    /// presence, only when that shows it in game in `place_id`'s game (it may be playing
    /// something else elsewhere). `Err(why)` when the batch has to stop meanwhile.
    async fn followed(
        &self,
        a: &Account,
        instance_id: &str,
        place_id: i64,
    ) -> std::result::Result<Option<(i64, String)>, String> {
        let known = |i: Instance| i.job_id.is_some() || matches!(i.state, InstanceState::Disconnected | InstanceState::Exited);
        if let Some(why) = self.wait(FOLLOW_WAIT, || self.instance(instance_id).is_none_or(known)).await {
            return Err(why);
        }
        let inst = self.instance(instance_id);
        if let Some(found) = inst.as_ref().and_then(|i| server_of(i.place_id, i.job_id.as_deref())) {
            return Ok(Some(found));
        }
        let s = self.app.state::<App>();
        let cookie = match super::account_cookie(&s, a.id) {
            Ok(cookie) => cookie,
            Err(e) => {
                log::warn!("bulk batch {}: cookie of account {} could not be read: {e}", self.batch_id, a.id);
                return Ok(None);
            }
        };
        let rows = s.api.presence(a.id, &cookie, &[a.user_id]).await.unwrap_or_default();
        Ok(rows.iter().find(|p| p.user_id == a.user_id).and_then(|p| presence_server(p, place_id)))
    }

    /// Mirrors the started clients until `done()` or `max`; `Some(why)` on cancel or when a
    /// client signed in as another account.
    async fn wait(&self, max: Duration, done: impl Fn() -> bool) -> Option<String> {
        let end = Instant::now() + max;
        loop {
            if let Some(why) = self.mirror() {
                return Some(why);
            }
            if self.cancel.load(Ordering::SeqCst) {
                return Some(cancelled());
            }
            let left = end.saturating_duration_since(Instant::now());
            if done() || left.is_zero() {
                return None;
            }
            tokio::time::sleep(left.min(TICK)).await;
        }
    }

    /// Every started client's state into its item; `Some(why)` when one must stop the batch.
    fn mirror(&self) -> Option<String> {
        let s = self.app.state::<App>();
        let mut stop = None;
        self.update(|p| {
            for (item, a) in p.items.iter_mut().zip(&self.accounts) {
                match item.instance_id.as_deref().map(|id| s.tracker.get(id)) {
                    Some(Some(inst)) => {
                        let why = mirror_item(item, &inst, a);
                        stop = stop.take().or(why);
                    }
                    // Only ended entries leave the tracker (Clear ended, pruning).
                    Some(None) => gone(item),
                    None => {}
                }
            }
        });
        stop
    }

    fn instance(&self, id: &str) -> Option<Instance> {
        self.app.state::<App>().tracker.get(id)
    }

    fn progress(&self) -> Option<BulkProgress> {
        self.app.state::<App>().bulk.current()
    }

    fn set_stage(&self, i: usize, stage: BulkStage) {
        self.update(|p| p.items[i].stage = stage);
    }

    /// Keeps the first note.
    fn note(&self, note: String) {
        log::info!("bulk batch {}: {note}", self.batch_id);
        self.update(|p| {
            p.note.get_or_insert(note);
        });
    }

    /// Changes this batch's progress and emits it when anything changed.
    fn update(&self, f: impl FnOnce(&mut BulkProgress)) {
        let s = self.app.state::<App>();
        let changed = {
            let mut batch = s.bulk.batch();
            let Some(b) = batch.as_mut().filter(|b| b.progress.batch_id == self.batch_id) else { return };
            let before = b.progress.clone();
            f(&mut b.progress);
            (b.progress != before).then(|| b.progress.clone())
        };
        if let Some(p) = changed {
            let _ = self.app.emit(EVENT, &p);
            self.app.state::<App>().remote.notify_bulk_progress(p);
        }
    }
}

/// The servers of `place_id`'s game the user's accounts are in now or joined in the last hour.
/// Unreadable history counts as none.
fn recent_servers(s: &App, place_id: i64) -> HashSet<String> {
    let since = crate::commands::now_ms() - RECENT_SERVER_MS;
    let mut recent: HashSet<String> = s
        .db
        .servers_since(place_id, since)
        .inspect_err(|e| log::debug!("server history of place {place_id} unreadable: {e}"))
        .unwrap_or_default()
        .into_iter()
        .collect();
    recent.extend(s.tracker.list().into_iter().filter(|i| i.state != InstanceState::Exited).filter_map(|i| i.job_id));
    recent
}

/// The server a relaunched client of a spreading batch goes to (`instances::rejoin`): the next
/// one `spread_list` gives for `mode` on a fresh page of `place_id`'s public servers, those the
/// user's accounts are in or were just in last (`fresh_first`), never `old` (the server it
/// left, which may be shut down or full by now). With `at_most` (a move off a crowded server,
/// `instances::crowd`), only servers that stay within that many players with it. None when no server with
/// room is listed or the list can't be read: the caller then lets Roblox match it.
pub(crate) async fn respread(s: &App, account_id: i64, place_id: i64, mode: SameServer, old: Option<&str>, at_most: Option<u32>) -> Option<String> {
    let order = order_for(mode);
    let cookie = super::account_cookie(s, account_id)
        .inspect_err(|e| log::warn!("relaunch: cookie of account {account_id} could not be read: {e}"))
        .ok()?;
    let mut list = server_page(&s.api, account_id, &cookie, place_id, order)
        .await
        .inspect_err(|e| log::warn!("relaunch: servers of place {place_id} could not be read: {e}"))
        .ok()?;
    if let Some(n) = at_most {
        list.retain(|s| crate::instances::crowd::roomy(s, n));
    }
    pick_respread(list, mode, &recent_servers(s, place_id), old)
}

/// The order a spreading batch in `mode` reads the server list in.
fn order_for(mode: SameServer) -> ServerOrder {
    match mode {
        SameServer::Closest => ServerOrder::BestLatency,
        SameServer::MostFull => ServerOrder::OccupancyDesc,
        SameServer::MostEmpty => ServerOrder::OccupancyAsc,
        _ => ServerOrder::Recommended,
    }
}

/// `respread`'s pick from a page of servers (pure).
pub fn pick_respread(servers: Vec<GameServer>, mode: SameServer, recent: &HashSet<String>, old: Option<&str>) -> Option<String> {
    let not_old = |id: &String| old.is_none_or(|o| !o.eq_ignore_ascii_case(id));
    fresh_first(spread_list(servers, mode), recent).into_iter().find(not_old)
}

/// One page of the place's servers (Recommended, full ones left out; the fullest first if
/// Roblox refuses Recommended for this account) and `choose_server`.
async fn pick_server(
    api: &crate::roblox_api::Client,
    account_id: i64,
    cookie: &Secret,
    place_id: i64,
    n: usize,
) -> Result<Option<String>> {
    Ok(choose_server(&server_page(api, account_id, cookie, place_id, ServerOrder::Recommended).await?, n))
}

/// The emptiest public server with room for one more that isn't `current`: where a moved client
/// hops to (`commands::instance_move`). Order-free, so a page in any order gives the same pick.
pub fn smallest_other(servers: &[GameServer], current: &str) -> Option<String> {
    servers
        .iter()
        .filter(|s| is_uuid(&s.id) && !s.id.eq_ignore_ascii_case(current) && s.playing >= 0 && s.playing < s.max_players)
        .min_by_key(|s| s.playing)
        .map(|s| s.id.clone())
}

/// One page of the place's servers in `order`, full ones left out; the fullest first if Roblox
/// refuses `order` for this account.
pub(crate) async fn server_page(
    api: &crate::roblox_api::Client,
    account_id: i64,
    cookie: &Secret,
    place_id: i64,
    order: ServerOrder,
) -> Result<Vec<GameServer>> {
    let list = |order| api.servers_public(account_id, Some(cookie), place_id, order, true, 100, None);
    let page = match list(order).await {
        Err(AppError::Invalid(_)) => list(ServerOrder::OccupancyDesc).await?,
        r => r?,
    };
    Ok(page.servers)
}

/// Where a spreading batch sends its accounts: the game, and the public servers not handed out yet.
struct Spread {
    place_id: i64,
    public: VecDeque<String>,
}

/// The public servers a spreading batch in `mode` hands out (pure): by player count for Most
/// full and Most empty (also when Roblox refused that order and sent the fullest first), shuffled
/// for Random and Own private, as listed for Closest.
pub fn spread_list(mut servers: Vec<GameServer>, mode: SameServer) -> VecDeque<String> {
    match mode {
        SameServer::MostFull => servers.sort_by_key(|s| std::cmp::Reverse(s.playing)),
        SameServer::MostEmpty => servers.sort_by_key(|s| s.playing),
        _ => {}
    }
    spread_servers(&servers, matches!(mode, SameServer::RandomPublic | SameServer::OwnPrivate))
}

/// How long a server one of the user's accounts joined stays "recent" for a spreading batch.
const RECENT_SERVER_MS: i64 = 3_600_000;

/// `servers` with the ones in `recent` moved to the end, each part in its order (pure): a
/// spreading batch fills servers the user's accounts haven't just been in first, and still uses
/// the others before leaving an account to Roblox's own matching.
pub fn fresh_first(servers: VecDeque<String>, recent: &HashSet<String>) -> VecDeque<String> {
    let is_recent = |id: &String| recent.iter().any(|r| r.eq_ignore_ascii_case(id));
    let (old, fresh): (Vec<String>, Vec<String>) = servers.into_iter().partition(is_recent);
    fresh.into_iter().chain(old).collect()
}

/// Public servers for a spreading batch, one per account: GUID ids with room for one more and a
/// spare seat, each once, in list order or shuffled.
pub fn spread_servers(servers: &[GameServer], shuffle: bool) -> VecDeque<String> {
    let mut seen = HashSet::new();
    let mut ids: Vec<String> = servers
        .iter()
        .filter(|s| is_uuid(&s.id) && s.playing >= 0 && i64::from(s.playing) + 2 <= i64::from(s.max_players))
        .filter(|s| seen.insert(s.id.as_str()))
        .map(|s| s.id.clone())
        .collect();
    if shuffle {
        ids.sort_by_cached_key(|_| Uuid::new_v4().as_u128());
    }
    ids.into()
}

/// The access code of a private server `user_id` owns and may join.
fn own_server(servers: &[PrivateServer], user_id: i64) -> Option<String> {
    servers.iter().filter(|p| p.owner_id == Some(user_id)).find_map(|p| p.access_code.clone())
}

/// A new batch: every account `Queued`, the delay clamped.
fn new_progress(batch_id: String, req: &BulkRequest, accounts: &[Account]) -> BulkProgress {
    let queued =
        |a: &Account| BulkItem { account_id: a.id, user_id: a.user_id, stage: BulkStage::Queued, instance_id: None };
    BulkProgress {
        batch_id,
        target: req.target.clone(),
        same_server: req.same_server,
        delay_ms: req.delay_ms.clamp(MIN_DELAY, MAX_DELAY),
        job_id: None,
        items: accounts.iter().map(queued).collect(),
        stopped: None,
        done: false,
        note: None,
    }
}

/// Alias, else display name, else username.
pub(crate) fn name_of(a: &AccountSummary) -> String {
    [&a.alias, &a.display_name, &a.username].into_iter().find(|n| !n.trim().is_empty()).cloned().unwrap_or_default()
}

/// Why an account can't be in a batch (None when its cookie is valid).
fn cant_launch(status: AccountStatus) -> Option<String> {
    match status {
        AccountStatus::Valid => None,
        AccountStatus::Invalid => Some(tr!("its cookie is no longer valid. Sign in to it again.")),
        AccountStatus::Challenged => Some(tr!("Roblox wants a human check. Sign in to it again.")),
        AccountStatus::Unknown => Some(tr!("its sign-in hasn't been checked yet. Check it first.")),
    }
}

/// A launch error that stops the batch (why and what to do); None when only that item fails.
/// A refusal for now (`Wait`: an update that would close the running clients, Roblox's
/// installer, a public network) refuses every account the same way, so it stops the rest too.
fn stop_reason(e: &AppError) -> Option<String> {
    match e {
        AppError::Locked => Some(tr!("The vault locked. Unlock it.")),
        AppError::Wait(why) => Some(why.clone()),
        _ => None,
    }
}

/// Mirrors one started client into its item; `Some(why)` when it signed in as another account.
/// A refused sign-in is `launch_all`'s to answer; a human check fails only its item.
fn mirror_item(item: &mut BulkItem, inst: &Instance, a: &Account) -> Option<String> {
    let name = &a.name;
    let why = match inst.note.as_deref() {
        Some(n) if n == auth_failed() || n == challenged() => {
            item.stage = BulkStage::Failed { message: n.to_owned() };
            return None;
        }
        Some(n) if n == wrong_account() => tr!(
            "{name}'s client signed in as another account. Close that client and turn on Settings > Protect \
             each client's sign-in.",
            name = name
        ),
        _ => {
            item.stage = stage_of(inst, a.allow_disconnect);
            return None;
        }
    };
    item.stage = BulkStage::Failed { message: inst.note.clone().unwrap_or_default() };
    Some(why)
}

/// A started client that left the tracker: it ended.
fn gone(item: &mut BulkItem) {
    if !matches!(item.stage, BulkStage::Failed { .. }) {
        item.stage = BulkStage::Failed { message: crate::instances::closed() };
    }
}

/// The leader's server from its own presence, only when it is in game in `place_id`'s game.
fn presence_server(p: &UserPresence, place_id: i64) -> Option<(i64, String)> {
    const IN_GAME: i64 = 2;
    let same_game = p.place_id == Some(place_id) || p.root_place_id == Some(place_id);
    if p.user_presence_type == IN_GAME && same_game { server_of(p.place_id, p.game_id.as_deref()) } else { None }
}

/// A server to send the rest to: a known place and a GUID job id.
fn server_of(place_id: Option<i64>, job_id: Option<&str>) -> Option<(i64, String)> {
    let job_id = job_id.filter(|j| is_uuid(j))?;
    Some((place_id.filter(|&p| p > 0)?, job_id.to_owned()))
}

/// What one account launches into: the shared server once known, else the target as given.
fn target_for(given: &LaunchTarget, server: Option<&(i64, String)>) -> LaunchTarget {
    match server {
        Some((place_id, job_id)) => LaunchTarget::Server { place_id: *place_id, job_id: job_id.clone() },
        None => given.clone(),
    }
}

/// Ends the batch early: what hasn't launched is `Cancelled`, `stopped` says why (and, when
/// something was cancelled for a reason, what to do next).
fn halt(p: &mut BulkProgress, why: String) {
    let mut cancelled = false;
    for item in &mut p.items {
        if matches!(item.stage, BulkStage::Queued | BulkStage::Ticket) {
            item.stage = BulkStage::Cancelled;
            cancelled = true;
        }
    }
    p.stopped = Some(match why.strip_suffix('.') {
        Some(s) if cancelled && why != self::cancelled() => tr!("{why}, then launch the accounts that were cancelled.", why = s),
        _ => why,
    });
}

/// Every started client is in game, done or ended.
fn settled(p: &BulkProgress) -> bool {
    p.items
        .iter()
        .filter(|i| i.instance_id.is_some())
        .all(|i| matches!(i.stage, BulkStage::InGame | BulkStage::Done | BulkStage::Failed { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The notes in English (tests run in English).
    const WRONG_ACCOUNT: &str = "Signed in as another account";
    const CHALLENGED: &str = "Roblox wants a human check";

    fn guid(n: u8) -> String {
        format!("aaaaaaaa-0000-4000-8000-0000000000{n:02}")
    }

    fn server(id: &str, playing: i32, max_players: i32) -> GameServer {
        GameServer { id: id.into(), playing, max_players, fps: None, ping: None, friend_count: None }
    }

    fn instance(state: InstanceState, note: Option<&str>) -> Instance {
        Instance {
            id: "i1".into(),
            account_id: 1,
            pid: 100,
            state,
            target: LaunchTarget::Place { place_id: 1818, launch_data: None },
            place_id: Some(1818),
            job_id: None,
            started_at: 0,
            ended_at: None,
            via_bootstrapper: false,
            note: note.map(Into::into),
            rejoins: 0,
            limits: Default::default(),
            anti_afk: true,
            afk_at: None,
            throttled: false,
            micro: false,
            fps_cap: None,
            relaunching: false,
            relaunch_problem: None,
            sign_in_problem: false,
            micro_size: None,
            applied_limits: Default::default(),
            held: false,
        }
    }

    fn accounts(ids: &[i64]) -> Vec<Account> {
        ids.iter().map(|&id| Account { id, user_id: id * 1_000, name: format!("A{id}"), allow_disconnect: false }).collect()
    }

    fn item(stage: BulkStage, started: bool) -> BulkItem {
        BulkItem { account_id: 1, user_id: 1, stage, instance_id: started.then(|| "i1".into()) }
    }

    fn failed(message: &str) -> BulkStage {
        BulkStage::Failed { message: message.into() }
    }

    #[test]
    fn choose_server_prefers_the_fullest_with_a_spare_seat() {
        let (a, b, c, d) = (guid(1), guid(2), guid(3), guid(4));
        // n = 3: b (33/35) doesn't fit; d (32/35) fits exactly; a (30/35) and c (20/35) have a spare seat.
        let list = [server(&c, 20, 35), server(&b, 33, 35), server(&d, 32, 35), server(&a, 30, 35)];
        assert_eq!(choose_server(&list, 3), Some(a.clone()));
        // No spare seat anywhere: the fullest exact fit.
        let exact = [server(&b, 33, 35), server(&d, 32, 35), server(&c, 31, 34)];
        assert_eq!(choose_server(&exact, 3), Some(d.clone()));
        // Nothing fits.
        assert_eq!(choose_server(&[server(&b, 33, 35), server(&a, 35, 35)], 3), None);
        assert_eq!(choose_server(&[], 1), None);
        // Duplicates (pages repeat servers) change nothing.
        assert_eq!(choose_server(&[server(&a, 30, 35), server(&c, 20, 35), server(&a, 30, 35)], 3), Some(a.clone()));
    }

    #[test]
    fn smallest_other_skips_the_current_and_full_ones() {
        let (a, b, c, d) = (guid(1), guid(2), guid(3), guid(4));
        // a is the current one (emptiest), b is full, "x" isn't a GUID: c (5) beats d (12).
        let list = [server(&d, 12, 20), server(&a, 1, 20), server(&b, 20, 20), server("x", 0, 20), server(&c, 5, 20)];
        assert_eq!(smallest_other(&list, &a), Some(c.clone()));
        assert_eq!(smallest_other(&list, &a.to_uppercase()), Some(c), "job ids compare without case");
        assert_eq!(smallest_other(&[server(&a, 1, 20), server(&b, 20, 20)], &a), None);
        assert_eq!(smallest_other(&[], &a), None);
    }

    #[test]
    fn spread_servers_hands_out_each_server_with_room_once() {
        let (a, b, c, d) = (guid(1), guid(2), guid(3), guid(4));
        let list = [
            server(&a, 10, 20),
            server(&b, 19, 20), // room for one, no spare seat
            server(&c, 0, 8),
            server(&a, 10, 20), // pages repeat servers
            server("not-a-guid", 1, 20),
            server(&guid(5), -1, 20),
            server(&d, 18, 20),
        ];
        let kept = [a.clone(), c.clone(), d.clone()];
        assert_eq!(spread_servers(&list, false), kept, "list order kept (Closest)");
        let mut shuffled: Vec<String> = spread_servers(&list, true).into();
        shuffled.sort();
        assert_eq!(shuffled, kept, "shuffled, the same servers");
        assert!(spread_servers(&[], true).is_empty());
    }

    #[test]
    fn spread_list_orders_by_player_count() {
        let (a, b, c, d) = (guid(1), guid(2), guid(3), guid(4));
        // Out of order, as a refused sort's fallback page would be; d (19/20) has no spare seat.
        let list = vec![server(&b, 10, 20), server(&a, 2, 20), server(&d, 19, 20), server(&c, 15, 20)];
        assert_eq!(spread_list(list.clone(), SameServer::MostEmpty), [a.clone(), b.clone(), c.clone()]);
        // Servers the user's accounts were just in go last, in their order; the rest keep theirs.
        let recent: HashSet<String> = [a.to_uppercase()].into();
        assert_eq!(fresh_first(spread_list(list.clone(), SameServer::MostEmpty), &recent), [b.clone(), c.clone(), a.clone()]);
        assert_eq!(fresh_first(spread_list(list.clone(), SameServer::MostEmpty), &HashSet::new()), [a.clone(), b.clone(), c.clone()]);
        assert_eq!(spread_list(list.clone(), SameServer::MostFull), [c.clone(), b.clone(), a.clone()]);
        assert_eq!(spread_list(list, SameServer::Closest), [b, a, c], "Closest keeps the list's order");
    }

    #[test]
    fn a_relaunch_follows_its_batchs_rule_and_leaves_its_old_server() {
        let (a, b, c) = (guid(1), guid(2), guid(3));
        let list = vec![server(&b, 10, 20), server(&a, 2, 20), server(&c, 15, 20)];
        let none = HashSet::new();
        // Most empty: the emptiest server, but never the one it left (any case).
        assert_eq!(pick_respread(list.clone(), SameServer::MostEmpty, &none, None), Some(a.clone()));
        assert_eq!(pick_respread(list.clone(), SameServer::MostEmpty, &none, Some(&a.to_uppercase())), Some(b.clone()));
        // Servers the other accounts are in go last, but are still used before Roblox's matching.
        let busy: HashSet<String> = [b.clone()].into();
        assert_eq!(pick_respread(list.clone(), SameServer::MostEmpty, &busy, Some(&a)), Some(c.clone()));
        assert_eq!(pick_respread(vec![server(&b, 10, 20)], SameServer::MostEmpty, &busy, Some(&a)), Some(b.clone()));
        // Most full: the fullest with a spare seat.
        assert_eq!(pick_respread(list, SameServer::MostFull, &none, None), Some(c));
        // Only the old server, or none with room: None, so Roblox matches it.
        assert_eq!(pick_respread(vec![server(&a, 2, 20)], SameServer::MostEmpty, &none, Some(&a)), None);
        assert_eq!(pick_respread(vec![server(&b, 19, 20)], SameServer::MostEmpty, &none, None), None);
    }

    #[test]
    fn own_server_is_one_this_user_owns_and_can_join() {
        let ps = |owner: Option<i64>, code: Option<&str>| PrivateServer {
            vip_server_id: 1,
            name: "S".into(),
            owner_id: owner,
            owner_name: None,
            playing: 0,
            max_players: 10,
            job_id: None,
            access_code: code.map(Into::into),
        };
        let list = [ps(Some(7), Some("friend")), ps(Some(5), None), ps(Some(5), Some("mine")), ps(Some(5), Some("second"))];
        assert_eq!(own_server(&list, 5), Some("mine".into()));
        assert_eq!(own_server(&list, 9), None);
        assert_eq!(own_server(&[ps(None, Some("x"))], 5), None);
    }

    #[test]
    fn choose_server_skips_ids_that_are_not_guids() {
        let bad = ["not-a-guid", "", "aaaaaaaa-0000-4000-8000-00000000001", "aaaaaaaa_0000_4000_8000_000000000001"];
        let mut list: Vec<GameServer> = bad.iter().map(|id| server(id, 30, 35)).collect();
        assert_eq!(choose_server(&list, 2), None);
        list.push(server(&guid(9), 5, 35));
        assert_eq!(choose_server(&list, 2), Some(guid(9)));
        // A negative player count is nonsense, not room.
        assert_eq!(choose_server(&[server(&guid(1), -5, 10)], 2), None);
    }

    #[test]
    fn jitter_stays_within_a_second_of_the_clamped_delay() {
        for _ in 0..500 {
            let ms = |d| jittered(d).as_millis();
            assert!((5_000..=7_000).contains(&ms(6_000)));
            assert!((1_000..=3_000).contains(&ms(0)));
            assert!((1_000..=3_000).contains(&ms(2_000)));
            assert!((59_000..=61_000).contains(&ms(u32::MAX)));
        }
        let spread: std::collections::HashSet<u128> = (0..50).map(|_| jittered(6_000).as_millis()).collect();
        assert!(spread.len() > 1, "jitter is random");
    }

    #[test]
    fn a_refusal_slows_every_launch_for_a_while() {
        let b = Bulk::new();
        let now = Instant::now();
        assert_eq!(b.launch_gap(6_000, now), Duration::from_secs(5), "as ever, less the jitter");
        assert_eq!(b.launch_gap(0, now), Duration::ZERO);
        b.refused();
        let now = Instant::now();
        assert_eq!(b.launch_gap(6_000, now), Duration::from_secs(11));
        b.refused();
        assert_eq!(b.launch_gap(6_000, now), Duration::from_secs(23));
        for _ in 0..30 {
            b.refused();
        }
        assert_eq!(b.launch_gap(6_000, now), Duration::from_secs(59), "never past the longest delay");
        assert_eq!(b.launch_gap(6_000, now + REFUSAL_LASTS + Duration::from_secs(1)), Duration::from_secs(5), "forgotten in time");
        b.got_through();
        assert_eq!(b.launch_gap(6_000, Instant::now()), Duration::from_secs(5), "over once a client gets through");
    }

    #[test]
    fn refusals_slow_the_batch_and_two_in_a_row_stop_it() {
        let mut pace = Pace::default();
        assert_eq!(pace.delay(6_000), 6_000);
        assert!(!pace.refused(), "tried once more");
        assert_eq!(pace.delay(6_000), 12_000);
        pace.got_through();
        assert!(!pace.refused(), "another account, after one got through");
        assert_eq!(pace.delay(6_000), 24_000, "still slower");
        assert!(pace.refused(), "twice in a row");
    }

    #[test]
    fn a_refused_client_fails_its_item_without_stopping_the_batch() {
        let a = accounts(&[1]).remove(0);
        let mut it = item(BulkStage::Joining, true);
        assert_eq!(mirror_item(&mut it, &instance(InstanceState::Joining, Some("Roblox refused the sign-in (error 403)")), &a), None);
        assert_eq!(it.stage, failed("Roblox refused the sign-in (error 403)"));
    }

    #[test]
    fn stages_mirror_the_instance() {
        use InstanceState::*;
        assert_eq!(stage_of(&instance(Starting, None), false), BulkStage::Starting);
        assert_eq!(stage_of(&instance(Joining, None), false), BulkStage::Joining);
        assert_eq!(stage_of(&instance(InGame, None), false), BulkStage::InGame);
        assert_eq!(stage_of(&instance(Disconnected, None), false), failed("Disconnected"));
        assert_eq!(stage_of(&instance(Exited, None), false), failed("Closed"));
        assert_eq!(stage_of(&instance(Exited, Some("Closed unexpectedly")), false), failed("Closed unexpectedly"));
        assert_eq!(stage_of(&instance(Disconnected, Some("Roblox wants a human check")), false), failed("Roblox wants a human check"));
    }

    #[test]
    fn a_disconnect_is_done_when_the_account_allows_it() {
        use InstanceState::*;
        assert_eq!(stage_of(&instance(Disconnected, None), true), BulkStage::Done);
        assert_eq!(stage_of(&instance(Disconnected, Some("Not responding")), true), BulkStage::Done);
        assert_eq!(stage_of(&instance(InGame, None), true), BulkStage::InGame);
        assert_eq!(stage_of(&instance(Exited, Some("Closed unexpectedly")), true), failed("Closed unexpectedly"));
        let mut a = accounts(&[1]).remove(0);
        a.allow_disconnect = true;
        let mut it = item(BulkStage::InGame, true);
        assert_eq!(mirror_item(&mut it, &instance(Disconnected, None), &a), None);
        assert_eq!(it.stage, BulkStage::Done);
        let req = BulkRequest { account_ids: vec![1], target: LaunchTarget::FollowUser { user_id: 1 }, delay_ms: 0, same_server: SameServer::Off, fps_cap: None };
        let mut p = new_progress("b".into(), &req, &[a]);
        p.items[0] = it;
        assert!(settled(&p));
    }

    #[test]
    fn launches_are_spaced_out_by_the_cooldown() {
        let b = Bulk::new();
        let (t0, gap) = (Instant::now(), Duration::from_secs(5));
        assert_eq!(b.reserve(t0, gap).0, Duration::ZERO, "the first goes at once");
        // Two asked for at once queue up one gap apart.
        assert_eq!(b.reserve(t0 + Duration::from_secs(1), gap).0, Duration::from_secs(4));
        let (wait, slot) = b.reserve(t0 + Duration::from_secs(1), gap);
        assert_eq!(wait, Duration::from_secs(9));
        // A failed launch gives its slot back: the next one takes it.
        b.release(slot);
        assert_eq!(b.reserve(t0 + Duration::from_secs(1), gap).0, Duration::from_secs(9));
        // Not when another queued behind it meanwhile.
        let (_, slot) = b.reserve(t0 + Duration::from_secs(1), gap);
        b.reserve(t0 + Duration::from_secs(1), gap);
        b.release(slot);
        assert_eq!(b.reserve(t0 + Duration::from_secs(1), gap).0, Duration::from_secs(24));
        // Long after: at once again.
        assert_eq!(b.reserve(t0 + Duration::from_secs(60), gap).0, Duration::ZERO);
        assert_eq!(Bulk::new().cooldown(gap).0, Duration::ZERO);
    }

    #[test]
    fn a_rejoin_holds_off_single_launches_and_waits_for_a_batch() {
        let b = Bulk::new();
        assert!(b.check_single_launch().is_ok() && !b.any_busy());
        let launch = b.begin_launch();
        assert!(b.any_busy() && b.check_single_launch().is_ok());
        assert!(matches!(b.begin_single_launch(), Err(AppError::Invalid(m)) if m == launching()));
        drop(launch);
        let single = b.begin_single_launch().unwrap();
        assert!(b.begin_single_launch().is_err());
        drop(single);
        let rejoin = b.begin_rejoin().unwrap();
        assert!(matches!(b.check_single_launch(), Err(AppError::Invalid(m)) if m == rejoining()));
        assert!(b.any_busy());
        drop(rejoin);
        assert!(b.check_single_launch().is_ok() && !b.any_busy());

        let req = BulkRequest { account_ids: vec![1], target: LaunchTarget::Place { place_id: 1, launch_data: None }, delay_ms: 0, same_server: SameServer::PickFirst, fps_cap: None };
        let progress = new_progress("b".into(), &req, &accounts(&[1]));
        *b.batch() = Some(Batch { progress, cancel: Arc::new(AtomicBool::new(false)) });
        assert!(b.begin_rejoin().is_none() && b.any_busy());
    }

    #[test]
    fn only_a_locked_vault_a_refusal_for_now_or_a_wrong_account_stops_the_batch() {
        assert!(stop_reason(&AppError::Locked).unwrap().contains("Unlock"));
        // The update hold refuses every account alike: said once, not on each row.
        let hold = "Roblox has an update. Close your clients first, then launch.";
        assert_eq!(stop_reason(&AppError::Wait(hold.into())).as_deref(), Some(hold));
        // One account being busy is about that account only: the rest go on.
        assert_eq!(stop_reason(&AppError::Busy("Alt 1 is already running.".into())), None);
        for e in [AppError::Challenge, AppError::CookieInvalid, AppError::Network("x".into()), AppError::Roblox("HTTP 500".into())] {
            assert_eq!(stop_reason(&e), None, "{e}");
        }

        let alt = Account { id: 1, user_id: 1, name: "Alt 1".into(), allow_disconnect: true };
        let mut it = item(BulkStage::Starting, true);
        assert_eq!(mirror_item(&mut it, &instance(InstanceState::InGame, None), &alt), None);
        assert_eq!(it.stage, BulkStage::InGame);
        let why = mirror_item(&mut it, &instance(InstanceState::Joining, Some(WRONG_ACCOUNT)), &alt).unwrap();
        assert!(why.starts_with("Alt 1's client signed in as another account"), "{why}");
        assert_eq!(it.stage, failed(WRONG_ACCOUNT));
        // A human check fails only its item; other notes only mirror.
        assert_eq!(mirror_item(&mut it, &instance(InstanceState::Joining, Some(CHALLENGED)), &alt), None);
        assert_eq!(it.stage, failed(CHALLENGED));
        let replaced = "Replaced by another Roblox client";
        assert_eq!(mirror_item(&mut it, &instance(InstanceState::Joining, Some(replaced)), &alt), None);
        assert_eq!(it.stage, BulkStage::Joining);

        // A client that left the tracker ended; an earlier failure is kept.
        let mut it = item(BulkStage::Joining, true);
        gone(&mut it);
        assert_eq!(it.stage, failed("Closed"));
        let mut it = item(failed("Kicked"), true);
        gone(&mut it);
        assert_eq!(it.stage, failed("Kicked"));
    }

    #[test]
    fn presence_counts_only_in_game_in_the_same_game() {
        let row = |kind: i64, place: i64, root: i64| UserPresence {
            user_id: 1,
            user_presence_type: kind,
            last_location: None,
            place_id: Some(place),
            root_place_id: Some(root),
            game_id: Some(guid(1)),
            universe_id: None,
        };
        assert_eq!(presence_server(&row(2, 1818, 1818), 1818), Some((1818, guid(1))));
        // A sub-place of the game counts (by its root place).
        assert_eq!(presence_server(&row(2, 77, 1818), 1818), Some((77, guid(1))));
        assert_eq!(presence_server(&row(2, 5, 5), 1818), None, "another game");
        assert_eq!(presence_server(&row(1, 1818, 1818), 1818), None, "online, not in game");
        assert_eq!(presence_server(&row(3, 1818, 1818), 1818), None, "in Studio");
    }

    #[test]
    fn halting_cancels_only_what_has_not_launched() {
        let req = BulkRequest {
            account_ids: vec![1, 2, 3, 4, 5],
            target: LaunchTarget::Place { place_id: 1818, launch_data: None },
            delay_ms: 6_000,
            same_server: SameServer::Off,
           
            fps_cap: None,
        };
        let mut p = new_progress("b".into(), &req, &accounts(&req.account_ids));
        assert_eq!(p.items[4].user_id, 5_000);
        p.items[0] = item(BulkStage::InGame, true);
        p.items[1] = item(failed("HTTP 500"), false);
        p.items[2] = item(BulkStage::Ticket, false);
        let fresh = p.clone();
        halt(&mut p, cancelled());
        let stages: Vec<_> = p.items.iter().map(|i| i.stage.clone()).collect();
        let cancelled = BulkStage::Cancelled;
        assert_eq!(stages, [BulkStage::InGame, failed("HTTP 500"), cancelled.clone(), cancelled.clone(), cancelled]);
        assert_eq!((p.stopped.as_deref(), p.done), (Some("Cancelled"), false));

        // A reason says what to do only when something was cancelled.
        let mut stopped = fresh.clone();
        halt(&mut stopped, "The vault locked. Unlock it.".into());
        assert_eq!(stopped.stopped.as_deref(), Some("The vault locked. Unlock it, then launch the accounts that were cancelled."));
        let mut settled = fresh;
        settled.items.iter_mut().for_each(|i| i.stage = BulkStage::InGame);
        halt(&mut settled, "The vault locked. Unlock it.".into());
        assert_eq!(settled.stopped.as_deref(), Some("The vault locked. Unlock it."));
    }

    #[test]
    fn settled_once_every_started_client_is_in_game_or_ended() {
        let req = BulkRequest {
            account_ids: vec![1, 2],
            target: LaunchTarget::FollowUser { user_id: 1 },
            delay_ms: 500,
            same_server: SameServer::PickFirst,
            fps_cap: None,
        };
        let accounts = accounts(&req.account_ids);
        let mut p = new_progress("b".into(), &req, &accounts);
        assert_eq!(p.delay_ms, 2_000);
        assert_eq!(new_progress("b".into(), &BulkRequest { delay_ms: 90_000, ..req.clone() }, &accounts).delay_ms, 60_000);
        assert!(p.items.iter().all(|i| i.stage == BulkStage::Queued && i.instance_id.is_none()));
        assert!(settled(&p), "nothing started");
        p.items = vec![item(BulkStage::InGame, true), item(BulkStage::Joining, true)];
        assert!(!settled(&p));
        p.items[1] = item(failed("Closed"), true);
        assert!(settled(&p));
        p.items[1] = item(failed("HTTP 500"), false);
        assert!(settled(&p));
    }

    #[test]
    fn the_rest_go_to_the_known_server_else_the_given_target() {
        let job = guid(7);
        assert_eq!(server_of(Some(1818), Some(&job)), Some((1818, job.clone())));
        assert_eq!(server_of(None, Some(&job)), None);
        assert_eq!(server_of(Some(0), Some(&job)), None);
        assert_eq!(server_of(Some(1818), None), None);
        assert_eq!(server_of(Some(1818), Some("1818' place 1")), None);

        let given = LaunchTarget::Place { place_id: 1818, launch_data: Some("x".into()) };
        assert_eq!(target_for(&given, None), given);
        let server = target_for(&given, Some(&(4483381587, job.clone())));
        assert_eq!(server, LaunchTarget::Server { place_id: 4483381587, job_id: job });
    }

    #[test]
    fn accounts_are_named_and_checked_like_the_ui() {
        let mut a = AccountSummary {
            id: 1,
            user_id: 2,
            username: "nova_alt01".into(),
            display_name: "Nova Alt".into(),
            alias: "Alt 01".into(),
            notes: String::new(),
            color: None,
            favourite: false,
            sort_order: 0,
            group_ids: vec![],
            status: AccountStatus::Valid,
            status_checked_at: None,
            created_at: 0,
            allow_disconnect: false,
            launch_args: None,
            discord_muted: false,
            full_quality: false,
            main: false,
            custom_flags: Default::default(),
            client_limits: None,
            profile: None,
            fps_cap: None,

        };
        assert_eq!(name_of(&a), "Alt 01");
        a.alias.clear();
        assert_eq!(name_of(&a), "Nova Alt");
        a.display_name = " ".into();
        assert_eq!(name_of(&a), "nova_alt01");
        assert_eq!(cant_launch(AccountStatus::Valid), None);
        for s in [AccountStatus::Invalid, AccountStatus::Challenged, AccountStatus::Unknown] {
            assert!(cant_launch(s).is_some(), "{s:?}");
        }
    }
}
