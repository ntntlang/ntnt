//! What an outgoing request's address really reaches, for the policies of
//! `fetch()` and `std/net`.

use std::net::{IpAddr, Ipv4Addr};

/// The IPv4 address behind an IPv6 form that carries one: mapped
/// (`::ffff:a.b.c.d`), compatible (`::a.b.c.d`), NAT64 (`64:ff9b::a.b.c.d`) and
/// 6to4 (`2002:abcd::`). Any other address is returned as it is.
pub(crate) fn destination(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else { return ip };
    let s = v6.segments();
    let v4 = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        // `::` and `::1` are addresses of their own.
        [0, 0, 0, 0, 0, 0, 0, 0 | 1] => ip,
        [0, 0, 0, 0, 0, 0 | 0xffff, high, low] => v4(high, low),
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => v4(high, low),
        [0x2002, high, low, ..] => v4(high, low),
        _ => ip,
    }
}

/// This machine: loopback, or `0.0.0.0` and `::`, which connect to it as well.
pub(crate) fn is_this_machine(ip: IpAddr) -> bool {
    ip.is_loopback() || ip.is_unspecified()
}

/// Ranges that are never a public host and that `IpAddr` has no stable method
/// for. `198.18.0.0/15` is left out: some local proxies answer DNS with it.
pub(crate) fn is_reserved(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => match v4.octets() {
            // "This network", carrier-grade NAT (which Tailscale uses), protocol
            // assignments, multicast and future use.
            [0, ..] | [224..=255, ..] => true,
            // Two of these are public anycast services.
            [192, 0, 0, last] => !matches!(last, 9 | 10),
            [100, second, ..] => second & 0xc0 == 64,
            _ => false,
        },
        // Multicast and the old site-local range.
        IpAddr::V6(v6) => v6.is_multicast() || v6.segments()[0] & 0xffc0 == 0xfec0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn ipv6_forms_reach_the_ipv4_address_inside() {
        for form in [
            "::ffff:100.64.0.1",
            "::100.64.0.1",
            "64:ff9b::100.64.0.1",
            "2002:6440:1::7",
            "100.64.0.1",
        ] {
            assert_eq!(destination(ip(form)), ip("100.64.0.1"), "{form}");
        }
        for own in ["::", "::1", "2001:db8::1", "64:ff9b:1::1", "fd00::1"] {
            assert_eq!(destination(ip(own)), ip(own), "{own}");
        }
    }

    #[test]
    fn reserved_ranges_end_where_public_addresses_begin() {
        for reserved in [
            "0.1.2.3",
            "100.64.0.0",
            "100.127.255.255",
            "192.0.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "ff02::1",
            "fec0::1",
        ] {
            assert!(is_reserved(ip(reserved)), "{reserved}");
        }
        for public in [
            "1.0.0.1",
            "100.63.255.255",
            "100.128.0.0",
            "192.0.0.9",
            "192.0.1.1",
            "223.255.255.255",
            "2606:4700::1111",
        ] {
            assert!(!is_reserved(ip(public)), "{public}");
        }
        assert!(is_this_machine(ip("::")));
        assert!(is_this_machine(ip("0.0.0.0")) && is_this_machine(ip("127.8.8.8")));
    }
}
