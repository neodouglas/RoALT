//! Roblox clients RoALT started: the multi-instance lock, process tracking, log watching
//! and closing. Nothing here reads or writes another process's memory or handles; anti-AFK
//! (`afk`) presses a key the way a keyboard does.

pub mod afk;
pub(crate) mod audio;
mod autopsy;
mod capture;
pub mod crowd;
pub mod gpu;
pub mod limits;
pub mod logwatch;
pub mod metrics;
pub mod multi;
pub mod process;
pub mod qos;
pub mod resize;
pub mod thumbs;
pub mod window;
mod tracker;

pub mod rejoin;
pub mod remote_input;
pub use tracker::{LOG_SKEW_SECS, Tracker, Transition, auth_failed, challenged, closed, SPOTS_KEY, frame_size, hung, layout_area, layout_batch_done, unexpected, wrong_account};
