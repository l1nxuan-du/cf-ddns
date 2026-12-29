#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEvent {
    NetworkChanged,
    #[cfg(unix)]
    Reload,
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
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{list_addresses, start_watcher};

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("cf-ddns currently supports macOS, Linux, and Windows");
