//! "Minimize after" (`Settings.minimize_idle_s`): a client left on screen without the focus that
//! long is minimized again (`window::hide_on_launch`, which keeps a last picture first). A
//! minimized client draws nothing, so its GPU time goes back to the others. Left alone: the one in
//! front, Full quality accounts' clients, those loading, not responding or held, and every client
//! while a remote session holds a key or a finger.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// When each client (pid) was last in front, minimized or without a window.
static SEEN: Mutex<Vec<(u32, Instant)>> = Mutex::new(Vec::new());

/// The clients of `clients` (pid, left alone now) due to be minimized (pure but for `seen`):
/// `seen` holds when each was last left alone; those left alone now and new ones start over at
/// `now`, gone ones are dropped, and a due one starts over too (so a failed minimize is tried
/// again only after another `idle`).
fn due(seen: &mut Vec<(u32, Instant)>, clients: &[(u32, bool)], now: Instant, idle: Duration) -> Vec<u32> {
    seen.retain(|(pid, _)| clients.iter().any(|(p, _)| p == pid));
    let mut out = Vec::new();
    for &(pid, alone) in clients {
        match seen.iter_mut().find(|(p, _)| *p == pid) {
            None => seen.push((pid, now)),
            Some((_, at)) if alone => *at = now,
            Some((_, at)) if now.duration_since(*at) >= idle => {
                *at = now;
                out.push(pid);
            }
            Some(_) => {}
        }
    }
    out
}

/// One tracker tick: `clients` as (pid, left alone), `idle_s` the setting (0: off, everything is
/// forgotten). Minimizes the due ones off this thread.
pub fn tick(clients: &[(u32, bool)], idle_s: u32) {
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if idle_s == 0 {
        seen.clear();
        return;
    }
    for pid in due(&mut seen, clients, Instant::now(), Duration::from_secs(idle_s.into())) {
        log::info!("client {pid}: on screen without the focus for {idle_s} s; minimizing it");
        tauri::async_runtime::spawn_blocking(move || super::window::hide_on_launch(pid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimizes_a_client_left_without_the_focus() {
        let idle = Duration::from_secs(30);
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut seen = Vec::new();
        assert!(due(&mut seen, &[(1, false), (2, true)], at(0), idle).is_empty(), "new ones start over");
        assert!(due(&mut seen, &[(1, false), (2, true)], at(29), idle).is_empty());
        assert_eq!(due(&mut seen, &[(1, false), (2, true)], at(30), idle), [1], "the one in front stays");
        assert!(due(&mut seen, &[(1, false), (2, false)], at(31), idle).is_empty(), "1 starts over once minimized");
        assert!(due(&mut seen, &[(1, true), (2, false)], at(59), idle).is_empty(), "1 is back in front");
        assert_eq!(due(&mut seen, &[(1, false), (2, false)], at(60), idle), [2]);
        assert!(due(&mut seen, &[(2, false)], at(61), idle).is_empty());
        assert_eq!(seen.len(), 1, "a client that ended is forgotten");
    }
}
