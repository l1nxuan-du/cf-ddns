use crate::ip::{looks_like_eui64, InterfaceAddr};
use crate::platform::WatchEvent;
use std::ffi::CStr;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

// Verified against macOS SDK <netinet6/in6_var.h> & <net/route.h>
const SIOCGIFAFLAG_IN6: libc::c_ulong = 0xc120_6949;
const SIOCGIFALIFETIME_IN6: libc::c_ulong = 0xc120_6951;
const IN6_IFF_ANYCAST: i32 = 0x0001;
const IN6_IFF_TENTATIVE: i32 = 0x0002;
const IN6_IFF_DUPLICATED: i32 = 0x0004;
const IN6_IFF_DETACHED: i32 = 0x0008;
const IN6_IFF_DEPRECATED: i32 = 0x0010;
const IN6_IFF_AUTOCONF: i32 = 0x0040;
const IN6_IFF_TEMPORARY: i32 = 0x0080;
const IN6_IFF_DYNAMIC: i32 = 0x0100;
const IN6_IFF_SECURED: i32 = 0x0400;

const RTM_NEWADDR: u8 = 0x0c;
const RTM_DELADDR: u8 = 0x0d;
const RTM_IFINFO: u8 = 0x0e;

#[repr(C, align(8))]
struct In6Ifreq {
    ifr_name: [u8; 16],
    ifr_ifru: [u8; 272],
}

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_signal(sig: libc::c_int) {
    let saved_errno = unsafe { *libc::__error() };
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
        *libc::__error() = saved_errno;
    }
}

pub struct WatcherGuard {
    pipe_wr: i32,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        if self.pipe_wr >= 0 {
            let byte = b'X';
            unsafe {
                let _ = libc::write(self.pipe_wr, &byte as *const u8 as *const libc::c_void, 1);
                SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
                libc::close(self.pipe_wr);
            }
        }
    }
}

pub fn list_addresses() -> Result<Vec<InterfaceAddr>, String> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(format!("getifaddrs failed: {}", io::Error::last_os_error()));
    }

    let ioctl_sock = unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM, 0) };
    let now = unsafe { libc::time(ptr::null_mut()) } as i64;
    let mut results = Vec::new();
    let mut cur = head;

    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        let is_up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0;
        if is_up && !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
            let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;

            if family == libc::AF_INET {
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                results.push(InterfaceAddr {
                    interface: name,
                    ip: IpAddr::V4(ip),
                    is_temporary: false,
                    is_deprecated: false,
                    is_tentative: false,
                    is_duplicated: false,
                    is_detached: false,
                    is_anycast: false,
                    is_secured: false,
                    is_permanent: false,
                    is_eui64: false,
                    is_dynamic: false,
                    preferred_lifetime: None,
                    created_at: None,
                });
            } else if family == libc::AF_INET6 {
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                let Some(flags) = (if ioctl_sock >= 0 {
                    query_in6_flags(ioctl_sock, &name, sin6)
                } else {
                    None
                }) else {
                    // Address disappeared between getifaddrs and ioctl (or flags unreadable);
                    // skip instead of misclassifying it as permanent.
                    cur = ifa.ifa_next;
                    continue;
                };
                let preferred_lifetime = query_in6_preferred_lifetime(ioctl_sock, &name, sin6, now);
                let is_temporary = (flags & IN6_IFF_TEMPORARY) != 0;
                let is_deprecated =
                    (flags & IN6_IFF_DEPRECATED) != 0 || preferred_lifetime == Some(0);
                let is_tentative = (flags & IN6_IFF_TENTATIVE) != 0;
                let is_duplicated = (flags & IN6_IFF_DUPLICATED) != 0;
                let is_detached = (flags & IN6_IFF_DETACHED) != 0;
                let is_anycast = (flags & IN6_IFF_ANYCAST) != 0;
                let is_secured = (flags & IN6_IFF_SECURED) != 0;
                let is_dynamic = (flags & IN6_IFF_DYNAMIC) != 0;
                let is_autoconf = (flags & IN6_IFF_AUTOCONF) != 0;
                let is_permanent = !is_temporary && !is_dynamic && !is_autoconf;

                results.push(InterfaceAddr {
                    interface: name,
                    ip: IpAddr::V6(ip),
                    is_temporary,
                    is_deprecated,
                    is_tentative,
                    is_duplicated,
                    is_detached,
                    is_anycast,
                    is_secured,
                    is_permanent,
                    is_eui64: looks_like_eui64(ip),
                    is_dynamic,
                    preferred_lifetime,
                    created_at: None,
                });
            }
        }
        cur = ifa.ifa_next;
    }

    if ioctl_sock >= 0 {
        unsafe { libc::close(ioctl_sock) };
    }
    unsafe { libc::freeifaddrs(head) };
    Ok(results)
}

fn query_in6_flags(sock: i32, iface: &str, sin6: &libc::sockaddr_in6) -> Option<i32> {
    let name_bytes = iface.as_bytes();
    if name_bytes.len() >= 16 {
        return None;
    }
    let mut req = In6Ifreq {
        ifr_name: [0u8; 16],
        ifr_ifru: [0u8; 272],
    };
    req.ifr_name[..name_bytes.len()].copy_from_slice(name_bytes);
    let sa_size = std::mem::size_of::<libc::sockaddr_in6>();
    unsafe {
        ptr::copy_nonoverlapping(
            sin6 as *const libc::sockaddr_in6 as *const u8,
            req.ifr_ifru.as_mut_ptr(),
            sa_size,
        );
        if libc::ioctl(sock, SIOCGIFAFLAG_IN6, &mut req) != 0 {
            return None;
        }
    }
    Some(i32::from_ne_bytes([
        req.ifr_ifru[0],
        req.ifr_ifru[1],
        req.ifr_ifru[2],
        req.ifr_ifru[3],
    ]))
}

fn query_in6_preferred_lifetime(
    sock: i32,
    iface: &str,
    sin6: &libc::sockaddr_in6,
    now: i64,
) -> Option<u32> {
    let name_bytes = iface.as_bytes();
    if name_bytes.len() >= 16 {
        return None;
    }
    let mut req = In6Ifreq {
        ifr_name: [0u8; 16],
        ifr_ifru: [0u8; 272],
    };
    req.ifr_name[..name_bytes.len()].copy_from_slice(name_bytes);
    let sa_size = std::mem::size_of::<libc::sockaddr_in6>();
    unsafe {
        ptr::copy_nonoverlapping(
            sin6 as *const libc::sockaddr_in6 as *const u8,
            req.ifr_ifru.as_mut_ptr(),
            sa_size,
        );
        if libc::ioctl(sock, SIOCGIFALIFETIME_IN6, &mut req) != 0 {
            return None;
        }
    }
    // struct in6_addrlifetime: ia6t_expire (0..8), ia6t_preferred (8..16), vltime (16..20), pltime (20..24).
    let preferred_exp = i64::from_ne_bytes([
        req.ifr_ifru[8],
        req.ifr_ifru[9],
        req.ifr_ifru[10],
        req.ifr_ifru[11],
        req.ifr_ifru[12],
        req.ifr_ifru[13],
        req.ifr_ifru[14],
        req.ifr_ifru[15],
    ]);
    if preferred_exp == 0 {
        return Some(u32::MAX);
    }
    Some((preferred_exp - now).clamp(0, u32::MAX as i64) as u32)
}

pub fn start_watcher(tx: Sender<WatchEvent>) -> Result<WatcherGuard, String> {
    let route_fd = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) };
    if route_fd < 0 {
        return Err(format!(
            "socket(PF_ROUTE, SOCK_RAW) failed: {}",
            io::Error::last_os_error()
        ));
    }

    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        unsafe { libc::close(route_fd) };
        return Err(format!("pipe() failed: {}", io::Error::last_os_error()));
    }
    let pipe_rd = pipe_fds[0];
    let pipe_wr = pipe_fds[1];

    unsafe {
        for fd in [route_fd, pipe_rd, pipe_wr] {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        let wr_fl = libc::fcntl(pipe_wr, libc::F_GETFL);
        if wr_fl >= 0 {
            libc::fcntl(pipe_wr, libc::F_SETFL, wr_fl | libc::O_NONBLOCK);
        }
        SIGNAL_PIPE_WR.store(pipe_wr, Ordering::Relaxed);
        libc::signal(libc::SIGHUP, handle_signal as *const () as usize);
        libc::signal(libc::SIGTERM, handle_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_signal as *const () as usize);
    }

    thread::Builder::new()
        .name("cf-ddns-route".into())
        .spawn(move || {
            let mut pfds = [
                libc::pollfd {
                    fd: route_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: pipe_rd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut buf = [0u8; 4096];

            loop {
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }

                if (pfds[1].revents & libc::POLLIN) != 0 {
                    let mut sig_buf = [0u8; 16];
                    let n = unsafe {
                        libc::read(
                            pipe_rd,
                            sig_buf.as_mut_ptr() as *mut libc::c_void,
                            sig_buf.len(),
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                    let mut exit_now = false;
                    for &b in &sig_buf[..n as usize] {
                        match b {
                            b'H' => {
                                let _ = tx.send(WatchEvent::ForceRefresh);
                            }
                            b'Q' => {
                                let _ = tx.send(WatchEvent::Shutdown);
                                exit_now = true;
                            }
                            _ => {
                                exit_now = true;
                            }
                        }
                    }
                    if exit_now {
                        break;
                    }
                }

                if (pfds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    && (pfds[1].revents & libc::POLLIN) == 0
                {
                    break;
                }

                if (pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    break;
                }

                if (pfds[0].revents & libc::POLLIN) != 0 {
                    let n = unsafe {
                        libc::read(route_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                    };
                    if n == 0 {
                        break;
                    }
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if n >= 4 {
                        let rtm_type = buf[3];
                        if matches!(rtm_type, RTM_NEWADDR | RTM_DELADDR | RTM_IFINFO)
                            && tx.send(WatchEvent::NetworkChanged).is_err()
                        {
                            break;
                        }
                    }
                }
            }

            unsafe {
                libc::close(route_fd);
                libc::close(pipe_rd);
            }
        })
        .map_err(|e| {
            unsafe {
                libc::close(route_fd);
                libc::close(pipe_rd);
                libc::close(pipe_wr);
                SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
            }
            format!("failed to spawn route watcher thread: {e}")
        })?;

    Ok(WatcherGuard { pipe_wr })
}
