use super::WatchEvent;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_signal(sig: libc::c_int) {
    #[cfg(target_os = "macos")]
    let errno = unsafe { libc::__error() };
    #[cfg(target_os = "linux")]
    let errno = unsafe { libc::__errno_location() };
    let saved_errno = unsafe { *errno };
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = match sig {
            libc::SIGHUP => b'H',
            _ => b'Q',
        };
        unsafe {
            let _ = libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
    unsafe {
        *errno = saved_errno;
    }
}

pub struct WatcherGuard {
    _pipe_wr: OwnedFd,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
        // Closing the only writer wakes the watcher via POLLHUP.
    }
}

pub(super) fn watch(
    socket: OwnedFd,
    tx: Sender<WatchEvent>,
    is_network_event: fn(&[u8]) -> bool,
) -> Result<WatcherGuard, String> {
    let mut pipe_fds = [-1; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        return Err(format!("pipe() failed: {}", io::Error::last_os_error()));
    }
    let reader = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let writer = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    let pipe_wr = writer.as_raw_fd();
    unsafe {
        for fd in [socket.as_raw_fd(), reader.as_raw_fd(), pipe_wr] {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                return Err(format!("setting CLOEXEC: {}", io::Error::last_os_error()));
            }
        }
        let flags = libc::fcntl(pipe_wr, libc::F_GETFL);
        if flags < 0 || libc::fcntl(pipe_wr, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(format!(
                "setting nonblocking signal pipe: {}",
                io::Error::last_os_error()
            ));
        }
        SIGNAL_PIPE_WR.store(pipe_wr, Ordering::Relaxed);
        for sig in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
            if libc::signal(sig, handle_signal as *const () as usize) == libc::SIG_ERR {
                SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
                return Err(format!(
                    "installing signal handler: {}",
                    io::Error::last_os_error()
                ));
            }
        }
    }
    let guard = WatcherGuard { _pipe_wr: writer };
    thread::Builder::new()
        .name("cf-ddns-network".into())
        .spawn(move || {
            let mut pfds = [socket.as_raw_fd(), reader.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            let mut buf = [0u8; 8192];
            loop {
                if unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) } < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if pfds[1].revents & libc::POLLIN != 0 {
                    let n = unsafe {
                        libc::read(reader.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                    };
                    if n <= 0 {
                        break;
                    }
                    for &sig in &buf[..n as usize] {
                        if sig == b'Q' {
                            let _ = tx.send(WatchEvent::Shutdown);
                            return;
                        }
                        if sig == b'H' && tx.send(WatchEvent::ForceRefresh).is_err() {
                            return;
                        }
                    }
                }
                if pfds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                    || pfds[0].revents & (libc::POLLHUP | libc::POLLNVAL) != 0
                {
                    break;
                }
                if pfds[0].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                    let n = unsafe {
                        libc::recv(
                            socket.as_raw_fd(),
                            buf.as_mut_ptr().cast(),
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    let changed = if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        if err.raw_os_error() != Some(libc::ENOBUFS) {
                            break;
                        }
                        true // Lost events: enumerate a fresh snapshot.
                    } else if n == 0 {
                        break;
                    } else {
                        n as usize == buf.len() || is_network_event(&buf[..n as usize])
                    };
                    if changed && tx.send(WatchEvent::NetworkChanged).is_err() {
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("failed to spawn network watcher: {e}"))?;
    Ok(guard)
}
