//! Egress proxy observation: a proxy that dies at launch fails the start, and one that
//! dies later is reported by `observe`.
//!
//! The `network` crate evaluates `uses_proxy` for both reference specs.

mod common;

use common::group_a::*;
use driver::doc::DocExt as _;
use common::*;
use driver::doc::Value;
use std::collections::BTreeSet;

#[test]
fn test_observe_reports_a_dead_proxy_for_proxy_fleets_only() {
    let world = World::new();
    observer(&world.rec);
    let work = world.root().join("projects/f");
    // normalize({... "network": {"internet": True, "capture": capture} ...})
    let spec = |capture: &str| json(if capture == "proxy" { specs::SPEC_EGRESS_PROXY } else { specs::SPEC_EGRESS_CONNECTIONS });
    for (name, capture) in [("spec_egress_proxy", "proxy"), ("spec_egress_connections", "connections")] {
        let vm = at(&spec(capture), &["spec", "vms"]).index(0).unwrap().clone();
        let vm: network::policy::Vm = serde_json::from_value(vm).unwrap();
        assert_eq!(vm.network.uses_proxy(), capture == "proxy", "{name}");
    }
    let kinds = |spec: &Value| -> BTreeSet<String> { kinds(&observe(&world, &dict(vec![("workspace", Value::String(s(&work))), ("spec", spec.clone())]))).into_iter().collect() };
    assert!(kinds(&spec("proxy")).contains("egress-proxy-exited"));
    assert!(!kinds(&spec("connections")).contains("egress-proxy-exited"));
    mkdirs(&work.join("network"));
    write(&work.join("network/proxy-process.json"), &driver::doc::dumps(&own_identity()));
    assert!(!kinds(&spec("proxy")).contains("egress-proxy-exited"));
}
