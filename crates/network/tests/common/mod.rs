//! Shared test fixtures for `multiplet-network`: compact fleet spec builders, what a
//! fleet's record names, and the private namespaces of the root tests (`private`).
#![allow(dead_code)]

pub mod private;

use network::network as net;
use serde_json::{json, Map, Value};

pub fn decode<T: serde::de::DeserializeOwned>(value: &(impl serde::Serialize + ?Sized)) -> T {
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

pub fn object(value: &net::AddressMap) -> Map<String, Value> {
    serde_json::to_value(value).unwrap().as_object().unwrap().clone()
}

pub fn apply_network(addresses: &Map<String, Value>, network: &Value, private: bool) -> Map<String, Value> {
    let mut rows = decode(addresses);
    net::apply_network(&mut rows, network["peerNetwork"].as_bool().unwrap(), private);
    object(&rows)
}

pub fn vm_policy(vms: &[Value]) -> Vec<network::policy::Vm> {
    vms.iter().cloned().map(|vm| serde_json::from_value(vm).unwrap()).collect()
}

pub fn sv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

fn vm(id: &str, network: Value) -> Value {
    json!({"id": id, "image": "golden", "memoryMiB": 2048, "vcpu": 1, "network": network})
}

fn legacy_vms() -> Vec<Value> {
    (0..3)
        .map(|i| {
            json!({
                "id": format!("vm-{i:04}"),
                "image": "worker",
                "memoryMiB": 512,
                "vcpu": 1,
                "network": {"internet": false, "capture": "connections", "captureContent": false}
            })
        })
        .collect()
}

/// Compact native fleet fixtures: `(vms, addresses, network, private)`.
pub fn spec(name: &str) -> (Vec<Value>, Map<String, Value>, Value, bool) {
    let default_net = json!({"peerNetwork": true, "messaging": true});
    let (vms, network, private) = match name {
        "rivals" | "rivals_big" => {
            let count = if name == "rivals_big" { 300 } else { 2 };
            let mut vms = vec![vm(
                "bench",
                json!({
                    "internet": false, "capture": "connections", "groups": ["bench"], "peers": "none",
                    "expose": [
                        {"port": 9000, "protocol": "tcp", "to": ["north", "south", "organizer"]},
                        {"port": 53, "protocol": "udp", "to": "all"}
                    ],
                    "captureContent": false
                }),
            )];
            for group in ["north", "south"] {
                for i in 0..count {
                    vms.push(vm(
                        &format!("{group}-{i:04}"),
                        json!({
                            "internet": false, "capture": "connections", "groups": [group],
                            "peers": [group], "captureContent": false
                        }),
                    ));
                }
            }
            vms.push(vm(
                "organizer",
                json!({
                    "internet": false, "capture": "connections", "groups": ["organizer"],
                    "peers": ["north"], "captureContent": false
                }),
            ));
            (vms, default_net, false)
        }
        "peers_all_expose" => (
            vec![
                vm("db", json!({"internet": false, "capture": "connections", "groups": ["db"], "peers": "none", "expose": [{"port": 5432, "protocol": "tcp", "to": ["analyst"]}], "captureContent": false})),
                vm("analyst-0000", json!({"internet": false, "capture": "connections", "groups": ["analyst"], "peers": "all", "captureContent": false})),
                vm("analyst-0001", json!({"internet": false, "capture": "connections", "groups": ["analyst"], "peers": "all", "captureContent": false})),
                vm("other", json!({"internet": false, "capture": "connections", "groups": ["other"], "peers": "none", "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "plain2" => (
            vec![
                vm("agent-0000", json!({"internet": false, "capture": "connections", "captureContent": false})),
                vm("agent-0001", json!({"internet": false, "capture": "connections", "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "isolated2" => (
            vec![
                vm("agent-0000", json!({"internet": false, "capture": "connections", "captureContent": false})),
                vm("agent-0001", json!({"internet": false, "capture": "connections", "captureContent": false})),
            ],
            json!({"peerNetwork": false, "messaging": true}),
            false,
        ),
        "egress_group" => (
            vec![
                vm("r", json!({"internet": true, "capture": "connections", "captureContent": false})),
                vm("c", json!({"internet": false, "capture": "connections", "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "proxy_policy" => (
            vec![
                vm("scraper", json!({"internet": true, "capture": "proxy", "allow": ["sec.gov"], "captureContent": false})),
                vm("audit", json!({"internet": true, "capture": "proxy", "captureContent": true})),
                vm("offline", json!({"internet": false, "capture": "connections", "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "capture_requests" => (
            vec![
                vm("agent-0000", json!({"internet": true, "capture": "proxy", "captureContent": false})),
                vm("agent-0001", json!({"internet": true, "capture": "proxy", "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "shared_world" => {
            let mut vms = vec![json!({
                "id": "world", "vcpu": 8, "memoryMiB": 16384,
                "startup": {"asset": "0000000000000000000000000000000000000000000000000000000000000000"},
                "image": "golden",
                "network": {
                    "internet": false, "capture": "connections",
                    "ports": [{"hostIP": "192.0.2.10", "hostPort": 25565, "guestPort": 25565, "protocol": "tcp"}],
                    "groups": ["world"], "peers": "none",
                    "expose": [{"port": 25565, "protocol": "tcp", "to": ["player"]}],
                    "captureContent": false
                }
            })];
            for i in 0..256 {
                vms.push(json!({
                    "id": format!("player-{i:04}"), "cpuQuota": 0.5, "memoryMiB": 2048, "image": "golden", "vcpu": 1,
                    "network": {"internet": false, "capture": "connections", "groups": ["player"], "peers": "none", "captureContent": false}
                }));
            }
            (vms, default_net, false)
        }
        "kernel_rivals" => (
            vec![
                vm("bench", json!({"internet": false, "capture": "connections", "groups": ["bench"], "peers": "none", "expose": [{"port": 9000, "protocol": "tcp", "to": ["north", "organizer"]}], "captureContent": false})),
                vm("north-0000", json!({"internet": false, "capture": "connections", "groups": ["north"], "peers": ["north"], "captureContent": false})),
                vm("north-0001", json!({"internet": false, "capture": "connections", "groups": ["north"], "peers": ["north"], "captureContent": false})),
                vm("south", json!({"internet": false, "capture": "connections", "uploadMbps": 8, "groups": ["south"], "peers": "none", "captureContent": false})),
                vm("organizer", json!({"internet": false, "capture": "connections", "groups": ["organizer"], "peers": ["north"], "captureContent": false})),
            ],
            default_net,
            false,
        ),
        "kernel_300" => (
            (0..300)
                .map(|i| vm(&format!("agent-{i:04}"), json!({"internet": false, "capture": "connections", "captureContent": false})))
                .collect(),
            default_net,
            false,
        ),
        "legacy_plain" | "legacy_no_volumes" => (legacy_vms(), default_net, false),
        "legacy_solo" => (legacy_vms(), json!({"peerNetwork": false, "messaging": false}), false),
        "legacy_solo_private" => (legacy_vms(), json!({"peerNetwork": false, "messaging": false}), true),
        "legacy_private" => (legacy_vms(), default_net, true),
        "legacy_no_peers" => (legacy_vms(), json!({"peerNetwork": false, "messaging": true}), false),
        other => panic!("unknown spec {other}"),
    };
    let mut addresses = net::address_map("abcdef0123456789", 140, &vm_policy(&vms), None).unwrap();
    net::apply_network(&mut addresses, network["peerNetwork"].as_bool().unwrap(), private);
    let addresses = object(&addresses);
    (vms, addresses, network, private)
}

/// Everything a fleet's network may have put in place, as its record would name it (its
/// WireGuard links as the kernel lists them): what a teardown under test is given.
pub fn everything(uid: &str, slot: i64, addresses: &network::network::AddressMap) -> network::record::Installed {
    use network::network as net;
    let links = network::effects::run(&sv(&["ip", "-o", "link", "show", "type", "wireguard"]), &network::RunOpts::new().check(false)).unwrap_or_default();
    let prefix = network::wireguard::device_prefix(uid);
    let mut devices = vec![net::gateway_device(uid)];
    devices.extend(links.lines().filter_map(|l| l.split(':').nth(1)).map(|n| n.trim().split('@').next().unwrap_or("").to_owned()).filter(|n| n.starts_with(&prefix) && n.len() == prefix.len() + 2));
    let stem = format!("MP{}", uid.chars().take(10).collect::<String>().to_uppercase());
    network::record::Installed {
        devices,
        nft: vec![format!("ip {}", net::guard_table(uid)), format!("ip {}", net::peer_table(uid)), format!("inet {}", network::harness_egress::table(uid)), format!("ip {}", network::wireguard::nft_table(uid))],
        chains: vec![format!("{stem}I"), format!("{stem}F")],
        nat: addresses.values().filter_map(|a| Some(net::masquerade(slot, &a.ip?.to_string()))).collect(),
        rule_tables: Vec::new(),
    }
}
