//! Host driver network policy tests: the egress policy `proxy_start` writes,
//! advertised capabilities, and per-VM registry entries (`common::group_c::INPUTS`).

mod common;

use common::group_c::*;
use driver::doc::DocExt as _;
use common::*;
use driver::driver::{registry_view, PROTOCOL};
use driver::doc::{self, Value};
use std::path::Path;

const UID: &str = "abcdef0123456789";
const SLOT: i64 = 140;

// ---- Egress policy

/// Host.proxy_start writes each VM's allowlist, keyed by its address, to the policy file the
/// proxy is started with, and refuses to add policy VMs to a proxy that predates policies.
#[test]
fn test_proxy_start_writes_the_policy_and_refuses_an_old_proxy() {
    let prepared = input("np_allow");
    let (fleet_spec, addresses) = (prepared.item("spec").unwrap(), prepared.item("addresses").unwrap());
    let vms = fleet_spec.item("vms").unwrap();
    let world = World::new();
    let rec = &world.rec;
    proxy_launch(rec);
    let work = world.root().join("projects/p");
    network::record::hold(&work, UID, SLOT as u8, driver::driver::typed(addresses).unwrap()).unwrap();
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]));
    host.proxy_start(UID, &work, SLOT as u8, &driver::driver::typed::<Vec<_>>(vms).unwrap()).unwrap();
    let policy_file = work.join("network").join("egress-policy.json");
    let started = rec.calls_of("egress.start_proxy");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].item("policy").unwrap(), &Value::String(s(&policy_file)));
    assert_eq!(read_json(&policy_file), prepared.item("policy").unwrap().clone());
    assert!(work.join("network/proxy-ca").join(network::egress::CA_CERT).is_file());
    let features = work.join("network").join("proxy-features.json");
    assert_eq!(read_json(&features).item("pid").unwrap(), &Value::int(std::process::id() as i128));
    // A running proxy from before per-VM policies cannot enforce an allowlist.
    std::fs::remove_file(&features).unwrap();
    assert_raises(host.proxy_start(UID, &work, SLOT as u8, &driver::driver::typed::<Vec<_>>(vms).unwrap()), "ControlError", "predates per-VM egress policies");
}

// ---- Capabilities

/// Capabilities dispatch test for a minimal config (no resource contract, models, or runtime).
/// authority and the resource profile.
#[test]
fn test_the_driver_advertises_them() {

    let world = World::new();
    let rec = &world.rec;
    let tmp = world.root();
    let config = tmp.join("platform.json");
    write(&config, &doc::dumps(&dict(vec![("hostRoot", Value::String(s(&tmp))), ("models", Value::dict())])));
    rec.returns("storage_health.status", Value::dict());
    for (nft, expected) in [(Some("/usr/sbin/nft"), true), (None, false)] {
        rec.on("find_executable", move |call| Ok(if call.str("cmd") == "nft" { serde_json::json!(nft) } else { Value::Null }));
        let request = dict(vec![("protocol", serde_json::json!(PROTOCOL)), ("operation", serde_json::json!("capabilities"))]);
        let answer = driver::dispatch::dispatch(&request, &config, Path::new("/x"), &world.deps()).unwrap();
        let caps = answer.item("capabilities").unwrap();
        assert_eq!(caps.contains("peer_policy").unwrap(), expected, "nft={nft:?}");
        assert!(caps.contains("egress_allowlist").unwrap(), "nft={nft:?}");
    }
}

// ---- Registry

#[test]
fn test_vms_json_lists_groups_peers_and_exposed_ports() {
    let world = World::new();
    let _deps = world.deps();
    let rivals = input("np_rivals");
    let vms = registry_view(&common::registry_spec(rivals.item("spec").unwrap()), &Default::default(), &driver::driver::typed(rivals.item("addresses").unwrap()).unwrap(), None).unwrap().vms;
    let vms: Vec<Value> = vms.iter().map(|v| serde_json::to_value(v).unwrap()).collect();
    let bench = vms.iter().find(|v| v.item("id").unwrap() == &serde_json::json!("bench")).unwrap();
    assert_eq!(bench.item("groups").unwrap(), &strs(&["bench"]));
    assert_eq!(bench.item("peers").unwrap(), &serde_json::json!("none"));
    assert_eq!(bench.item("expose").unwrap().index(0).unwrap(), &json(r#"{"port": 9000, "protocol": "tcp", "to": ["north", "south", "organizer"]}"#));
    let plain = input("np_plain");
    let vms = registry_view(&common::registry_spec(plain.item("spec").unwrap()), &Default::default(), &driver::driver::typed(plain.item("addresses").unwrap()).unwrap(), None).unwrap().vms;
    let vms: Vec<Value> = vms.iter().map(|v| serde_json::to_value(v).unwrap()).collect();
    for key in ["groups", "peers", "expose"] {
        assert!(!vms[0].contains(key).unwrap(), "{key}");
    }
}

// ---- Shared world

/// "examples/shared-world.yaml: the world opens 25565 to the players' VMs (the fleet's
/// table) and publishes it on a host address; nothing else."
///
/// Verify what the host driver registry lists for the world VM's published ports.
#[test]
fn test_one_game_port_for_the_players_and_for_people() {

    let _world = World::new();
    let (fleet_spec, addresses) = shared_world();
    let listed = registry_view(&common::registry_spec(&fleet_spec), &Default::default(), &driver::driver::typed(&addresses).unwrap(), None).unwrap().vms;
    let listed: Vec<Value> = listed.iter().map(|v| serde_json::to_value(v).unwrap()).collect();
    let entry = listed.iter().find(|v| v.item("id").unwrap() == &serde_json::json!("world")).unwrap();
    assert_eq!(entry.item("expose").unwrap(), &json(r#"[{"port": 25565, "protocol": "tcp", "to": ["player"]}]"#));
}
