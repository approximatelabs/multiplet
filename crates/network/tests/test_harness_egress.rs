//! The harness's egress rules as text, and the one definition of "public"
//! they are generated from (`egress::not_public`). The kernel's matching, by
//! cgroup, is in test_network_policy_kernel.

mod common;

use network::ip::{collapse, Ip, Net};
use network::{egress, harness_egress, network as net};
use serde_json::{json, Value};

const UID: &str = "abcdef0123456789";

fn cgroup() -> String {
    format!("multiplet.slice/multiplet-host.service/harness/{UID}")
}

fn ip(text: &str) -> Ip {
    Ip::parse(text).unwrap()
}

fn network_of(text: &str) -> Net {
    Net::parse(text, true).unwrap()
}

fn config(extra: Value) -> Value {
    let mut config = json!({"models": {
        "local": {"url": "http://10.20.0.5:30000", "ranks": 8},
        "lan": {"mode": "openai-chat", "url": "http://192.168.7.9:8000/v1", "model": "m", "key_file": "/k", "key_name": "K"},
        "hosted": {"mode": "openai-chat", "url": "https://93.184.216.34/v1", "model": "m", "key_file": "/k", "key_name": "K"},
        "mock": {"mode": "mock"},
    }});
    config.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    config
}

fn set_elements(script: &str, name: &str) -> Vec<String> {
    let line = script.lines().find(|line| line.starts_with(&format!("\tset {name} {{"))).unwrap();
    match line.split_once("elements = { ").and_then(|(_, tail)| tail.split_once(" };")) {
        Some((inner, _)) => inner.split(", ").map(str::to_string).collect(),
        None => Vec::new(),
    }
}

// --------------------------------------------------------------------------- Non-public addresses

#[test]
fn test_every_special_purpose_range_is_not_public() {
    // First and last address of each RFC special-purpose IPv4/IPv6 network.
    let ranges: &[(&str, &str)] = &[
        ("0.0.0.0", "0.255.255.255"),
        ("10.0.0.0", "10.255.255.255"),
        ("100.64.0.0", "100.127.255.255"),
        ("127.0.0.0", "127.255.255.255"),
        ("169.254.0.0", "169.254.255.255"),
        ("172.16.0.0", "172.31.255.255"),
        ("192.0.0.0", "192.0.0.255"),
        ("192.0.0.170", "192.0.0.171"),
        ("192.0.2.0", "192.0.2.255"),
        ("192.168.0.0", "192.168.255.255"),
        ("198.18.0.0", "198.19.255.255"),
        ("198.51.100.0", "198.51.100.255"),
        ("203.0.113.0", "203.0.113.255"),
        ("224.0.0.0", "239.255.255.255"),
        ("240.0.0.0", "255.255.255.255"),
        ("::1", "::1"),
        ("::", "::"),
        ("64:ff9b:1::", "64:ff9b:1:ffff:ffff:ffff:ffff:ffff"),
        ("100::", "100::ffff:ffff:ffff:ffff"),
        ("2001::", "2001:1ff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("2001:db8::", "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("2002::", "2002:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("3fff::", "3fff:fff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("fc00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("fec0::", "feff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("ff00::", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
    ];
    for &(first, last) in ranges {
        for address in [first, last] {
            assert!(!egress::is_public(&egress::real_address(address).unwrap()), "{address}");
        }
    }
}

#[test]
fn test_public_addresses_are_public() {
    for value in ["93.184.216.34", "8.8.8.8", "1.1.1.1", "2606:4700::1111", "2001:200::1", "64:ff9b::808:808", "::ffff:8.8.8.8"] {
        assert!(egress::is_public(&egress::real_address(value).unwrap()), "{value}");
    }
}

#[test]
fn test_ipv6_forms_of_a_private_ipv4_address_are_not_public_on_the_wire() {
    // A firewall sees the IPv6 address as sent: the IPv4 forms are in the IPv6 list too.
    let cgnat = ["64:ff9b::", "6440:1"].concat();
    for value in ["64:ff9b::a00:1", "::ffff:0:a00:1", "::7f00:1", "::ffff:7f00:1", cgnat.as_str()] {
        assert!(!egress::is_public(&ip(value)), "{value}");
    }
    assert!(egress::is_public(&ip("64:ff9b::808:808")));
}

#[test]
fn test_the_lists_are_collapsed() {
    for version in [4u8, 6] {
        let nets = egress::not_public_of(version);
        assert_eq!(nets, collapse(nets));
        assert!(nets.iter().all(|n| n.version() == version));
    }
}

// --------------------------------------------------------------------------- Allowed destinations

fn endpoints() -> Vec<String> {
    // a fleet's own endpoints: ports 8443, 443
    vec!["http://trusted.lan:8443/v1".to_string(), "https://172.16.3.4/v1".to_string()]
}

fn allowed(cfg: &Value, nameservers: &[Ip], endpoints: &[String]) -> harness_egress::Allowed {
    harness_egress::allowed(&common::decode(cfg), Some(nameservers), endpoints.iter().map(String::as_str)).unwrap()
}

#[test]
fn test_the_nodes_model_servers_are_allowed_on_their_ports_only() {
    let allowed = allowed(&config(json!({})), &[ip("127.0.0.53")], &[]);
    assert_eq!(allowed.allow, [(network_of("10.20.0.5/32"), 30000), (network_of("192.168.7.9/32"), 8000), (network_of("93.184.216.34/32"), 443)]);
    assert_eq!(allowed.dns, [ip("127.0.0.53")]);
}

#[test]
fn test_the_operators_allow_list_is_open_on_the_fleets_endpoint_ports_only() {
    let cfg = config(json!({"modelEndpoints": {"allow": ["198.51.100.0/24", "172.16.3.4", "fd00::7", "name-that-does-not-exist.invalid"]}}));
    let allow = allowed(&cfg, &[ip("127.0.0.53")], &endpoints()).allow;
    for item in ["198.51.100.0/24", "172.16.3.4/32", "fd00::7/128"] {
        for port in [443, 8443] {
            assert!(allow.contains(&(network_of(item), port)), "{item} {port}");
        }
    }
    assert!(!allow.contains(&(network_of("198.51.100.0/24"), 8000)));
    // A fleet that names no endpoint of its own reaches nothing through the list.
    assert!(!allowed(&cfg, &[ip("127.0.0.53")], &[]).allow.iter().any(|pair| pair.0 == network_of("198.51.100.0/24")));
}

#[test]
fn a_publish_typo_or_null_config_does_not_block_harness_rules() {
    let broken = json!({
        "publish": {"adresses": [1], "reservedPorts": [1.5]},
        "service": {"port": 1.5},
        "health": "nope",
        "models": {"local": {"url": "http://10.20.0.5:9"}}
    });
    let platform: network::policy::HarnessPlatform = common::decode(&broken);
    let allowed = harness_egress::allowed(&platform, Some(&[ip("127.0.0.53")]), std::iter::empty()).unwrap();
    assert!(allowed.allow.iter().any(|(_, port)| *port == 9));
    let empty: network::policy::HarnessPlatform = common::decode(&Value::Null);
    assert!(harness_egress::allowed(&empty, Some(&[]), std::iter::empty()).unwrap().allow.is_empty());
    assert_eq!(json!(ports_limit(&broken)), json!({"max_published_ports": 0}));
}

fn ports_limit(config: &Value) -> serde_json::Value {
    json!(network::ports::published_limits(config).unwrap())
}

#[test]
fn test_endpoint_ports() {
    assert_eq!(common::decode::<network::policy::FleetEndpoints>(&json!({"endpoints": {"a": {"url": "http://h:1/v1"}, "b": {}}})).urls().collect::<Vec<_>>(), ["http://h:1/v1"]);
    assert!(network::policy::FleetEndpoints::default().urls().next().is_none());
    assert_eq!(harness_egress::host_port(Some("http://h/v1")), Some(("h".to_string(), 80)));
    assert_eq!(harness_egress::host_port(Some("http://h:99999/v1")), None);
}

#[test]
fn test_resolvers_from_resolv_conf() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("resolv.conf");
    std::fs::write(&path, "# comment\nnameserver 127.0.0.53\nnameserver fe80::1%eth0\nnameserver 9.9.9.9\noptions edns0\nsearch example\n").unwrap();
    assert_eq!(harness_egress::resolvers(&path).unwrap(), [ip("127.0.0.53"), ip("fe80::1"), ip("9.9.9.9")]);
    assert_eq!(allowed(&json!({}), &harness_egress::resolvers(&path).unwrap(), &[]).dns, [ip("9.9.9.9"), ip("127.0.0.53"), ip("fe80::1")]);
    assert!(harness_egress::resolvers(std::path::Path::new("/nonexistent/resolv.conf")).unwrap().is_empty());
}

// --------------------------------------------------------------------------- Rule generation

fn script(slot: Option<u8>) -> String {
    let allowed = allowed(&config(json!({"modelEndpoints": {"allow": ["172.16.3.4", "fd00::7"]}})), &[ip("127.0.0.53")], &endpoints());
    harness_egress::rules(UID, &cgroup(), slot, &allowed)
}

fn index(script: &str, needle: &str) -> usize {
    script.find(needle).unwrap_or_else(|| panic!("{needle} is not in the script"))
}

#[test]
fn test_the_table_replaces_itself_and_matches_the_fleets_harness_cgroup() {
    let script = script(Some(140));
    assert!(script.starts_with(&format!("table inet mph_{0} {{}}\ndelete table inet mph_{0}\n", &UID[..10])));
    assert!(script.contains("type filter hook output priority filter; policy accept;"));
    assert!(script.contains(&format!("socket cgroupv2 level 4 \"{}\" jump harness", cgroup())));
    // Established flows never reach the cgroup lookup: only a new connection is judged.
    assert!(index(&script, "ct state established,related accept") < index(&script, "socket cgroupv2"));
}

#[test]
fn test_allow_list_content() {
    let script = script(Some(140));
    assert_eq!(set_elements(&script, "allow4"),
               ["93.184.216.34 . 443", "172.16.3.4 . 443", "192.168.7.9 . 8000", "172.16.3.4 . 8443", "10.20.0.5 . 30000"]);
    assert_eq!(set_elements(&script, "allow6"), ["fd00::7 . 443", "fd00::7 . 8443"]);
    assert_eq!(set_elements(&script, "dns4"), ["127.0.0.53"]);
    assert!(set_elements(&script, "dns6").is_empty());
    assert!(script.contains("ip daddr . tcp dport @allow4 accept"));
    assert!(script.contains("set allow4 { type ipv4_addr . inet_service; flags interval;"));
    assert!(script.contains("meta l4proto { tcp, udp } th dport 53 ip daddr @dns4 accept"));
}

#[test]
fn test_the_hosts_own_addresses_are_dropped_after_the_allowed_pairs() {
    let script = script(Some(140));
    assert!(index(&script, "@allow4 accept") < index(&script, "fib daddr type local drop"));
    assert!(index(&script, "@dns6 accept") < index(&script, "fib daddr type local drop"));
    assert!(index(&script, "10.140.0.0/16") < index(&script, "fib daddr type local drop"));
    assert!(index(&script, "fib daddr type local drop") < index(&script, "@private4 drop"));
}

#[test]
fn test_overlapping_networks_of_one_port_are_collapsed() {
    let allow = harness_egress::Allowed {
        allow: vec![(network_of("10.0.0.0/8"), 80), (network_of("10.1.0.0/16"), 80), (network_of("10.1.0.0/16"), 81)],
        dns: vec![],
    };
    assert_eq!(set_elements(&harness_egress::rules(UID, &cgroup(), None, &allow), "allow4"), ["10.0.0.0/8 . 80", "10.1.0.0/16 . 81"]);
}

#[test]
fn test_the_private_sets_are_the_one_definition() {
    let script = script(Some(140));
    assert_eq!(set_elements(&script, "private4"), egress::not_public_of(4).iter().map(|n| n.to_string()).collect::<Vec<_>>());
    assert_eq!(set_elements(&script, "private6"), egress::not_public_of(6).iter().map(|n| n.to_string()).collect::<Vec<_>>());
    assert!(script.contains("ip daddr @private4 drop"));
    assert!(script.contains("ip6 daddr @private6 drop"));
}

#[test]
fn test_only_its_own_vms_and_only_ssh() {
    let with_vms = script(Some(140));
    assert!(with_vms.contains("ip daddr 10.140.0.0/16 tcp dport 22 accept"));
    // Every `ip daddr 10.<n>.0.0/16` of the script: exactly one fleet range.
    let fleets = with_vms
        .match_indices("ip daddr 10.")
        .filter(|(at, _)| {
            let rest = &with_vms[at + "ip daddr 10.".len()..];
            let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            digits > 0 && rest[digits..].starts_with(".0.0/16")
        })
        .count();
    assert_eq!(fleets, 1);
    assert!(index(&with_vms, "10.140.0.0/16") < index(&with_vms, "@private4 drop"));
    assert!(!script(None).contains("tcp dport 22")); // no VMs: no VM is reachable
}

#[test]
fn test_slot_of_addresses() {
    let addresses = common::object(&net::address_map(UID, 141, &common::decode::<Vec<_>>(&[json!({"id": "a"}), json!({"id": "b"})]), None).unwrap());
    assert_eq!(harness_egress::slot_of(Some(&common::decode(&addresses))).unwrap(), Some(141));
    assert_eq!(harness_egress::slot_of(Some(&net::AddressMap::new())).unwrap(), None);
}

// --------------------------------------------------------------------------- Rule application
// Installing the table for a real cgroup is test_network_policy_kernel's (as root, in private
// namespaces); here only what is refused before any command.

#[test]
fn a_group_outside_the_cgroup_filesystem_or_missing_installs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let missing = std::path::Path::new(harness_egress::CGROUP_FS).join("multiplet-test-missing-group");
    for group in [root.path().join("elsewhere"), missing] {
        assert!(harness_egress::apply(UID, &group, None, &Default::default(), &Default::default()).unwrap().is_none());
    }
}

#[test]
fn a_model_name_is_resolved_and_a_name_that_does_not_resolve_is_skipped() {
    let cfg = json!({"models": {"lan": {"mode": "openai-chat", "url": "http://localhost:8000/v1", "model": "m"}},
                     "modelEndpoints": {"allow": ["name-that-does-not-exist.invalid"]}});
    let allowed = allowed(&cfg, &[], &endpoints());
    assert!(allowed.allow.contains(&(network_of("127.0.0.1/32"), 8000)), "{:?}", allowed.allow);
    assert!(allowed.allow.iter().all(|(_, port)| *port == 8000), "the unresolved name opens nothing: {:?}", allowed.allow);
}
