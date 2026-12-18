//! Address classification shared by the worker and the API.
//!
//! Two questions, two answers:
//!
//! - [`is_public`]: could a receiver see this address as the sender of a
//!   mail? Private, loopback, link-local, unspecified, multicast and
//!   carrier-grade NAT addresses are not public. Used by the reverse-DNS
//!   check and by the topology hints of the infrastructure dashboard.
//! - [`ip_blocked`]: may the installation send an HTTP request to this
//!   address? Stricter: everything that is not a globally routable unicast
//!   address is blocked, including documentation and benchmarking ranges and
//!   IPv4-mapped IPv6. Used as SSRF protection for webhooks, HTTP routes and
//!   the HTTP proof of a track domain.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether receivers could see `address` as the sender: not private,
/// loopback, link-local, unspecified, multicast or (IPv4) carrier-grade NAT.
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public_v4(v4),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
                    || (first & 0xffc0) == 0xfe80) // link-local fe80::/10
            }
        },
    }
}

fn is_public_v4(v4: Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || (a == 100 && (64..128).contains(&b))) // carrier-grade NAT 100.64/10
}

/// True when `ip` is anything other than a globally routable unicast address.
pub fn ip_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_blocked(v4),
        IpAddr::V6(v6) => ipv6_blocked(v6),
    }
}

fn ipv4_blocked(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()                    // 127.0.0.0/8
        || ip.is_private()              // 10/8, 172.16/12, 192.168/16
        || ip.is_link_local()           // 169.254.0.0/16
        || ip.is_broadcast()            // 255.255.255.255
        || ip.is_documentation()        // 192.0.2/24, 198.51.100/24, 203.0.113/24
        || ip.is_unspecified()          // 0.0.0.0
        || ip.is_multicast()            // 224.0.0.0/4
        || a == 0                       // 0.0.0.0/8 "this network"
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT / shared
        || (a == 192 && b == 0)         // 192.0.0.0/24 IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || a >= 240 // 240.0.0.0/4 reserved (excludes 255.255.255.255, already caught)
}

fn ipv6_blocked(ip: Ipv6Addr) -> bool {
    // IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`) forms are
    // a classic guard-bypass vector; reject them outright.
    if ip.to_ipv4_mapped().is_some() || is_ipv4_compatible(ip) {
        return true;
    }
    ip.is_loopback()                     // ::1
        || ip.is_unspecified()           // ::
        || ip.is_multicast()             // ff00::/8
        || is_unique_local(ip)           // fc00::/7
        || is_unicast_link_local(ip)     // fe80::/10
        || is_documentation_v6(ip) // 2001:db8::/32
}

/// `::a.b.c.d` (top 96 bits zero), but not `::` or `::1`, which the caller
/// already rejects as unspecified or loopback.
fn is_ipv4_compatible(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 && s[6] != 0
}

fn is_unique_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn is_unicast_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_documentation_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    s[0] == 0x2001 && s[1] == 0x0db8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn v6(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn public_means_a_receiver_could_see_it() {
        for private in [
            "10.0.0.5",
            "172.18.0.5",
            "192.168.1.2",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "fd00::5",
            "fe80::1",
            "::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!is_public(v4(private)), "{private}");
        }
        assert!(is_public(v4("203.0.113.10")));
        assert!(is_public(v6("2a01:4f8::1")));
        assert!(is_public(v4("49.13.35.233")));
    }

    #[test]
    fn loopback_is_blocked() {
        assert!(ip_blocked(v4("127.0.0.1")));
        assert!(ip_blocked(v4("127.10.20.30")));
        assert!(ip_blocked(v6("::1")));
    }

    #[test]
    fn private_ranges_are_blocked() {
        assert!(ip_blocked(v4("10.0.0.1")));
        assert!(ip_blocked(v4("172.16.5.4")));
        assert!(ip_blocked(v4("172.31.255.255")));
        assert!(ip_blocked(v4("192.168.1.1")));
    }

    #[test]
    fn link_local_is_blocked() {
        // includes the cloud metadata service address
        assert!(ip_blocked(v4("169.254.169.254")));
        assert!(ip_blocked(v6("fe80::1")));
    }

    #[test]
    fn unique_local_v6_is_blocked() {
        assert!(ip_blocked(v6("fc00::1")));
        assert!(ip_blocked(v6("fd12:3456:789a::1")));
    }

    #[test]
    fn ipv4_mapped_and_compatible_v6_are_blocked() {
        assert!(ip_blocked(v6("::ffff:169.254.169.254")));
        assert!(ip_blocked(v6("::ffff:8.8.8.8")));
        assert!(ip_blocked(v6("::93.184.216.34")));
    }

    #[test]
    fn other_non_global_ranges_are_blocked() {
        assert!(ip_blocked(v4("0.0.0.0")));
        assert!(ip_blocked(v4("100.64.0.1"))); // CGNAT
        assert!(ip_blocked(v4("240.0.0.1"))); // reserved
        assert!(ip_blocked(v4("255.255.255.255"))); // broadcast
        assert!(ip_blocked(v4("224.0.0.1"))); // multicast
    }

    #[test]
    fn normal_public_addresses_are_allowed() {
        assert!(!ip_blocked(v4("8.8.8.8")));
        assert!(!ip_blocked(v4("1.1.1.1")));
        assert!(!ip_blocked(v4("93.184.216.34")));
        assert!(!ip_blocked(v6("2606:4700:4700::1111")));
        assert!(!ip_blocked(v6("2001:4860:4860::8888")));
    }
}
