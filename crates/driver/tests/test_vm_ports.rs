mod common;

use common::*;
use driver::doc::DocExt as _;
use driver::Value;


#[test]
fn a_port_claim_survives_teardown_retries_until_the_network_is_gone() {
    let world = World::new();
    let host = world.host(serde_json::json!({"hostRoot": s(&world.root())}));
    let binding = serde_json::json!({"hostIP": "192.0.2.10", "hostPort": 25567, "guestPort": 25565, "protocol": "tcp"});
    let vm = serde_json::json!({"id": "service", "network": {"ports": [binding.clone()]}});
    store_registry(&host.root, &serde_json::json!({"a": {"slot": 131, "vms": [vm]}}));
    for _ in 0..2 {
        host.release("a", true).unwrap();
        let records = stored_registry(&host.root);
        let claim = records.item("a").unwrap();
        assert_eq!(claim.item("ports").unwrap(), &list(vec![binding.clone()]));
        assert!(claim.item("networkPending").unwrap().truthy());
        assert_eq!(claim.item("vms").unwrap(), &Value::list());
    }
    host.release("a", false).unwrap();
    assert!(!stored_registry(&host.root).contains("a").unwrap());
}
