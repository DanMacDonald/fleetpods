macro_rules! ret {
    ($cond:expr) => {
        if $cond {
            return;
        }
    };
    ($cond:expr, $val:expr) => {
        if $cond {
            return $val;
        }
    };
}
pub mod audio;
pub mod daemon;
mod devices;
pub mod fleet;
mod handshake;
pub mod linux;
pub mod panel;
pub mod pods;
pub mod retry;
pub mod step;
pub mod types;

pub use daemon::Daemon;
pub use types::Clock;
