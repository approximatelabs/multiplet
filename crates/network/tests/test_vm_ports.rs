//! Published VM TCP ports belong to one
//! fleet's native network lifetime.
//!
//! Grammar, the fleetfile, host release, and the controller's submit live in
//! their own crates.

mod common;

use network::error::{Error, Result};
use network::network as net;
use network::ports;
use serde_json::{json, Map, Value};

fn p() -> Value {
    json!({"hostIP": "192.0.2.10", "hostPort": 25567, "guestPort": 25565, "protocol": "tcp"})
}

/// The node's platform publish block that lets P through.
fn publishing() -> Value {
    json!({"publish": {"addresses": ["192.0.2.10"]}})
}

fn policy() -> ports::Policy {
    ports::policy(&publishing()).unwrap()
}

fn machines(change: Value) -> Vec<Value> {
    let mut port = p();
    port.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
    vec![json!({"id": "service", "network": {"ports": [port]}})]
}

fn control(result: Result<()>, why: &str) {
    match result {
        Err(error) if matches!(error.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && error.to_string().contains(why) => {}
        other => panic!("expected a control error matching {why:?}, got {other:?}"),
    }
}

// --------------------------------------------------------------------------- address grammar

#[test]
fn test_the_fleet_networks_cover_every_lease_slot() {
    use network::ip::{Ip, Net as Network};
    let fleet_nets: Vec<_> = network::deps::FLEET_NETWORKS
        .iter()
        .map(|n| Network::parse(n, true).unwrap())
        .collect();
    for slot in net::LEASE_SLOTS {
        let first = Ip::parse(&format!("10.{slot}.0.0")).unwrap();
        let last = Ip::parse(&format!("10.{slot}.255.255")).unwrap();
        assert!(
            fleet_nets.iter().any(|n| n.contains(&first) && n.contains(&last)),
            "lease slot {slot} not covered by FLEET_NETWORKS"
        );
    }
}

// --------------------------------------------------------------------------- Port policy
// The node's publish policy from platform.json (ports.policy, ports.check).

#[test]
fn test_default_policy_publishes_nothing() {
    for config in [json!({}), json!({"publish": null}), json!({"publish": {}}), json!({"publish": {"addresses": []}})] {
        let rules = ports::policy(&config).unwrap();
        assert_eq!(rules.max_ports, 0);
        control(ports::check(&common::decode::<Vec<_>>(&machines(json!({}))), &rules), "does not publish ports");
        ports::check(&common::decode::<Vec<_>>(&[json!({"id": "service", "network": {}})]), &rules).unwrap(); // a fleet without ports is unaffected
        assert_eq!(json!(ports::published_limits(&config).unwrap()), json!({"max_published_ports": 0}));
    }
}

#[test]
fn test_only_listed_addresses_are_published_and_the_error_lists_none() {
    ports::check(&common::decode::<Vec<_>>(&machines(json!({}))), &policy()).unwrap();
    let caught = ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostIP": "192.0.2.11"}))), &policy()).unwrap_err();
    assert!(matches!(caught.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && caught.to_string().contains("not one of this node's publish addresses"));
    let rules = ports::policy(&json!({"publish": {"addresses": ["192.0.2.10", "198.51.100.7"]}})).unwrap();
    let caught = ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostIP": "192.0.2.11"}))), &rules).unwrap_err();
    assert!(matches!(caught.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && !caught.to_string().contains("198.51.100.7"));
    // A spec that bypassed normalize still meets the grammar here.
    control(ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostIP": "127.0.0.1"}))), &policy()), "loopback");
}

#[test]
fn test_reserved_ports_come_from_the_platform_config() {
    let config = json!({
        "publish": {"addresses": ["192.0.2.10"], "reservedPorts": [9090]},
        "service": {"port": 9118},
        "models": {"default": {"url": "http://192.0.2.10:30001"}, "remote": {"url": "https://api.example.com/v1"},
                   "local": {"url": "http://127.0.0.1/v1"}}});
    let rules = ports::policy(&config).unwrap();
    for (port, why) in [(9118, "admin endpoint"), (30001, "model url"), (80, "local model url default"),
                        (9090, "operator reservedPorts"), (28000, "egress proxy"), (28999, "egress proxy")] {
        match ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostPort": port}))), &rules) {
            Err(error) if matches!(error.underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)) && error.to_string().contains("reserved") => {}
            other => panic!("{why}: {other:?}"),
        }
    }
    for port in [8118, 443, 29000, 25567] {
        // the admin port moved; a remote URL's default port is not ours
        ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostPort": port}))), &rules).unwrap();
    }
    assert!(policy().reserved.unwrap().contains_port(8118)); // service.port defaults to 8118
}

#[test]
fn test_per_fleet_cap() {
    let many = vec![json!({"id": "service", "network": {"ports": (0..17).map(|i| {
        let mut port = p();
        port["hostPort"] = json!(20000 + i);
        port
    }).collect::<Vec<_>>()}})];
    control(ports::check(&common::decode::<Vec<_>>(&many), &policy()), "17 published ports exceeds the limit 16");
    assert_eq!(json!(ports::published_limits(&publishing()).unwrap()), json!({"max_published_ports": 16}));
    // The operator raises the cap in the config store.
    multiplet_config::set_thread(multiplet_config::config_with(json!({"limits.max_published_ports": 17})));
    ports::check(&common::decode::<Vec<_>>(&many), &policy()).unwrap();
    assert_eq!(json!(ports::published_limits(&publishing()).unwrap()), json!({"max_published_ports": 17}));
}

#[test]
fn test_operator_errors_in_the_publish_block() {
    for (block, why) in [
        (json!({"addresses": ["127.0.0.1"]}), "loopback"), (json!({"addresses": ["10.130.0.1"]}), "fleet networks"),
        (json!({"addresses": "192.0.2.10"}), "sequence"), (json!({"addresses": ["192.0.2.10"], "hostLocal": ["192.0.2.11"]}), "subset"),
        (json!({"addresses": ["192.0.2.10"], "reservedPorts": [0]}), "reservedPorts"), (json!({"adresses": []}), "unknown"),
    ] {
        control(ports::policy(&json!({"publish": block})).map(|_| ()), why);
    }
    assert_eq!(json!(ports::published_limits(&json!({"publish": {"addresses": ["127.0.0.1"]}})).unwrap()), json!({"max_published_ports": 0}));
}

#[test]
fn persisted_records_keep_nulls_and_whole_floats_and_bad_ports_are_refused() {
    let rules = policy();
    for change in [json!({"hostPort": 70000}), json!({"hostPort": -1.0}), json!({"guestPort": 0}), json!({"protocol": "sctp"})] {
        control(ports::check(&common::decode::<Vec<_>>(&machines(change)), &rules), "1..65535");
    }
    let expose = vec![json!({"id": "db", "network": {"expose": [{"port": 70000.0, "protocol": "tcp"}]}})];
    control(ports::check(&common::decode::<Vec<_>>(&expose), &ports::Policy::default()), "expose");
    let vm: Vec<network::policy::Vm> = common::decode(&json!([{
        "id": "service",
        "network": {
            "internet": null, "captureContent": null, "ports": [{
                "hostIP": "192.0.2.10", "hostPort": 8080.0, "guestPort": 80.0, "protocol": "tcp"
            }],
            "groups": null, "peers": null, "expose": null
        }
    }]));
    assert!(!vm[0].network.internet);
    assert!(vm[0].network.peers.is_none() && vm[0].network.expose.is_none());
    ports::check(&vm, &rules).unwrap();
    assert_eq!(vm[0].network.ports[0].host_port, 8080);
    let bare: Vec<network::policy::Vm> = common::decode(&json!([{"id": "a", "network": null}]));
    assert!(bare[0].network.ports.is_empty());
    let row: net::Address = common::decode(&json!({"index": 0.0, "ip": "10.130.1.2"}));
    assert_eq!(row.index, Some(0));
    let reserved = ports::policy(&json!({
        "publish": {"addresses": ["192.0.2.10"], "reservedPorts": [9090.0], "hostLocal": null},
        "service": {"port": 9118.0}
    })).unwrap();
    control(ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostPort": 9090}))), &reserved), "reserved");
    control(ports::check(&common::decode::<Vec<_>>(&machines(json!({"hostPort": 9118}))), &reserved), "reserved");
    let allocation: ports::Allocation = common::decode(&json!({"vms": null, "ports": null}));
    ports::reserve(&[], &[allocation], None, Some(&rules), None, &[]).unwrap();
}

// --------------------------------------------------------------------------- Host port bindings
// What reserve, apply and setup refuse before they ask the kernel anything. What they do in
// the kernel is test_fleet_kernel's (published ports, as root in private namespaces).

#[test]
fn test_cross_fleet_reservation_is_refused_and_a_retained_port_is_not_probed() {
    let rules = policy();
    let taken = [json!({"vms": machines(json!({}))})];
    match ports::reserve(&common::decode::<Vec<_>>(&machines(json!({}))), &common::decode::<Vec<_>>(&taken), None, Some(&rules), None, &[]) {
        Err(Error::Capacity(_)) => {}
        other => panic!("{other:?}"),
    }
    // The fleet's own earlier allocation: nothing new is wanted, so neither the kernel nor
    // a socket is asked (192.0.2.10 is no address of this host: a probe would fail).
    ports::reserve(&common::decode::<Vec<_>>(&machines(json!({}))), &[], Some(&common::decode(&json!({"vms": machines(json!({}))}))), Some(&rules), None, &[]).unwrap();
}

#[test]
fn test_reservation_rechecks_the_policy() {
    // The node never trusts a spec it did not check: a stored or hand-written
    // spec reaches reserve without the submit check.
    let rules = policy();
    control(ports::reserve(&common::decode::<Vec<_>>(&machines(json!({}))), &[], None, None, None, &[]), "does not publish ports");
    control(ports::reserve(&common::decode::<Vec<_>>(&machines(json!({"hostIP": "127.0.0.1", "hostPort": 30000}))), &[], None, Some(&rules), None, &[]), "loopback");
    control(ports::reserve(&common::decode::<Vec<_>>(&machines(json!({"hostPort": 8118}))), &[], None, Some(&rules), None, &[]), "reserved");
    // nothing published: nothing to refuse
    ports::reserve(&common::decode::<Vec<_>>(&[json!({"id": "plain", "network": {}})]), &[], None, None, None, &[]).unwrap();
}

fn service_address() -> Map<String, Value> {
    [("service".to_string(), json!({"ip": "10.128.1.2"}))].into_iter().collect()
}

#[test]
fn test_apply_refuses_before_writing_any_rule() {
    let rules = policy();
    for (vms, rules, why) in [
        (machines(json!({})), None, "does not publish ports"),
        (machines(json!({"hostIP": "127.0.0.1", "hostPort": 30000})), Some(&rules), "loopback"),
        (machines(json!({"hostIP": "192.0.2.99"})), Some(&rules), "not one of this node's publish addresses"),
    ] {
        control(ports::apply("abcdef", &common::decode::<Vec<_>>(&vms), &common::decode(&service_address()), "MPABCDEF", rules), why);
    }
}

#[test]
fn test_network_setup_refuses_before_touching_the_host() {
    // Refused by the publish check, before global_rules or any iptables call.
    let addresses: Map<String, Value> = [("service".to_string(), json!({"ip": "10.131.1.2"}))].into_iter().collect();
    control(net::setup("abcdef", 131, &common::decode::<Vec<_>>(&machines(json!({}))), &common::decode(&addresses), None, &|_, _| Ok(())).map(drop), "does not publish ports");
}
