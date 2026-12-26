use crate::config::{RecordConfig, RecordType};
use std::cmp::Reverse;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceAddr {
    pub interface: String,
    pub ip: IpAddr,
    pub is_temporary: bool,
    pub is_deprecated: bool,
    pub is_tentative: bool,
    pub is_duplicated: bool,
    pub is_detached: bool,
    pub is_anycast: bool,
    pub is_secured: bool,
    pub is_permanent: bool,
    pub is_eui64: bool,
    pub is_dynamic: bool,
    /// Remaining preferred lifetime in seconds (`u32::MAX` = infinite), if provided by the OS.
    pub preferred_lifetime: Option<u32>,
    /// Monotonic OS creation timestamp (e.g. Linux `IFA_CACHEINFO.cstamp`), if available.
    pub created_at: Option<u32>,
}

impl InterfaceAddr {
    pub fn flags_summary(&self) -> String {
        let mut flags = Vec::new();
        if self.is_permanent {
            flags.push("permanent");
        }
        if self.is_secured {
            flags.push("secured");
        }
        if self.is_eui64 {
            flags.push("eui64");
        }
        if self.is_dynamic {
            flags.push("dynamic");
        }
        if self.is_temporary {
            flags.push("temporary");
        }
        if self.is_deprecated {
            flags.push("deprecated");
        }
        if self.is_tentative {
            flags.push("tentative");
        }
        if self.is_duplicated {
            flags.push("duplicated");
        }
        if self.is_detached {
            flags.push("detached");
        }
        if self.is_anycast {
            flags.push("anycast");
        }
        if flags.is_empty() {
            "none".into()
        } else {
            flags.join(",")
        }
    }
}

/// Returns true only for Global Unicast IPv6 addresses (2000::/3).
/// Excludes link-local (fe80::/10), ULA (fc00::/7, e.g. fdfe::), loopback (::1), multicast, etc.
pub fn is_global_unicast_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    (seg0 & 0xe000) == 0x2000
}

/// Returns true only for publicly routable IPv4 unicast addresses.
/// Excludes RFC1918 private, loopback, link-local, CGNAT (100.64/10), fake-ip (198.18/15), multicast, etc.
pub fn is_global_unicast_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    if a == 0
        || ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
    {
        return false;
    }
    // 100.64.0.0/10 (CGNAT / Tailscale)
    if a == 100 && (b & 0xc0) == 0x40 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking / Clash fake-ip)
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // Reserved >= 240.0.0.0/4
    if a >= 240 {
        return false;
    }
    true
}

/// Checks if an IPv6 address has an EUI-64 modified interface identifier (bytes 11..13 == 0xff, 0xfe).
pub fn looks_like_eui64(ip: Ipv6Addr) -> bool {
    let o = ip.octets();
    o[11] == 0xff && o[12] == 0xfe
}

pub fn interface_matches(actual: &str, expected: &str) -> bool {
    if cfg!(windows) {
        actual.eq_ignore_ascii_case(expected)
    } else {
        actual == expected
    }
}

pub fn select_address(addrs: &[InterfaceAddr], rec: &RecordConfig) -> Option<IpAddr> {
    let mut candidates: Vec<_> = addrs
        .iter()
        .filter(|a| interface_matches(&a.interface, &rec.interface))
        .filter(|a| match (rec.record_type, a.ip) {
            (RecordType::Aaaa, IpAddr::V6(v6)) => is_global_unicast_v6(v6),
            (RecordType::A, IpAddr::V4(v4)) => is_global_unicast_v4(v4),
            _ => false,
        })
        .filter(|a| {
            !a.is_deprecated
                && !a.is_tentative
                && !a.is_duplicated
                && !a.is_detached
                && !a.is_anycast
        })
        .filter(|a| !a.is_temporary)
        .map(|a| {
            let tier = if a.is_permanent {
                0
            } else if a.is_secured {
                1
            } else if a.is_eui64 {
                2
            } else {
                3
            };
            (
                tier,
                Reverse(a.created_at),
                Reverse(a.preferred_lifetime),
                a.ip,
            )
        })
        .collect();

    candidates.sort();
    candidates.first().map(|(_, _, _, ip)| *ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn mk_v6(iface: &str, s: &str) -> InterfaceAddr {
        let ip = Ipv6Addr::from_str(s).unwrap();
        InterfaceAddr {
            interface: iface.into(),
            ip: IpAddr::V6(ip),
            is_temporary: false,
            is_deprecated: false,
            is_tentative: false,
            is_duplicated: false,
            is_detached: false,
            is_anycast: false,
            is_secured: false,
            is_permanent: false,
            is_eui64: looks_like_eui64(ip),
            is_dynamic: false,
            preferred_lifetime: None,
            created_at: None,
        }
    }

    fn mk_rec(iface: &str) -> RecordConfig {
        RecordConfig {
            name: "dev.example.com".into(),
            record_id: None,
            record_type: RecordType::Aaaa,
            interface: iface.into(),
            ttl: 120,
            proxied: false,
            comment: None,
        }
    }

    #[test]
    fn filters_non_global_and_temporary_ipv6() {
        let link_local = mk_v6("en0", "fe80::1:2:3:4");
        let ula_tun = mk_v6("en0", "fdfe:1234:5678::1");
        let mut temp = mk_v6("en0", "2400:cb00:100:200:aaaa:bbbb:cccc:dddd");
        temp.is_temporary = true;
        let mut secured = mk_v6("en0", "2400:cb00:100:200:1111:2222:3333:4444");
        secured.is_secured = true;
        let mut dynamic_eui = mk_v6("en0", "2400:cb00:100:200:0200:5eff:fe00:0001");
        dynamic_eui.is_dynamic = true;
        let mut permanent = mk_v6("en0", "2400:cb00:100:200::9");
        permanent.is_permanent = true;

        let rec = mk_rec("en0");
        assert_eq!(select_address(&[temp.clone()], &rec), None);
        assert_eq!(
            select_address(
                &[
                    link_local.clone(),
                    ula_tun.clone(),
                    temp.clone(),
                    dynamic_eui.clone(),
                ],
                &rec
            ),
            Some(dynamic_eui.ip)
        );
        assert_eq!(
            select_address(
                &[
                    link_local.clone(),
                    ula_tun.clone(),
                    temp.clone(),
                    dynamic_eui.clone(),
                    secured.clone(),
                ],
                &rec
            ),
            Some(secured.ip)
        );
        assert_eq!(
            select_address(
                &[
                    link_local,
                    ula_tun,
                    temp,
                    dynamic_eui,
                    secured,
                    permanent.clone()
                ],
                &rec
            ),
            Some(permanent.ip)
        );
    }

    #[test]
    fn skips_deprecated_and_tentative() {
        let mut dep = mk_v6("en0", "2400:cb00:100:200::1");
        dep.is_deprecated = true;
        dep.is_secured = true;
        let mut tent = mk_v6("en0", "2400:cb00:100:200::2");
        tent.is_tentative = true;
        let good = mk_v6("en0", "2400:cb00:100:200::3");
        assert_eq!(
            select_address(&[dep, tent, good.clone()], &mk_rec("en0")),
            Some(good.ip)
        );
    }

    #[test]
    fn prefers_newer_prefix_when_multiple_non_deprecated_coexist() {
        let mut old_linux = mk_v6("ens18", "240e:33e:213:6801:be24:11ff:feea:d374");
        old_linux.is_dynamic = true;
        old_linux.preferred_lifetime = Some(93_000);
        old_linux.created_at = Some(1_000);
        let mut new_linux = mk_v6("ens18", "240e:33e:263:d002:be24:11ff:feea:d374");
        new_linux.is_dynamic = true;
        new_linux.preferred_lifetime = Some(7_200);
        new_linux.created_at = Some(2_000);
        let rec = mk_rec("ens18");
        assert_eq!(
            select_address(&[old_linux, new_linux.clone()], &rec),
            Some(new_linux.ip)
        );

        let mut old_lt = mk_v6("en0", "240e:33e:213:6801:800:6d77:9fc8:f3f5");
        old_lt.is_secured = true;
        old_lt.preferred_lifetime = Some(89_000);
        let mut new_lt = mk_v6("en0", "240e:33e:263:d002:800:6d77:9fc8:f3f5");
        new_lt.is_secured = true;
        new_lt.preferred_lifetime = Some(93_600);
        assert_eq!(
            select_address(&[old_lt, new_lt.clone()], &mk_rec("en0")),
            Some(new_lt.ip)
        );
    }

    #[test]
    fn filters_private_and_fake_ipv4() {
        assert!(!is_global_unicast_v4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!is_global_unicast_v4(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(!is_global_unicast_v4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!is_global_unicast_v4(Ipv4Addr::new(198, 18, 0, 2)));
        assert!(!is_global_unicast_v4(Ipv4Addr::new(198, 51, 100, 1)));
        assert!(is_global_unicast_v4(Ipv4Addr::new(1, 1, 1, 1)));
    }
}
