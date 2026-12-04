//! Evaluates generated nftables rules for VM reachability, source guards, and egress policy.

mod common;

use common::spec;
use network::{bandwidth, egress, network as net};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const UID: &str = "abcdef0123456789";
const SLOT: i64 = 140;

/// Reads a `peer_rules` script back and decides a new connection.
struct Evaluator {
    sets: HashMap<String, HashSet<String>>,
    rules: Vec<String>,
    cidr: String,
}

impl Evaluator {
    fn new(script: &str) -> Evaluator {
        let mut sets = HashMap::new();
        for line in script.lines() {
            // set (\w+) \{ type ipv4_addr;(.*) \}$
            let Some(rest) = line.trim_start().strip_prefix("set ") else { continue };
            let Some((name, body)) = rest.split_once(" { type ipv4_addr;") else { continue };
            let Some(body) = body.strip_suffix(" }") else { continue };
            let elements = body
                .split_once("elements = { ")
                .and_then(|(_, tail)| tail.rsplit_once(" };"))
                .map(|(inner, _)| inner.split(", ").map(str::to_string).collect())
                .unwrap_or_default();
            sets.insert(name.to_string(), elements);
        }
        let chain = script.split_once("chain forward {").unwrap().1.split_once("chain output {").unwrap().0;
        let rules = chain.lines().skip(2).map(str::trim).filter(|l| !l.is_empty() && *l != "}").map(str::to_string).collect();
        let cidr = script.split_once("ip saddr != ").unwrap().1.split_once(" return").unwrap().0.to_string();
        Evaluator { sets, rules, cidr }
    }

    fn matches(&self, word: &str, value: &str) -> bool {
        match word.strip_prefix('@') {
            Some(set) => self.sets[set].contains(value),
            None => value == word,
        }
    }

    fn allows(&self, src: &str, dst: &str) -> bool {
        self.allows_on(src, dst, "tcp", 22)
    }

    fn allows_on(&self, src: &str, dst: &str, protocol: &str, port: i64) -> bool {
        let prefix = format!("{}.", self.cidr.split(".0.0/16").next().unwrap());
        if !(src.starts_with(&prefix) && dst.starts_with(&prefix)) {
            return true;
        }
        for rule in &self.rules {
            let words: Vec<&str> = rule.split_whitespace().collect();
            if words[0] == "ct" || words.get(2) == Some(&"!=") {
                continue;
            }
            if words == ["drop"] {
                return false;
            }
            let (mut ok, mut i) = (true, 0);
            while words[i] != "accept" {
                if words[i..i + 2] == ["ip", "saddr"] {
                    ok &= self.matches(words[i + 2], src);
                } else if words[i..i + 2] == ["ip", "daddr"] {
                    ok &= self.matches(words[i + 2], dst);
                } else if words[i + 1] == "dport" {
                    ok &= words[i] == protocol && words[i + 2].parse::<i64>().unwrap() == port;
                } else {
                    panic!("unexpected rule {rule}");
                }
                i += 3;
            }
            if ok {
                return true;
            }
        }
        panic!("the chain has no final drop");
    }
}

/// Normalize a test document's VMs and compute their assigned addresses.
fn prepared(name: &str) -> (Vec<Value>, Map<String, Value>) {
    let (vms, _, network, _) = spec(name);
    let mut addresses = common::object(&net::address_map(UID, SLOT as u8, &common::decode::<Vec<_>>(&vms), None).unwrap());
    addresses = common::apply_network(&addresses, &network, false);
    (vms, addresses)
}

fn ips(addresses: &Map<String, Value>) -> HashMap<String, String> {
    addresses.iter().map(|(v, a)| (v.clone(), a["ip"].as_str().unwrap().to_string())).collect()
}

// --------------------------------------------------------------------------- Peer rules

struct Rivals {
    ip: HashMap<String, String>,
    script: String,
    net: Evaluator,
}

fn rivals() -> Rivals {
    let (vms, addresses) = prepared("rivals");
    let script = net::peer_rules(UID, SLOT, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap();
    Rivals { ip: ips(&addresses), net: Evaluator::new(&script), script }
}

#[test]
fn test_rival_teams() {
    let r = rivals();
    let (ip, n) = (&r.ip, &r.net);
    // A group with peers: group reaches its own VMs on any port, nobody else.
    assert!(n.allows_on(&ip["north-0000"], &ip["north-0001"], "udp", 5000));
    assert!(!n.allows(&ip["north-0000"], &ip["south-0000"]));
    assert!(n.allows(&ip["south-0001"], &ip["south-0000"]));
    assert!(!n.allows(&ip["south-0000"], &ip["north-0001"]));
    // Directional: the organizer may open connections to north, not back.
    assert!(n.allows(&ip["organizer"], &ip["north-0000"]));
    assert!(!n.allows(&ip["north-0000"], &ip["organizer"]));
    assert!(!n.allows(&ip["organizer"], &ip["south-0000"]));
    // The bench opens 9000/tcp to the three groups and 53/udp to all, nothing else.
    for vm in ["north-0000", "south-0001", "organizer"] {
        assert!(n.allows_on(&ip[vm], &ip["bench"], "tcp", 9000));
        assert!(!n.allows_on(&ip[vm], &ip["bench"], "tcp", 9001));
        assert!(!n.allows_on(&ip[vm], &ip["bench"], "udp", 9000));
        assert!(n.allows_on(&ip[vm], &ip["bench"], "udp", 53));
    }
    // The bench itself has peers: none.
    assert!(!n.allows(&ip["bench"], &ip["north-0000"]));
}

#[test]
fn test_the_table_scopes_to_the_fleet_and_lets_replies_through() {
    let r = rivals();
    assert!(r.script.starts_with("table ip mp_abcdef0123 {}\ndelete table ip mp_abcdef0123\ntable ip mp_abcdef0123 {\n"));
    assert!(r.script.contains("type filter hook forward priority 0; policy accept;"));
    let lines: Vec<&str> = r.script.split_once("chain forward {").unwrap().1.lines().collect();
    assert_eq!(lines[2..5].iter().map(|l| l.trim()).collect::<Vec<_>>(), [
        "ip saddr != 10.140.0.0/16 return", "ip daddr != 10.140.0.0/16 return", "ct state established,related accept"]);
    assert!(r.net.allows("10.141.1.2", &r.ip["bench"])); // not this fleet's packet
    assert!(r.script.contains(
        "chain output {\n\t\ttype filter hook output priority 0; policy accept;\n\
         \t\tip daddr 10.140.0.0/16 icmp type redirect drop\n\t}\n}\n"));
}

#[test]
fn test_rules_scale_with_audiences_not_vms() {
    let r = rivals();
    let (vms, addresses) = prepared("rivals_big"); // north and south with 300 VMs each
    let script = net::peer_rules(UID, SLOT, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap();
    let chain = script.split_once("chain forward {").unwrap().1;
    assert_eq!(Evaluator::new(&script).rules.len(), r.net.rules.len());
    assert!(chain.lines().count() < 20);
    // 600 VMs over three /24s: peers across them are decided the same way.
    let ip = ips(&addresses);
    assert_ne!(addresses["north-0000"]["gateway"], addresses["north-0299"]["gateway"]);
    let evaluator = Evaluator::new(&script);
    assert!(evaluator.allows(&ip["north-0000"], &ip["north-0299"]));
    assert!(!evaluator.allows(&ip["north-0299"], &ip["south-0299"]));
}

#[test]
fn test_peers_all_with_an_exposed_port() {
    let (vms, addresses) = prepared("peers_all_expose");
    let ip = ips(&addresses);
    let evaluator = Evaluator::new(&net::peer_rules(UID, SLOT, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap());
    assert!(evaluator.allows_on(&ip["analyst-0000"], &ip["db"], "tcp", 22));
    assert!(evaluator.allows(&ip["analyst-0000"], &ip["other"]));
    assert!(!evaluator.allows_on(&ip["other"], &ip["db"], "tcp", 5432));
    assert!(!evaluator.allows(&ip["db"], &ip["analyst-0000"]));
}

// --------------------------------------------------------------------------- Address flags

#[test]
fn test_only_a_fleet_without_peer_network_is_isolated() {
    let (plain, _, network, _) = spec("plain2");
    let mut addresses = common::object(&net::address_map(UID, SLOT as u8, &common::decode::<Vec<_>>(&plain), None).unwrap());
    let before = addresses.clone();
    addresses = common::apply_network(&addresses, &network, false);
    assert_eq!(addresses, before);
    for document in ["rivals", "egress_group"] {
        let (_, addresses) = prepared(document);
        assert!(!addresses.values().any(|a| ["routed", "guard", "bridge"].iter().any(|k| a.get(k).is_some())));
    }
}

#[test]
fn test_an_address_from_the_bridge_model_loses_its_bridge_keys() {
    let (_, addresses) = prepared("rivals");
    let (_, _, network, _) = spec("rivals");
    let mut old: Map<String, Value> = addresses
        .iter()
        .map(|(v, a)| {
            let mut a = a.as_object().unwrap().clone();
            a.insert("bridge".into(), json!("mpabcdef01"));
            a.insert("routed".into(), json!(true));
            a.insert("guard".into(), json!(true));
            (v.clone(), Value::Object(a))
        })
        .collect();
    old = common::apply_network(&old, &network, false);
    assert_eq!(old, addresses);
}

// --------------------------------------------------------------------------- Guard rules

#[test]
fn test_a_tap_passes_only_its_own_vms_address() {
    let (vms, addresses) = prepared("rivals");
    let script = net::guard_rules(UID, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap();
    let bench = &addresses["bench"];
    assert!(script.contains(&format!("\"{}\" . {}", bench["tap"].as_str().unwrap(), bench["ip"].as_str().unwrap())));
    assert_eq!(script.matches(" . 10.140.").count(), vms.len());
    assert!(script.contains("iifname \"mtabcdef0*\" iifname . ip saddr != @own drop"));
    assert!(script.contains("type filter hook prerouting priority raw;"));
}

#[test]
fn test_a_vm_has_a_bound_on_its_tracked_connections() {
    // The connection-tracking table is the host's, shared by every fleet.
    let (vms, addresses) = prepared("rivals");
    let script = net::guard_rules(UID, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap();
    assert_eq!(multiplet_config::get().network.vm_connections_max, 16384);
    assert!(script.contains("set flows { type ipv4_addr; size 65535; flags dynamic; }"));
    // After connection tracking (the guard's raw hook is before it), per source address.
    assert!(script.contains(
        "chain flows {\n\t\ttype filter hook prerouting priority mangle; policy accept;\n\
         \t\tiifname \"mtabcdef0*\" ct state new add @flows { ip saddr ct count over 16384 } drop"));
    // Installing it replaces the previous set atomically, as peer_rules does.
    assert!(script.starts_with("table ip mpg_abcdef0123 {}\ndelete table ip mpg_abcdef0123\n"));
}

// --------------------------------------------------------------------------- TAP ingress

#[test]
fn test_ingress_batch() {
    assert_eq!(bandwidth::ingress_batch("mt1", 5.0).unwrap().lines().collect::<Vec<_>>(), [
        "qdisc add dev mt1 ingress",
        "filter add dev mt1 parent ffff: pref 10 protocol all matchall action police rate \
         5000000bit burst 131072 mtu 131072 conform-exceed drop/ok",
    ]);
}

#[test]
fn test_police_bucket() {
    assert_eq!(bandwidth::police_params(1000.0).unwrap().burst_bytes, 6_250_000); // 50 ms at 1 Gbit/s
    assert_eq!(bandwidth::police_params(1.0).unwrap().burst_bytes, 2 * bandwidth::GSO_BYTES);
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(bandwidth::police_params(bad).unwrap_err().underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)));
    }
}

// --------------------------------------------------------------------------- Egress policy

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|i| i.to_string()).collect()
}

#[test]
fn test_host_allowlist() {
    let allow = list(&["*.sec.gov", "sec.gov"]);
    for (host, expected) in [
        (Some("sec.gov"), true), (Some("SEC.GOV."), true), (Some("www.sec.gov"), true), (Some("a.b.sec.gov"), true),
        (Some("evilsec.gov"), false), (Some("sec.gov.evil.com"), false), (Some("gov"), false), (Some(""), false),
        (None, false), (Some("[::1]"), false),
    ] {
        assert_eq!(egress::host_allowed(host, Some(&allow)), expected, "{host:?}");
    }
    assert!(!egress::host_allowed(Some("example.com"), Some(&list(&["*.example.com"]))));
    assert!(egress::host_allowed(Some("anything.example"), None));
    let idn = list(&["*.bücher.example"]);
    assert!(egress::host_allowed(Some("shop.xn--bcher-kva.example"), Some(&idn)));
    assert!(!egress::host_allowed(Some("xn--bcher-kva.example"), Some(&idn)));
    assert!(!egress::host_allowed(Some("shop.xn--bcher-kva.example.invalid"), Some(&idn)));
}

#[test]
fn test_upstream_refusal() {
    assert!(egress::upstream_refusal(&list(&["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"]), &[]).is_none());
    let cgnat = ["100.", "64.0.10"].concat();
    for addresses in [
        vec!["127.0.0.1"], vec!["10.140.1.2"], vec!["192.168.1.1"], vec![cgnat.as_str()], vec!["169.254.169.254"],
        vec!["::1"], vec!["fd00::1"], vec!["::ffff:127.0.0.1"], vec!["224.0.0.1"], vec!["0.0.0.0"],
        vec!["::127.0.0.1"], vec!["64:ff9b::a00:1"], vec!["::ffff:0:10.0.0.1"], vec!["2002:a00:1::"],
        vec!["93.184.216.34", "10.0.0.1"], vec![],
    ] {
        assert!(egress::upstream_refusal(&list(&addresses), &[]).is_some(), "{addresses:?}");
    }
    assert!(egress::upstream_refusal(&list(&["8.8.4.4"]), &list(&["8.8.4.4"])).unwrap().contains("is this host"));
}

#[test]
fn test_the_fleet_is_told_about_the_name_it_asked_for_not_what_it_resolved_to() {
    assert_eq!(egress::refusal_shown("node-name"), "Multiplet egress: node-name is not a reachable public host");
}

#[test]
fn test_proxy_policy_lists_each_proxied_vm() {
    let (vms, addresses) = prepared("proxy_policy");
    let policy = egress::proxy_policy(&common::vm_policy(&vms), &common::decode(&addresses), &[]).unwrap();
    let mut expected = Map::new();
    expected.insert(addresses["scraper"]["ip"].as_str().unwrap().to_string(), json!({"vm": "scraper", "allow": ["sec.gov"], "content": false}));
    expected.insert(addresses["audit"]["ip"].as_str().unwrap().to_string(), json!({"vm": "audit", "allow": null, "content": true}));
    assert_eq!(json!(policy), json!({"schema": egress::POLICY_SCHEMA, "vms": expected}));
    assert!(egress::needs_policy(&common::vm_policy(&vms)));
    let (plain, _, _, _) = spec("capture_requests");
    assert!(!egress::needs_policy(&common::vm_policy(&plain)));
}

#[test]
fn test_content_is_kept_per_vm() {
    let tmp = tempfile::tempdir().unwrap();
    let mut log = egress::EgressLog::new(tmp.path(), "f", false).unwrap();
    let fields = egress::RequestFields {
        vm: Some("10.1.1.2".into()), connection: "c".into(), method: "GET".into(), url: "https://x".into(), host: "x".into(),
        status: Some(200), start: Some(1.0), end: Some(2.0), ..egress::RequestFields::default()
    };
    let kept = log.write_request(&fields, Some(b"q"), Some(b"r"), Some(true)).unwrap();
    let later = egress::RequestFields { start: Some(3.0), ..fields };
    let dropped = egress::EgressLog::new(tmp.path(), "f", true).unwrap().write_request(&later, Some(b"q"), Some(b"r"), Some(false)).unwrap();
    assert_eq!(json!(kept)["content"]["response"]["bytes"], 1);
    assert_eq!(json!(dropped).get("content"), Some(&Value::Null));
}

#[test]
fn test_proxy_env_names_the_policy_file() {
    let env = egress::proxy_env("/r", "f", false, None, Some("/p.json"));
    assert_eq!(env.iter().find(|(k, _)| k == egress::EGRESS_POLICY_ENV).map(|(_, v)| v.as_str()), Some("/p.json"));
    assert!(!egress::proxy_env("/r", "f", false, None, None).iter().any(|(k, _)| k == egress::EGRESS_POLICY_ENV));
}

// --------------------------------------------------------------------------- Shared world

#[test]
fn test_one_game_port_for_the_players_and_for_people() {
    // examples/shared-world.yaml: the world opens 25565 to the players' VMs
    // (the fleet's table) and publishes it on a host address; nothing else.
    let (vms, addresses) = prepared("shared_world");
    let ip = ips(&addresses);
    let evaluator = Evaluator::new(&net::peer_rules(UID, SLOT, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap());
    for player in ["player-0000", "player-0255"] {
        assert!(evaluator.allows_on(&ip[player], &ip["world"], "tcp", 25565));
        assert!(!evaluator.allows_on(&ip[player], &ip["world"], "tcp", 22));
        assert!(!evaluator.allows_on(&ip[player], &ip["world"], "udp", 25565));
        assert!(!evaluator.allows(&ip["world"], &ip[player]));
    }
    assert!(!evaluator.allows_on(&ip["player-0000"], &ip["player-0001"], "tcp", 25565));
    let world = vms.iter().find(|v| v["id"] == "world").unwrap();
    assert_eq!(world["network"]["ports"], json!([{"hostIP": "192.0.2.10", "hostPort": 25565, "guestPort": 25565, "protocol": "tcp"}]));
    let world = common::vm_policy(&vms).into_iter().find(|vm| vm.id == "world").unwrap();
    let expose = world.network.expose.unwrap();
    assert_eq!(expose[0].port, 25565);
    assert_eq!(expose[0].protocol, network::policy::Protocol::Tcp);
    assert_eq!(expose[0].to, network::policy::Audience::Groups(vec!["player".into()]));
}

#[test]
fn golden_network_policy() {
    use sha2::{Digest, Sha256};

    let mut golden = Sha256::new();
    for fleet in ["plain2", "rivals", "rivals_big", "peers_all_expose", "egress_group"] {
        let (vms, addresses) = prepared(fleet);
        golden.update(net::peer_rules(UID, SLOT, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap());
        golden.update(net::guard_rules(UID, &common::vm_policy(&vms), &common::decode(&addresses)).unwrap());
        let policy = egress::proxy_policy(&common::vm_policy(&vms), &common::decode(&addresses), &[]).unwrap();
        golden.update(serde_json::to_vec(&policy).unwrap());
        golden.update([u8::from(egress::needs_policy(&common::vm_policy(&vms)))]);
    }

    for address in [
        "8.8.8.8", "100.64.0.1", "127.0.0.1", "169.254.169.254", "10.140.1.3",
        "224.1.1.1", "240.0.0.1", "203.0.113.1", "2606:4700::1111",
        "::ffff:10.0.0.1", "::ffff:0:127.0.0.1", "::192.168.1.1", "64:ff9b::100.64.0.1",
        "fe80::1%eth0", "2002:c000:0201::", "invalid",
    ] {
        let resolved = egress::real_address(address);
        let refusal = egress::upstream_refusal(&[address.into()], &["8.8.8.8".into()]);
        golden.update(serde_json::to_vec(&(resolved.map(|ip| ip.to_string()), refusal)).unwrap());
    }
    for host in ["example.com", "a.example.com", "example.com.evil", "EXAMPLE.COM.",
                 "BÜCHER.example", "xn--bcher-kva.example", "other.test", "[::1]"] {
        for pattern in ["example.com", "*.example.com", "bücher.example"] {
            golden.update([u8::from(egress::host_allowed(Some(host), Some(&[pattern.into()])))]);
        }
    }
    assert_eq!(format!("{:x}", golden.finalize()), "37a2ae889b188c3289056e21594e91e63311257b42167a303b5d75582025058a");
}
