use crate::ip::InterfaceAddr;
use std::sync::mpsc::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEvent {
    NetworkChanged,
    ForceRefresh,
    Shutdown,
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{list_addresses, start_watcher};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{list_addresses, start_watcher};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::WatcherGuard;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{list_addresses, start_watcher, WatcherGuard};

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("cf-ddns currently supports macOS, Linux, and Windows");

#[allow(dead_code)]
fn _assert_signatures(tx: Sender<WatchEvent>) {
    let _: Result<Vec<InterfaceAddr>, String> = list_addresses();
    let _: Result<WatcherGuard, String> = start_watcher(tx);
}
