use super::unix::{watch, WatcherGuard};
use crate::ip::{looks_like_eui64, InterfaceAddr};
use crate::platform::WatchEvent;
use std::ffi::CStr;
use std::io;
use std::mem;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::mpsc::Sender;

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
const NLM_F_DUMP_INTR: u16 = 0x10;
const NLMSG_DONE: u16 = 3;
const NLMSG_OVERRUN: u16 = 4;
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

    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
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
            fd.as_raw_fd(),
            &req as *const GetAddrReq as *const libc::c_void,
            mem::size_of::<GetAddrReq>(),
            0,
        )
    };
    if sent < 0 {
        return Err(format!(
            "netlink RTM_GETADDR send failed: {}",
            io::Error::last_os_error()
        ));
    }

    read_address_dump(|buf| {
        // MSG_TRUNC reports the full datagram length even when it exceeds our buffer.
        let n = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_TRUNC,
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    })
}

fn read_address_dump(
    mut receive: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> Result<Vec<InterfaceAddr>, String> {
    let mut results = Vec::new();
    let mut buf = vec![0u8; 32768];
    loop {
        let total = match receive(&mut buf) {
            Ok(n) if n > 0 && n <= buf.len() => n,
            Ok(_) => return Err("netlink RTM_GETADDR incomplete datagram".into()),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("netlink RTM_GETADDR recv failed: {err}")),
        };
        let mut off = 0usize;
        while off < total {
            if total - off < mem::size_of::<NlMsgHdr>() {
                return Err("netlink RTM_GETADDR header truncated".into());
            }
            let hdr = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const NlMsgHdr) };
            let msg_len = hdr.nlmsg_len as usize;
            if msg_len < mem::size_of::<NlMsgHdr>() || msg_len > total - off {
                return Err("netlink RTM_GETADDR message truncated".into());
            }
            // Any fragment, including DONE, can invalidate the entire snapshot.
            if hdr.nlmsg_flags & NLM_F_DUMP_INTR != 0 || hdr.nlmsg_type == NLMSG_OVERRUN {
                return Err("netlink RTM_GETADDR dump interrupted".into());
            }
            if matches!(hdr.nlmsg_type, NLMSG_DONE | NLMSG_ERROR) {
                let payload = &buf[off + mem::size_of::<NlMsgHdr>()..off + msg_len];
                let code = payload
                    .first_chunk()
                    .copied()
                    .map(i32::from_ne_bytes)
                    .ok_or("netlink RTM_GETADDR status truncated")?;
                if code != 0 {
                    return Err(format!("netlink RTM_GETADDR error code {code}"));
                }
                // A zero NLMSG_ERROR is only an acknowledgement.
                if hdr.nlmsg_type == NLMSG_DONE {
                    return Ok(results);
                }
            }
            if hdr.nlmsg_type == RTM_NEWADDR {
                if msg_len < mem::size_of::<NlMsgHdr>() + mem::size_of::<IfAddrMsg>() {
                    return Err("netlink RTM_GETADDR address truncated".into());
                }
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
                        return Err("netlink RTM_GETADDR attribute truncated".into());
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

    watch(unsafe { OwnedFd::from_raw_fd(nl_fd) }, tx, is_network_event)
}

fn is_network_event(buf: &[u8]) -> bool {
    let total = buf.len();
    let mut off = 0usize;

    while off + mem::size_of::<NlMsgHdr>() <= total {
        let hdr = unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const NlMsgHdr) };
        let msg_len = hdr.nlmsg_len as usize;
        if msg_len < mem::size_of::<NlMsgHdr>() || off + msg_len > total {
            return true;
        }
        if matches!(
            hdr.nlmsg_type,
            RTM_NEWADDR | RTM_DELADDR | RTM_NEWLINK | RTM_DELLINK
        ) {
            return true;
        }
        off += align4(msg_len);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u16, flags: u16, payload: &[u8]) -> Vec<u8> {
        let len = mem::size_of::<NlMsgHdr>() + payload.len();
        let mut bytes = vec![0u8; len];
        bytes[..4].copy_from_slice(&(len as u32).to_ne_bytes());
        bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
        bytes[6..8].copy_from_slice(&flags.to_ne_bytes());
        bytes[mem::size_of::<NlMsgHdr>()..].copy_from_slice(payload);
        bytes
    }

    fn dump(parts: &[&[u8]]) -> Result<Vec<InterfaceAddr>, String> {
        let mut parts = parts.iter();
        read_address_dump(|buf| {
            let part = parts.next().expect("missing terminal response");
            buf[..part.len()].copy_from_slice(part);
            Ok(part.len())
        })
    }

    #[test]
    fn only_complete_consistent_address_dumps_are_used() {
        let mut body = vec![libc::AF_INET as u8, 8, 0, 0];
        body.extend(1u32.to_ne_bytes()); // loopback interface index
        body.extend(8u16.to_ne_bytes());
        body.extend(IFA_LOCAL.to_ne_bytes());
        body.extend([127, 0, 0, 1]);
        let addr = message(RTM_NEWADDR, 0, &body);
        let done = message(NLMSG_DONE, 0, &0i32.to_ne_bytes());
        let ack = message(NLMSG_ERROR, 0, &0i32.to_ne_bytes());
        let rows = dump(&[&ack, &addr, &done]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ip, IpAddr::V4(Ipv4Addr::LOCALHOST));

        for bad in [
            message(RTM_NEWADDR, NLM_F_DUMP_INTR, &body),
            message(NLMSG_DONE, NLM_F_DUMP_INTR, &0i32.to_ne_bytes()),
            message(NLMSG_DONE, 0, &(-4i32).to_ne_bytes()),
            message(NLMSG_ERROR, 0, &(-5i32).to_ne_bytes()),
            message(NLMSG_OVERRUN, 0, &[]),
            message(NLMSG_DONE, 0, &[]),
            Vec::new(),
        ] {
            assert!(dump(&[&addr, &bad, &done]).is_err(), "{bad:?}");
        }
        assert!(read_address_dump(|buf| Ok(buf.len() + 1)).is_err());
    }
}
