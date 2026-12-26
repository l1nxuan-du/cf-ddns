use crate::ip::{looks_like_eui64, InterfaceAddr};
use crate::platform::WatchEvent;
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr::{null, null_mut};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, ConvertInterfaceLuidToAlias, FreeMibTable, GetUnicastIpAddressTable,
    NotifyIpInterfaceChange, NotifyUnicastIpAddressChange, MIB_IPINTERFACE_ROW,
    MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW, MIB_UNICASTIPADDRESS_TABLE,
};
use windows_sys::Win32::Networking::WinSock::{
    IpDadStateDeprecated, IpDadStateDuplicate, IpDadStateInvalid, IpDadStateTentative,
    IpSuffixOriginDhcp, IpSuffixOriginLinkLayerAddress, IpSuffixOriginManual, IpSuffixOriginRandom,
    AF_INET, AF_INET6, AF_UNSPEC,
};
use windows_sys::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_LOGOFF_EVENT};

static EVENT_TX: OnceLock<Mutex<Option<Sender<WatchEvent>>>> = OnceLock::new();

fn send_event(ev: WatchEvent) {
    if let Some(lock) = EVENT_TX.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.send(ev);
            }
        }
    }
}

unsafe extern "system" fn on_addr_change(
    _: *const c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    send_event(WatchEvent::NetworkChanged);
}

unsafe extern "system" fn on_iface_change(
    _: *const c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    send_event(WatchEvent::NetworkChanged);
}

unsafe extern "system" fn on_console_ctrl(ctrl_type: u32) -> BOOL {
    // Ignore user logoff events so SYSTEM/background scheduled tasks keep running.
    if ctrl_type == CTRL_LOGOFF_EVENT {
        return 1;
    }
    send_event(WatchEvent::Shutdown);
    1
}

pub struct WatcherGuard {
    addr_handle: HANDLE,
    link_handle: HANDLE,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), 0);
            if !self.addr_handle.is_null() {
                CancelMibChangeNotify2(self.addr_handle);
            }
            if !self.link_handle.is_null() {
                CancelMibChangeNotify2(self.link_handle);
            }
        }
        if let Some(lock) = EVENT_TX.get() {
            if let Ok(mut guard) = lock.lock() {
                *guard = None;
            }
        }
    }
}

pub fn list_addresses() -> Result<Vec<InterfaceAddr>, String> {
    let mut table_ptr: *mut MIB_UNICASTIPADDRESS_TABLE = null_mut();
    let status = unsafe { GetUnicastIpAddressTable(AF_UNSPEC, &mut table_ptr) };
    if status != 0 || table_ptr.is_null() {
        return Err(format!("GetUnicastIpAddressTable failed: code {status}"));
    }

    let mut results = Vec::new();
    unsafe {
        let count = (*table_ptr).NumEntries as usize;
        let first_row = std::ptr::addr_of!((*table_ptr).Table) as *const MIB_UNICASTIPADDRESS_ROW;
        let rows = std::slice::from_raw_parts(first_row, count);

        for row in rows {
            let mut alias_buf = [0u16; 257];
            let rc = ConvertInterfaceLuidToAlias(
                &row.InterfaceLuid,
                alias_buf.as_mut_ptr(),
                alias_buf.len(),
            );
            if rc != 0 {
                continue;
            }
            let len = alias_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(alias_buf.len());
            let iface = String::from_utf16_lossy(&alias_buf[..len]);

            let family = row.Address.si_family;
            let is_deprecated = row.DadState == IpDadStateDeprecated || row.PreferredLifetime == 0;
            let is_tentative = row.DadState == IpDadStateTentative;
            let is_duplicated = row.DadState == IpDadStateDuplicate;
            let is_detached = row.DadState == IpDadStateInvalid;
            let is_temporary = row.SuffixOrigin == IpSuffixOriginRandom;
            let is_permanent = row.SuffixOrigin == IpSuffixOriginManual;
            let is_dynamic = row.SuffixOrigin == IpSuffixOriginDhcp;

            if family == AF_INET {
                let raw = row.Address.Ipv4.sin_addr.S_un.S_addr;
                let ip = Ipv4Addr::from(u32::from_be(raw));
                results.push(InterfaceAddr {
                    interface: iface,
                    ip: IpAddr::V4(ip),
                    is_temporary: false,
                    is_deprecated,
                    is_tentative,
                    is_duplicated,
                    is_detached,
                    is_anycast: false,
                    is_secured: false,
                    is_permanent,
                    is_eui64: false,
                    is_dynamic,
                    preferred_lifetime: Some(row.PreferredLifetime),
                    created_at: None,
                });
            } else if family == AF_INET6 {
                let octets = row.Address.Ipv6.sin6_addr.u.Byte;
                let ip = Ipv6Addr::from(octets);
                let is_link_origin = row.SuffixOrigin == IpSuffixOriginLinkLayerAddress;
                results.push(InterfaceAddr {
                    interface: iface,
                    ip: IpAddr::V6(ip),
                    is_temporary,
                    is_deprecated,
                    is_tentative,
                    is_duplicated,
                    is_detached,
                    is_anycast: false,
                    is_secured: is_link_origin && !looks_like_eui64(ip),
                    is_permanent,
                    is_eui64: is_link_origin && looks_like_eui64(ip),
                    is_dynamic,
                    preferred_lifetime: Some(row.PreferredLifetime),
                    created_at: None,
                });
            }
        }

        FreeMibTable(table_ptr as *const c_void);
    }

    Ok(results)
}

pub fn start_watcher(tx: Sender<WatchEvent>) -> Result<WatcherGuard, String> {
    let lock = EVENT_TX.get_or_init(|| Mutex::new(None));
    {
        let mut guard = lock.lock().map_err(|_| "event lock poisoned".to_string())?;
        *guard = Some(tx);
    }

    let mut addr_handle: HANDLE = null_mut();
    let mut link_handle: HANDLE = null_mut();

    unsafe {
        let s1 = NotifyUnicastIpAddressChange(
            AF_UNSPEC,
            Some(on_addr_change),
            null(),
            false,
            &mut addr_handle,
        );
        if s1 != 0 {
            return Err(format!("NotifyUnicastIpAddressChange failed: code {s1}"));
        }
        let s2 = NotifyIpInterfaceChange(
            AF_UNSPEC,
            Some(on_iface_change),
            null(),
            false,
            &mut link_handle,
        );
        if s2 != 0 {
            CancelMibChangeNotify2(addr_handle);
            return Err(format!("NotifyIpInterfaceChange failed: code {s2}"));
        }
        let _ = SetConsoleCtrlHandler(Some(on_console_ctrl), 1);
    }

    Ok(WatcherGuard {
        addr_handle,
        link_handle,
    })
}
