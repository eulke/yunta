//! Classifies a network address by where it reaches: the public internet, a private network,
//! this machine's loopback, a cloud metadata service, or nowhere a client may dial.
//!
//! Every outbound check reads these: provider gateway URLs, the egress proxy, the loopback
//! bridge, knowledge and RAG endpoints, webhooks and OIDC issuers. They decide on the address
//! alone and never resolve a name, so a caller that dials a name classifies each resolved address
//! again. An embedded IPv4-in-IPv6 encoding is classified by the IPv4 address it carries, because
//! a matcher over the outer IPv6 form alone lets a NAT64 or 6to4 address smuggle a forbidden
//! target. The non-global ranges come from the IANA special-purpose registries (RFC 6890),
//! because `std::net` names only some of them and its `is_global` is unstable.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::LazyLock;

use ipnet::{Ipv4Net, Ipv6Net};

/// Complete IANA / RFC 6890 non-global IPv4 CIDR ranges blocked unless explicitly allowed.
static NON_GLOBAL_V4_NETS: LazyLock<Vec<Ipv4Net>> = LazyLock::new(|| {
    [
        // RFC 1122 "this network"
        "0.0.0.0/8",
        // RFC 1918 private
        "10.0.0.0/8",
        // RFC 6598 CGNAT / shared address space
        "100.64.0.0/10",
        // RFC 1122 loopback
        "127.0.0.0/8",
        // RFC 3927 link-local & cloud IMDS
        "169.254.0.0/16",
        // RFC 1918 private
        "172.16.0.0/12",
        // RFC 6890 IETF protocol assignments
        "192.0.0.0/24",
        // RFC 5737 TEST-NET-1
        "192.0.2.0/24",
        // RFC 7526 retired 6to4 relay anycast
        "192.88.99.0/24",
        // RFC 1918 private
        "192.168.0.0/16",
        // RFC 2544 benchmarking
        "198.18.0.0/15",
        // RFC 5737 TEST-NET-2
        "198.51.100.0/24",
        // RFC 5737 TEST-NET-3
        "203.0.113.0/24",
        // RFC 5771 multicast
        "224.0.0.0/4",
        // RFC 1112 reserved & limited broadcast 255.255.255.255/32
        "240.0.0.0/4",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

/// Complete IANA / RFC 6890 non-global IPv6 CIDR ranges blocked unless explicitly allowed.
static NON_GLOBAL_V6_NETS: LazyLock<Vec<Ipv6Net>> = LazyLock::new(|| {
    [
        // RFC 4291 unspecified
        "::/128",
        // RFC 4291 loopback
        "::1/128",
        // RFC 4291 retired IPv4-compatible addresses
        "::/96",
        // RFC 4291 IPv4-mapped (also unwrapped to IPv4 check)
        "::ffff:0:0/96",
        // RFC 6890 IPv4-translated non-global prefix
        "::ffff:0:0:0/96",
        // RFC 6052 IPv4-IPv6 NAT64 well-known prefix
        "64:ff9b::/96",
        // RFC 8215 IPv4-IPv6 local-use NAT64
        "64:ff9b:1::/48",
        // RFC 6666 discard-only
        "100::/64",
        // RFC 3849 documentation
        "2001:db8::/32",
        // RFC 2928 IETF protocol assignments (incl. Teredo)
        "2001::/23",
        // RFC 3056 6to4 (can embed private IPv4)
        "2002::/16",
        // RFC 4193 Unique Local Addresses (ULA)
        "fc00::/7",
        // RFC 4291 link-local unicast
        "fe80::/10",
        // RFC 3879 retired site-local
        "fec0::/10",
        // RFC 4291 multicast
        "ff00::/8",
    ]
    .iter()
    .filter_map(|cidr| cidr.parse().ok())
    .collect()
});

/// Returns `true` if `ip` lies in any IANA/RFC 6890 non-global IPv4 or IPv6 range
/// (private, loopback, link-local, IMDS, CGNAT, NAT64, IPv4-mapped, ULA, multicast, etc.).
#[must_use]
pub fn is_non_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => NON_GLOBAL_V4_NETS.iter().any(|net| net.contains(&v4)),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return NON_GLOBAL_V4_NETS.iter().any(|net| net.contains(&v4));
            }
            NON_GLOBAL_V6_NETS.iter().any(|net| net.contains(&v6))
        }
    }
}

/// Returns `true` if `v4` is a cloud instance metadata address (`169.254.0.0/16` or Alibaba
/// Cloud IMDS `100.100.100.200/32`).
#[must_use]
fn is_metadata_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    (o[0] == 169 && o[1] == 254) || o == [100, 100, 100, 200]
}

/// Returns `true` if `v4` is unconditionally forbidden (`0.0.0.0/8`, `169.254.0.0/16`,
/// `100.100.100.200/32`, multicast `224.0.0.0/4`, or broadcast `255.255.255.255`).
#[must_use]
fn is_forbidden_v4(v4: Ipv4Addr) -> bool {
    v4.octets()[0] == 0 || is_metadata_v4(v4) || v4.is_multicast() || v4.is_broadcast()
}

/// Extracts an embedded IPv4 address from fixed-offset IPv4-in-IPv6 prefixes:
/// `::ffff:0:0/96`, retired `::/96` (excluding `::` and `::1`), `::ffff:0:0:0/96`,
/// `64:ff9b::/96`, and `2002::/16` (6to4).
#[must_use]
fn fixed_embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let b = v6.octets();
    // Retired IPv4-compatible `::/96`, excluding `::` and `::1`.
    if b[..12] == [0; 12] && b[12..16] != [0, 0, 0, 0] && b[12..16] != [0, 0, 0, 1] {
        return Some(Ipv4Addr::new(b[12], b[13], b[14], b[15]));
    }
    // RFC 6890 IPv4-translated `::ffff:0:0:0/96`.
    if b[..12] == [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0] {
        return Some(Ipv4Addr::new(b[12], b[13], b[14], b[15]));
    }
    // RFC 6052 well-known NAT64 `64:ff9b::/96`.
    if b[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
        return Some(Ipv4Addr::new(b[12], b[13], b[14], b[15]));
    }
    // RFC 3056 6to4 `2002::/16`.
    if b[0] == 0x20 && b[1] == 0x02 {
        return Some(Ipv4Addr::new(b[2], b[3], b[4], b[5]));
    }
    None
}

/// Returns the four RFC 6052 embedded IPv4 candidates (`/48`, `/56`, `/64`, `/96`) when `v6`
/// lies in local-use NAT64 `64:ff9b:1::/48` (RFC 8215).
#[must_use]
fn local_nat64_embedded_v4s(v6: Ipv6Addr) -> Option<[Ipv4Addr; 4]> {
    let b = v6.octets();
    if b[..6] != [0x00, 0x64, 0xff, 0x9b, 0x00, 0x01] {
        return None;
    }
    Some([
        // RFC 6052 /48: bits 48..63 + 72..87 (byte 8 is the `u` octet).
        Ipv4Addr::new(b[6], b[7], b[9], b[10]),
        // RFC 6052 /56: bits 56..63 + 72..95.
        Ipv4Addr::new(b[7], b[9], b[10], b[11]),
        // RFC 6052 /64: bits 72..103.
        Ipv4Addr::new(b[9], b[10], b[11], b[12]),
        // RFC 6052 /96: bits 96..127.
        Ipv4Addr::new(b[12], b[13], b[14], b[15]),
    ])
}

/// Returns `true` if `ip` is unconditionally forbidden across all network access modes,
/// including unspecified (`0.0.0.0/8`, `::/128`), link-local (`169.254.0.0/16`, `fe80::/10`),
/// multicast (`224.0.0.0/4`, `ff00::/8`), broadcast (`255.255.255.255`), cloud metadata
/// (`100.100.100.200/32`, `fd00:ec2::254/128`), and embedded IPv4-in-IPv6 encodings (IPv4-mapped,
/// retired IPv4-compatible, IPv4-translated, 6to4, well-known NAT64, and RFC 8215 local-use NAT64
/// metadata/unspecified smuggling).
#[must_use]
pub fn is_unconditionally_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => {
            if v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
            {
                return true;
            }
            if let Some(v4) = fixed_embedded_v4(v6) {
                return is_forbidden_v4(v4);
            }
            if let Some(candidates) = local_nat64_embedded_v4s(v6) {
                if candidates.into_iter().any(is_metadata_v4) {
                    return true;
                }
                let b = v6.octets();
                if b[6..12] == [0; 6] && b[12] == 0 {
                    return true;
                }
            }
            false
        }
    }
}

/// Returns `true` if `host` is one of the three canonical loopback hostnames (`localhost`,
/// `127.0.0.1`, or `::1`), ignoring surrounding IPv6 brackets, trailing DNS dots, and ASCII case.
#[must_use]
pub fn is_canonical_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim_end_matches('.');
    unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed == "127.0.0.1"
        || unbracketed == "::1"
}

/// Returns `true` if `ip` is any loopback address (`127.0.0.0/8`, `::1`, or any embedded
/// IPv4-in-IPv6 prefix carrying `127.0.0.0/8`, including RFC 8215 NAT64 offsets).
#[must_use]
pub fn is_any_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return true;
            }
            if let Some(v4) = fixed_embedded_v4(v6) {
                if v4.is_loopback() {
                    return true;
                }
            }
            if let Some(candidates) = local_nat64_embedded_v4s(v6) {
                if candidates.into_iter().any(|v4| v4.is_loopback()) {
                    return true;
                }
            }
            false
        }
    }
}

/// Returns `true` if `ip` is a cloud instance metadata address: `169.254.0.0/16`,
/// `100.100.100.200`, AWS's `fd00:ec2::254`, or any IPv4-in-IPv6 encoding of an IPv4 one.
#[must_use]
pub fn is_cloud_metadata_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_metadata_v4(v4),
        IpAddr::V6(v6) => {
            if v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) {
                return true;
            }
            if let Some(v4) = fixed_embedded_v4(v6) {
                return is_metadata_v4(v4);
            }
            if let Some(candidates) = local_nat64_embedded_v4s(v6) {
                return candidates.into_iter().any(is_metadata_v4);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_and_loopback_ip_classifiers_cover_embedded_ipv6_and_nat64() {
        let parse = |s: &str| s.parse::<IpAddr>().expect("valid ip");
        assert!(is_unconditionally_forbidden_ip(parse("0.0.0.0")));
        assert!(is_unconditionally_forbidden_ip(parse("0.1.2.3")));
        assert!(is_unconditionally_forbidden_ip(parse("169.254.169.254")));
        assert!(is_unconditionally_forbidden_ip(parse("100.100.100.200")));
        assert!(!is_unconditionally_forbidden_ip(parse("127.0.0.1")));
        assert!(!is_unconditionally_forbidden_ip(parse("10.0.0.5")));

        assert!(is_unconditionally_forbidden_ip(parse("::")));
        assert!(is_unconditionally_forbidden_ip(parse("fe80::1")));
        assert!(is_unconditionally_forbidden_ip(parse("fd00:ec2::254")));
        assert!(is_unconditionally_forbidden_ip(parse("ff02::1")));
        assert!(is_unconditionally_forbidden_ip(parse("224.0.0.1")));
        assert!(is_unconditionally_forbidden_ip(parse("255.255.255.255")));
        assert!(is_unconditionally_forbidden_ip(parse("::ffff:224.0.0.1")));
        assert!(is_unconditionally_forbidden_ip(parse(
            "::ffff:255.255.255.255"
        )));
        assert!(!is_unconditionally_forbidden_ip(parse("::1")));
        assert!(!is_unconditionally_forbidden_ip(parse("fd12:3456::1")));

        assert!(is_unconditionally_forbidden_ip(parse(
            "::ffff:169.254.169.254"
        )));
        assert!(is_unconditionally_forbidden_ip(parse("::ffff:0.0.0.1")));
        assert!(is_unconditionally_forbidden_ip(parse("::169.254.169.254")));
        assert!(is_unconditionally_forbidden_ip(parse(
            "::ffff:0:100.100.100.200"
        )));
        assert!(is_unconditionally_forbidden_ip(parse(
            "64:ff9b::169.254.169.254"
        )));
        assert!(is_unconditionally_forbidden_ip(parse("64:ff9b::0.0.0.1")));
        assert!(is_unconditionally_forbidden_ip(parse("2002:a9fe:a9fe::1")));
        assert!(is_unconditionally_forbidden_ip(parse("2002:0001:0203::1")));
        assert!(!is_unconditionally_forbidden_ip(parse("2002:0a00:0005::1")));

        // RFC 8215 local-use NAT64 `64:ff9b:1::/48`: legitimate private endpoints stay allowed,
        // while metadata across all 4 RFC 6052 offsets and `/96` unspecified are rejected.
        assert!(!is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1::10.0.0.5"
        )));
        assert!(!is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1:0a00:0000:0005::"
        )));
        assert!(is_unconditionally_forbidden_ip(parse("64:ff9b:1::")));
        assert!(is_unconditionally_forbidden_ip(parse("64:ff9b:1::0.0.0.1")));
        assert!(is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1::169.254.169.254"
        )));
        assert!(is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1:a9fe:00a9:fe00::"
        )));
        assert!(is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1:00a9:00fe:a9fe::"
        )));
        assert!(is_unconditionally_forbidden_ip(parse(
            "64:ff9b:1:0000:00a9:fea9:fe00::"
        )));

        assert!(is_canonical_loopback_host("localhost"));
        assert!(is_canonical_loopback_host("LOCALHOST."));
        assert!(is_canonical_loopback_host("127.0.0.1"));
        assert!(is_canonical_loopback_host("::1"));
        assert!(is_canonical_loopback_host("[::1]"));
        assert!(!is_canonical_loopback_host("127.0.0.2"));
        assert!(!is_canonical_loopback_host("foo.localhost"));

        assert!(is_any_loopback_ip(parse("127.0.0.1")));
        assert!(is_any_loopback_ip(parse("127.0.1.1")));
        assert!(is_any_loopback_ip(parse("::1")));
        assert!(is_any_loopback_ip(parse("::ffff:127.0.0.1")));
        assert!(is_any_loopback_ip(parse("::127.0.0.1")));
        assert!(is_any_loopback_ip(parse("64:ff9b::127.0.0.1")));
        assert!(is_any_loopback_ip(parse("64:ff9b:1::127.0.0.1")));
        assert!(is_any_loopback_ip(parse("64:ff9b:1:7f00:0000:0100::")));
        assert!(is_any_loopback_ip(parse("2002:7f00:0001::1")));
        assert!(!is_any_loopback_ip(parse("64:ff9b:1::10.0.0.5")));
        assert!(!is_any_loopback_ip(parse("10.0.0.5")));
    }
}
