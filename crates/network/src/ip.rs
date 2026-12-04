//! Addresses and networks of both versions. Text form is part of the nft decision
//! goldens: an IPv4-mapped IPv6 address ends in a dotted quad. Membership and
//! collapsing adjacent networks live here too.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

/// An IPv4 address, an IPv6 address, or an IPv6 address with a zone. Ordered by
/// version, then value (the order harness egress sorts resolvers in).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Ip {
    V4(u32),
    V6(u128),
    Scoped(u128, String),
}

impl Ip {
    /// Parse one address. Err names the text that was not an address.
    pub fn parse(text: &str) -> Result<Ip, String> {
        if let Ok(v4) = text.parse::<Ipv4Addr>() {
            return Ok(Ip::V4(u32::from(v4)));
        }
        // An IPv6 address may carry a scope ("%eth0"): not empty, no second "%".
        let address = match text.split_once('%') {
            Some((address, scope)) if !scope.is_empty() && !scope.contains(['%', '/']) => address,
            Some(_) => return Err(not_an_address(text)),
            None => text,
        };
        match address.parse::<Ipv6Addr>() {
            Ok(v6) if text.contains('%') => Ok(Ip::Scoped(u128::from(v6), text.split_once('%').unwrap().1.into())),
            Ok(v6) => Ok(Ip::V6(u128::from(v6))),
            Err(_) => Err(not_an_address(text)),
        }
    }

    pub fn version(&self) -> u8 {
        match self {
            Ip::V4(_) => 4,
            Ip::Scoped(..) | Ip::V6(_) => 6,
        }
    }

    pub fn max_prefix(&self) -> u8 {
        match self {
            Ip::V4(_) => 32,
            Ip::Scoped(..) | Ip::V6(_) => 128,
        }
    }

    /// `int(ip)`
    pub fn value(&self) -> u128 {
        match self {
            Ip::V4(v) => *v as u128,
            Ip::Scoped(v, _) | Ip::V6(v) => *v,
        }
    }

    fn with_value(&self, value: u128) -> Ip {
        match self {
            Ip::V4(_) => Ip::V4(value as u32),
            Ip::Scoped(..) | Ip::V6(_) => Ip::V6(value),
        }
    }

    /// Loopback, including an IPv4-mapped address judged by its IPv4 address.
    pub fn is_loopback(&self) -> bool {
        match self {
            Ip::V4(v) => v >> 24 == 127,
            Ip::Scoped(v, _) | Ip::V6(v) => *v == 1 || (v >> 32 == 0xffff && (*v as u32) >> 24 == 127),
        }
    }
}

fn not_an_address(text: &str) -> String {
    format!("{} does not appear to be an IPv4 or IPv6 address", format_args!("{text:?}"))
}

fn hextets(value: u128, count: usize) -> String {
    let groups: Vec<u16> = (0..count).map(|i| (value >> (16 * (count - 1 - i))) as u16).collect();
    // The longest run of zero groups (two or more), the first of equals, becomes "::".
    let (mut best_start, mut best_len, mut start, mut len) = (0usize, 0usize, 0usize, 0usize);
    for (index, group) in groups.iter().enumerate() {
        if *group == 0 {
            if len == 0 {
                start = index;
            }
            len += 1;
            if len > best_len {
                best_start = start;
                best_len = len;
            }
        } else {
            len = 0;
        }
    }
    let text = |part: &[u16]| part.iter().map(|g| format!("{g:x}")).collect::<Vec<_>>().join(":");
    if best_len > 1 {
        format!("{}::{}", text(&groups[..best_start]), text(&groups[best_start + best_len..]))
    } else {
        text(&groups)
    }
}

impl fmt::Display for Ip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ip::V4(v) => write!(f, "{}", Ipv4Addr::from(*v)),
            Ip::Scoped(v, scope) => write!(f, "{}%{scope}", Ip::V6(*v)),
            Ip::V6(v) => {
                if v >> 32 == 0xffff {
                    // The high 96 bits as an address of their own, then the quad.
                    write!(f, "{}:{}", hextets(v >> 32, 8), Ipv4Addr::from(*v as u32))
                } else {
                    f.write_str(&hextets(*v, 8))
                }
            }
        }
    }
}

/// A network address and a prefix length.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Net {
    pub address: Ip,
    pub prefix: u8,
    scope: Option<String>,
}

impl Net {
    fn mask(max: u8, prefix: u8) -> u128 {
        let all = if max == 32 { u32::MAX as u128 } else { u128::MAX };
        if prefix == 0 {
            0
        } else if prefix == max {
            all
        } else {
            all & !((1u128 << (max - prefix)) - 1)
        }
    }

    /// The network of `address` with `prefix` bits, host bits cleared.
    pub fn new(address: Ip, prefix: u8) -> Net {
        let mask = Net::mask(address.max_prefix(), prefix);
        Net { address: address.with_value(address.value() & mask), prefix, scope: None }
    }

    /// The single-address network of `address`.
    pub fn host(address: Ip) -> Net {
        let scope = match &address { Ip::Scoped(_, zone) => Some(zone.clone()), _ => None };
        Net { prefix: address.max_prefix(), address: address.with_value(address.value()), scope }
    }

    /// `address` or `address/prefix`; for IPv4 also `address/netmask`. When `strict`,
    /// host bits set in the address are an error.
    pub fn parse(text: &str, strict: bool) -> Result<Net, String> {
        let invalid = || format!("{} does not appear to be an IPv4 or IPv6 network", format_args!("{text:?}"));
        let (address, suffix) = match text.split_once('/') {
            Some((address, suffix)) => (address, Some(suffix)),
            None => (text, None),
        };
        let scope = address.split_once('%').map(|(_, scope)| scope.to_owned());
        let address = Ip::parse(address).map_err(|_| invalid())?;
        let max = address.max_prefix();
        let prefix = match suffix {
            None => max,
            Some(suffix) if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) => {
                match suffix.parse::<u32>() {
                    Ok(p) if p <= max as u32 => p as u8,
                    _ => return Err(invalid()),
                }
            }
            Some(suffix) if max == 32 => {
                let mask = suffix.parse::<Ipv4Addr>().map(u32::from).map_err(|_| invalid())?;
                if mask.leading_ones() + mask.trailing_zeros() == 32 {
                    mask.leading_ones() as u8
                } else if (!mask).leading_ones() + (!mask).trailing_zeros() == 32 {
                    (!mask).leading_ones() as u8 // a host mask
                } else {
                    return Err(invalid());
                }
            }
            Some(_) => return Err(invalid()),
        };
        let mut net = Net::new(address.clone(), prefix);
        if net.address.value() == address.value() { net.scope = scope; }
        if strict && net.address.value() != address.value() {
            return Err(format!("{text} has host bits set"));
        }
        Ok(net)
    }

    pub fn version(&self) -> u8 {
        self.address.version()
    }

    pub fn max_prefix(&self) -> u8 {
        self.address.max_prefix()
    }

    /// `ip in network` (False across versions).
    pub fn contains(&self, ip: &Ip) -> bool {
        self.version() == ip.version() && ip.value() & Net::mask(self.max_prefix(), self.prefix) == self.address.value()
    }

    fn covers(&self, other: &Net) -> bool {
        #[cfg(test)]
        COVER_CHECKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.version() == other.version() && self.prefix <= other.prefix && self.contains(&other.address)
    }

    fn supernet(&self) -> Net {
        if self.prefix == 0 { return self.clone(); }
        Net::new(self.address.clone(), self.prefix - 1)
    }
}

impl fmt::Display for Net {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.address)?;
        if let Some(scope) = &self.scope { write!(f, "%{scope}")?; }
        write!(f, "/{}", self.prefix)
    }
}

/// Summarize runs of individual host addresses, then merge distinct children
/// that share an immediate supernet.
pub fn collapse(networks: &[Net]) -> Vec<Net> {
    let mut hosts = Vec::new();
    let mut nets = Vec::new();
    for net in networks {
        if net.prefix == net.max_prefix() {
            hosts.push(Net::new(net.address.clone(), net.prefix));
        } else {
            nets.push(net.clone());
        }
    }
    hosts.sort();
    hosts.dedup();
    let mut pending: Vec<Net> = Vec::new();
    for mut host in hosts {
        while host.prefix > 0 && pending.last().is_some_and(|n|
            n.prefix == host.prefix && n.supernet() == host.supernet()) {
            pending.pop();
            host = host.supernet();
        }
        pending.push(host);
    }
    pending.extend(nets);
    let mut subnets = indexmap::IndexMap::new();
    while let Some(net) = pending.pop() {
        let parent = net.supernet();
        match subnets.entry(parent.clone()) {
            indexmap::map::Entry::Vacant(slot) => { slot.insert(net); }
            indexmap::map::Entry::Occupied(slot) if slot.get() != &net => {
                slot.swap_remove();
                pending.push(parent);
            }
            _ => (),
        }
    }
    let mut ordered: Vec<_> = subnets.into_values().collect();
    ordered.sort_by_key(|n| (n.version(), n.address.value(), n.prefix));
    let mut kept: Vec<Net> = Vec::new();
    for net in ordered {
        if !kept.last().is_some_and(|n| n.covers(&net)) { kept.push(net); }
    }
    kept
}

#[cfg(test)]
static COVER_CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
mod tests {
    #[test]
    fn collapse_comparison_count() {
        let n = 2048;
        let nets: Vec<_> = (0..n).map(|i| Net::host(Ip::V4((i * 2) as u32))).collect();
        COVER_CHECKS.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(collapse(&nets).len(), n);
        let checks = COVER_CHECKS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            checks <= 2 * n,
            "{checks} coverage comparisons for {n} networks",
        );
    }

    use super::*;

    #[test]
    fn egress_networks_require_unambiguous_addresses_and_strict_prefixes() {
        assert!(Ip::parse("192.0.2.010").is_err());
        assert!(Net::parse("10.1.2.3/8", true).is_err());
        assert_eq!(
            Net::parse("10.0.0.0/255.0.0.0", true).unwrap(),
            Net::parse("10.0.0.0/8", true).unwrap(),
        );
    }

    #[test]
    fn collapse_merges_and_drops() {
        let nets: Vec<Net> = ["224.0.0.0/4", "240.0.0.0/4", "10.0.0.0/8", "10.1.0.0/16", "192.0.2.0/25", "192.0.2.128/25"]
            .iter().map(|t| Net::parse(t, true).unwrap()).collect();
        let text: Vec<String> = collapse(&nets).iter().map(|n| n.to_string()).collect();
        assert_eq!(text, ["10.0.0.0/8", "192.0.2.0/24", "224.0.0.0/3"]);
    }
}
