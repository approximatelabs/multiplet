//! Fleet network settings as applied by the host address book and firewall.

mod common;

use common::spec;
use network::network as net;
use serde_json::{json, Map, Value};

const UID: &str = "abcdef0123456789";

/// Address map for a named fixture spec.
fn addresses(name: &str) -> (Vec<Value>, Map<String, Value>) {
    let (vms, _, network, private) = spec(name);
    let mut addresses = common::object(&net::address_map(UID, 140, &common::decode::<Vec<_>>(&vms), None).unwrap());
    addresses = common::apply_network(&addresses, &network, private);
    (vms, addresses)
}

#[test]
fn test_address_keys_only_for_switches_that_are_off() {
    let (_, plain) = addresses("legacy_plain");
    let (bare, _, _, _) = spec("legacy_no_volumes");
    assert_eq!(
        plain,
        common::object(&net::address_map(UID, 140, &common::decode::<Vec<_>>(&bare), None).unwrap())
    );
    let (_, mut solo) = addresses("legacy_solo_private");
    assert_eq!(solo["vm-0001"]["share"], "vms/vm-0001");
    assert_eq!(solo["vm-0001"]["isolated"], true);
    // Each key on its own: a private volume alone, isolation alone.
    let (_, private) = addresses("legacy_private");
    assert_eq!((private["vm-0001"]["share"].as_str(), private["vm-0001"].get("isolated").is_some()), (Some("vms/vm-0001"), false));
    let (_, isolated) = addresses("legacy_solo");
    assert!(isolated["vm-0001"].get("share").is_none());
    // Flipping back clears them (a reserve recomputes from the spec).
    solo = common::apply_network(&solo, &json!({"peerNetwork": true, "messaging": true}), false);
    assert_eq!(solo, plain);
}

// What `setup` puts in the fleet's chains (the peer-network switch, echo, the proxy port and
// NFS only on the fleet's own host addresses) and what teardown removes run as root in
// private namespaces: test_fleet_kernel.
