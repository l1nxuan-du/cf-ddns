use crate::ip::{looks_like_eui64, InterfaceAddr};
use crate::platform::WatchEvent;
use std::ffi::CStr;
use std::io;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::thread;

const NETLINK_ROUTE: i32 = 0;
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;

const RTMGRP_LINK: u32 = 0x1;
const RTMGRP_IPV4_IFADDR: u32 = 0x10;
const RTMGRP_IPV6_IFADDR: u32 = 0x100;

const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_DONE: u16 = 3;
const NLMSG_ERROR: u16 = 2;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_CACHEINFO: u16 = 6;
const IFA_FLAGS: u16 = 8;

const IFA_F_TEMPORARY: u32 = 0x01;
const IFA_F_DADFAILED: u32 = 0x08;
const IFA_F_DEPRECATED: u32 = 0x20;
const IFA_F_TENTATIVE: u32 = 0x40;
const IFA_F_PERMANENT: u32 = 0x80;
const IFA_F_STABLE_PRIVACY: u32 = 0x800;

#[repr(C)]
#[derive(Clone, Copy)]
struct NlMsgHdr {
    nlmsg_len: u32,
    nlmsg_type: u16,
    nlmsg_flags: u16,
    nlmsg_seq: u32,
    nlmsg_pid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IfAddrMsg {
    ifa_family: u8,
    ifa_prefixlen: u8,
    ifa_flags: u8,
    ifa_scope: u8,
    ifa_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RtAttr {
    rta_len: u16,
    rta_type: u16,
}

#[repr(C)]
struct GetAddrReq {
    hdr: NlMsgHdr,
    msg: IfAddrMsg,
}

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_signal(sig: libc::c_int) {
    let saved_errno = unsafe { *libc::__errno_location() };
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
        *libc::__errno_location() = saved_errno;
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

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn if_index_to_name(idx: u32) -> Option<String> {
    let mut buf = [0u8; libc::IF_NAMESIZE];
    let p = unsafe { libc::if_indextoname(idx, buf.as_mut_ptr() as *mut libc::c_char) };
    if p.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

pub fn list_addresses() -> Result<Vec<InterfaceAddr>, String> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(format!(
            "socket(AF_NETLINK) failed: {}",
            io::Error::last_os_error()
        ));
    }

    let req = GetAddrReq {
        hdr: NlMsgHdr {
            nlmsg_len: mem::size_of::<GetAddrReq>() as u32,
            nlmsg_type: RTM_GETADDR,
            nlmsg_flags: NLM_F_REQUEST | NLM_F_DUMP,
            nlmsg_seq: 1,
            nlmsg_pid: 0,
        },
        msg: IfAddrMsg {
            ifa_family: libc::AF_UNSPEC as u8,
            ifa_prefixlen: 0,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: 0,
        },
    };

    let sent = unsafe {
        libc::send(
            fd,
            &req as *const GetAddrReq as *const libc::c_void,
            mem::size_of::<GetAddrReq>(),
            0,
        )
    };
    if sent < 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(format!("netlink RTM_GETADDR send failed: {err}"));
    }

    let mut results = Vec::new();
    let mut buf = vec![0u8; 32768];
    let mut done = false;

    while !done {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            unsafe { libc::close(fd) };
            return Err(format!("netlink RTM_GETADDR recv failed: {err}"));
        }
        if n == 0 {
            break;
        }
        let total = n as usize;
        let mut off = 0usize;

        while off + mem::size_of::<NlMsgHdr>() <= total {
            let hdr = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const NlMsgHdr) };
            let msg_len = hdr.nlmsg_len as usize;
            if msg_len < mem::size_of::<NlMsgHdr>() || off + msg_len > total {
                unsafe { libc::close(fd) };
                return Err("netlink RTM_GETADDR message truncated".into());
            }
            if hdr.nlmsg_type == NLMSG_DONE {
                done = true;
                break;
            }
            if hdr.nlmsg_type == NLMSG_ERROR {
                let err_off = off + mem::size_of::<NlMsgHdr>();
                let code = if err_off + 4 <= off + msg_len {
                    unsafe { ptr::read_unaligned(buf.as_ptr().add(err_off) as *const i32) }
                } else {
                    -1
                };
                if code != 0 {
                    unsafe { libc::close(fd) };
                    return Err(format!("netlink RTM_GETADDR error code {code}"));
                }
                done = true;
                break;
            }
            if hdr.nlmsg_type == RTM_NEWADDR
                && msg_len >= mem::size_of::<NlMsgHdr>() + mem::size_of::<IfAddrMsg>()
            {
                let ifa_off = off + mem::size_of::<NlMsgHdr>();
                let ifa =
                    unsafe { ptr::read_unaligned(buf.as_ptr().add(ifa_off) as *const IfAddrMsg) };
                let mut rta_off = ifa_off + align4(mem::size_of::<IfAddrMsg>());
                let msg_end = off + msg_len;

                let mut flags: u32 = ifa.ifa_flags as u32;
                let mut addr_local: Option<&[u8]> = None;
                let mut addr_peer: Option<&[u8]> = None;
                let mut preferred_lifetime: Option<u32> = None;
                let mut created_at: Option<u32> = None;

                while rta_off + mem::size_of::<RtAttr>() <= msg_end {
                    let rta =
                        unsafe { ptr::read_unaligned(buf.as_ptr().add(rta_off) as *const RtAttr) };
                    let rta_len = rta.rta_len as usize;
                    if rta_len < mem::size_of::<RtAttr>() || rta_off + rta_len > msg_end {
                        break;
                    }
                    let val_start = rta_off + mem::size_of::<RtAttr>();
                    let val = &buf[val_start..rta_off + rta_len];
                    match rta.rta_type {
                        IFA_LOCAL => addr_local = Some(val),
                        IFA_ADDRESS => addr_peer = Some(val),
                        IFA_CACHEINFO if val.len() >= 16 => {
                            preferred_lifetime =
                                Some(u32::from_ne_bytes([val[0], val[1], val[2], val[3]]));
                            created_at =
                                Some(u32::from_ne_bytes([val[8], val[9], val[10], val[11]]));
                        }
                        IFA_FLAGS if val.len() >= 4 => {
                            flags = u32::from_ne_bytes([val[0], val[1], val[2], val[3]]);
                        }
                        _ => {}
                    }
                    rta_off += align4(rta_len);
                }

                let raw_addr = addr_local.or(addr_peer);
                if let (Some(bytes), Some(iface)) = (raw_addr, if_index_to_name(ifa.ifa_index)) {
                    let family = ifa.ifa_family as i32;
                    if family == libc::AF_INET && bytes.len() == 4 {
                        let ip = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
                        results.push(InterfaceAddr {
                            interface: iface,
                            ip: IpAddr::V4(ip),
                            is_temporary: false,
                            is_deprecated: (flags & IFA_F_DEPRECATED) != 0,
                            is_tentative: (flags & IFA_F_TENTATIVE) != 0,
                            is_duplicated: (flags & IFA_F_DADFAILED) != 0,
                            is_detached: false,
                            is_anycast: false,
                            is_secured: false,
                            is_permanent: (flags & IFA_F_PERMANENT) != 0,
                            is_eui64: false,
                            is_dynamic: (flags & IFA_F_PERMANENT) == 0,
                            preferred_lifetime,
                            created_at,
                        });
                    } else if family == libc::AF_INET6 && bytes.len() == 16 {
                        let mut octets = [0u8; 16];
                        octets.copy_from_slice(bytes);
                        let ip = Ipv6Addr::from(octets);
                        results.push(InterfaceAddr {
                            interface: iface,
                            ip: IpAddr::V6(ip),
                            is_temporary: (flags & IFA_F_TEMPORARY) != 0,
                            is_deprecated: (flags & IFA_F_DEPRECATED) != 0
                                || preferred_lifetime == Some(0),
                            is_tentative: (flags & IFA_F_TENTATIVE) != 0,
                            is_duplicated: (flags & IFA_F_DADFAILED) != 0,
                            is_detached: false,
                            is_anycast: false,
                            is_secured: (flags & IFA_F_STABLE_PRIVACY) != 0,
                            is_permanent: (flags & IFA_F_PERMANENT) != 0,
                            is_eui64: looks_like_eui64(ip),
                            is_dynamic: (flags & IFA_F_PERMANENT) == 0,
                            preferred_lifetime,
                            created_at,
                        });
                    }
                }
            }
            off += align4(msg_len);
        }
    }

    unsafe { libc::close(fd) };
    Ok(results)
}

pub fn start_watcher(tx: Sender<WatchEvent>) -> Result<WatcherGuard, String> {
    let nl_fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            NETLINK_ROUTE,
        )
    };
    if nl_fd < 0 {
        return Err(format!(
            "socket(AF_NETLINK) failed: {}",
            io::Error::last_os_error()
        ));
    }

    let mut sa: libc::sockaddr_nl = unsafe { mem::zeroed() };
    sa.nl_family = libc::AF_NETLINK as u16;
    sa.nl_groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR;

    if unsafe {
        libc::bind(
            nl_fd,
            &sa as *const libc::sockaddr_nl as *const libc::sockaddr,
            mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    } != 0
    {
        let err = io::Error::last_os_error();
        unsafe { libc::close(nl_fd) };
        return Err(format!("netlink bind failed: {err}"));
    }

    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
        unsafe { libc::close(nl_fd) };
        return Err(format!("pipe() failed: {}", io::Error::last_os_error()));
    }
    let pipe_rd = pipe_fds[0];
    let pipe_wr = pipe_fds[1];

    unsafe {
        for fd in [pipe_rd, pipe_wr] {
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
        .name("cf-ddns-netlink".into())
        .spawn(move || {
            let mut pfds = [
                libc::pollfd {
                    fd: nl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: pipe_rd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut buf = [0u8; 8192];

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
                    // Drain ENOBUFS from netlink socket if present; otherwise exit loop.
                    let n = unsafe {
                        libc::recv(
                            nl_fd,
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                            libc::MSG_DONTWAIT,
                        )
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::ENOBUFS) {
                            if tx.send(WatchEvent::NetworkChanged).is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                    break;
                }

                if (pfds[0].revents & libc::POLLIN) != 0 {
                    let n = unsafe {
                        libc::recv(nl_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0)
                    };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        if err.raw_os_error() == Some(libc::ENOBUFS) {
                            if tx.send(WatchEvent::NetworkChanged).is_err() {
                                break;
                            }
                            continue;
                        }
                        break;
                    }
                    if n == 0 {
                        break;
                    }
                    let total = n as usize;
                    let mut off = 0usize;
                    let mut notify = false;
                    while off + mem::size_of::<NlMsgHdr>() <= total {
                        let hdr = unsafe {
                            ptr::read_unaligned(buf.as_ptr().add(off) as *const NlMsgHdr)
                        };
                        let msg_len = hdr.nlmsg_len as usize;
                        if msg_len < mem::size_of::<NlMsgHdr>() || off + msg_len > total {
                            break;
                        }
                        if matches!(
                            hdr.nlmsg_type,
                            RTM_NEWADDR | RTM_DELADDR | RTM_NEWLINK | RTM_DELLINK
                        ) {
                            notify = true;
                        }
                        off += align4(msg_len);
                    }
                    if notify && tx.send(WatchEvent::NetworkChanged).is_err() {
                        break;
                    }
                }
            }

            unsafe {
                libc::close(nl_fd);
                libc::close(pipe_rd);
            }
        })
        .map_err(|e| {
            unsafe {
                libc::close(nl_fd);
                libc::close(pipe_rd);
                libc::close(pipe_wr);
                SIGNAL_PIPE_WR.store(-1, Ordering::Relaxed);
            }
            format!("failed to spawn netlink watcher thread: {e}")
        })?;

    Ok(WatcherGuard { pipe_wr })
}
