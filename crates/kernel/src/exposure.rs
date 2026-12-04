//! Address classification shared by the host and archive reader.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn in4(address: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    u32::from(address) & mask == u32::from(Ipv4Addr::from(network)) & mask
}

fn in6(address: Ipv6Addr, network: &str, prefix: u32) -> bool {
    let network: Ipv6Addr = network.parse().unwrap();
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    u128::from(address) & mask == u128::from(network) & mask
}

/// Private IPv4 ranges (RFC 1918, loopback, link-local, documentation, etc.).
fn private4(a: Ipv4Addr) -> bool {
    const PRIVATE: [([u8; 4], u32); 14] = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 0, 170], 31),
        ([192, 0, 2, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([240, 0, 0, 0], 4),
        ([255, 255, 255, 255], 32),
    ];
    const EXCEPTIONS: [([u8; 4], u32); 2] = [([192, 0, 0, 9], 32), ([192, 0, 0, 10], 32)];
    PRIVATE.iter().any(|(n, p)| in4(a, *n, *p)) && !EXCEPTIONS.iter().any(|(n, p)| in4(a, *n, *p))
}

fn global4(a: Ipv4Addr) -> bool {
    !in4(a, [100, 64, 0, 0], 10) && !private4(a)
}

fn mapped(a: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = u128::from(a);
    (bits >> 32 == 0xffff).then(|| Ipv4Addr::from(bits as u32))
}

fn private6(a: Ipv6Addr) -> bool {
    if let Some(v4) = mapped(a) {
        return private4(v4);
    }
    const PRIVATE: [(&str, u32); 11] = [
        ("::1", 128),
        ("::", 128),
        ("::ffff:0.0.0.0", 96),
        ("64:ff9b:1::", 48),
        ("100::", 64),
        ("2001::", 23),
        ("2001:db8::", 32),
        ("2002::", 16),
        ("3fff::", 20),
        ("fc00::", 7),
        ("fe80::", 10),
    ];
    const EXCEPTIONS: [(&str, u32); 6] = [
        ("2001:1::1", 128),
        ("2001:1::2", 128),
        ("2001:3::", 32),
        ("2001:4:112::", 48),
        ("2001:20::", 28),
        ("2001:30::", 28),
    ];
    PRIVATE.iter().any(|(n, p)| in6(a, n, *p)) && !EXCEPTIONS.iter().any(|(n, p)| in6(a, n, *p))
}

/// `(is_loopback, is_link_local, is_global)` of an address.
pub fn properties(address: IpAddr) -> (bool, bool, bool) {
    match address {
        IpAddr::V4(a) => (in4(a, [127, 0, 0, 0], 8), in4(a, [169, 254, 0, 0], 16), global4(a)),
        IpAddr::V6(a) => match mapped(a) {
            Some(v4) => (in4(v4, [127, 0, 0, 0], 8), in4(v4, [169, 254, 0, 0], 16), global4(v4)),
            None => (u128::from(a) == 1, in6(a, "fe80::", 10), !private6(a)),
        },
    }
}

/// Parse an IP address and return its canonical string representation (keeping any `%scope`).
pub fn canonical(text: &str) -> Option<(IpAddr, String)> {
    if let Ok(v4) = text.parse::<Ipv4Addr>() {
        return Some((IpAddr::V4(v4), v4.to_string()));
    }
    let (address, scope) = match text.split_once('%') {
        Some((address, scope)) if !scope.is_empty() && !scope.contains('%') => (address, Some(scope)),
        Some(_) => return None,
        None => (text, None),
    };
    let v6 = address.parse::<Ipv6Addr>().ok()?;
    let shown = match mapped(v6) {
        Some(v4) => format!("::ffff:{v4}"),
        None => v6.to_string(),
    };
    Some((IpAddr::V6(v6), match scope {
        Some(scope) => format!("{shown}%{scope}"),
        None => shown,
    }))
}
