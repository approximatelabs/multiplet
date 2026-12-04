//! Placement fencing, withdrawn creates and funding on a real node state: a create the control
//! plane withdrew is refused when it arrives late, an applied one cannot be withdrawn, a copy
//! held at an epoch given up on is not the placement, a held fleet starts once its placement is
//! confirmed, and a funding request is applied once and replayed.
#[path = "support/state.rs"]
mod state;
use serde_json::{json, Value};
use state::{fleet_file, serial, TestNode};

const FLEET: &str = "018f1234-1234-7000-8000-123456789abc";

fn rid(i: u8) -> String {
    format!("018f1234-1234-7000-8000-0000000000{i:02x}")
}

fn create(node: &TestNode, request: &str, lifetime_s: u64, placement: Option<u64>) -> (u16, Value) {
    let mut body = json!({"request_id": request, "fleet_id": FLEET, "lifetime_s": lifetime_s, "spec": fleet_file(1)});
    if let Some(epoch) = placement {
        body["placement"] = json!(epoch);
    }
    node.post("/fleets", &body)
}

fn withdraw(node: &TestNode, body: Value) -> (u16, Value) {
    node.post(&format!("/fleets/{FLEET}/withdraw"), &body)
}

#[test]
fn a_withdrawn_create_is_refused_late_and_an_applied_create_cannot_be_withdrawn() {
    let _turn = serial();
    // Withdrawn before it arrives: withdrawn again on a resend, the late create is 409 and
    // no fleet exists.
    let node = TestNode::new().with_host_service();
    for _ in 0..2 {
        let (status, v) = withdraw(&node, json!({"request_id": rid(1)}));
        assert_eq!((status, v["state"].as_str()), (200, Some("withdrawn")), "{v}");
    }
    let (status, v) = create(&node, &rid(1), 3600, None);
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("withdrawn")), "{v}");
    assert_eq!(node.get(&format!("/fleets/{FLEET}")).0, 404);

    // Created first: a resend replays, another body under the same request id conflicts, and
    // the withdraw finds it applied.
    let node = TestNode::new().with_host_service();
    let (status, v) = create(&node, &rid(1), 3600, None);
    assert_eq!((status, v["fleet_id"].as_str()), (202, Some(FLEET)), "{v}");
    assert_eq!(create(&node, &rid(1), 3600, None), (status, v));
    let (status, v) = create(&node, &rid(1), 7200, None);
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");
    let (status, v) = withdraw(&node, json!({"request_id": rid(1)}));
    assert_eq!((status, v["state"].as_str()), (200, Some("applied")), "{v}");
    // A withdraw naming another request's fleet, or a bad epoch, is refused.
    let (status, v) = node.post(&format!("/fleets/{}/withdraw", rid(9)), &json!({"request_id": rid(1)}));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");
    for body in [json!({"request_id": rid(2), "placement": 0}), json!({"request_id": rid(2), "release": true})] {
        let (status, v) = withdraw(&node, body);
        assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
    }
}

#[test]
fn a_copy_held_at_an_epoch_given_up_on_is_not_the_placement() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    // The create of placement 1 is applied and held, unconfirmed.
    assert_eq!(create(&node, &rid(2), 3600, Some(1)).0, 202);
    // A withdraw of the create of placement 2 finds no fleet at that epoch: withdrawn, and
    // that create is refused when it arrives.
    let (status, v) = withdraw(&node, json!({"request_id": rid(3), "placement": 2}));
    assert_eq!((status, v["state"].as_str()), (200, Some("withdrawn")), "{v}");
    let (status, v) = create(&node, &rid(3), 3600, Some(2));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("withdrawn")), "{v}");
    // The create of placement 1 is the one this node holds.
    let (status, v) = withdraw(&node, json!({"request_id": rid(2), "placement": 1}));
    assert_eq!((status, v["state"].as_str()), (200, Some("applied")), "{v}");
    // Released: the fleet was placed on another node, the unconfirmed copy here ends.
    let (status, v) = withdraw(&node, json!({"request_id": rid(2), "placement": 1, "release": true}));
    assert_eq!((status, v["state"].as_str()), (200, Some("released")), "{v}");
    let (_, view) = node.get(&format!("/fleets/{FLEET}"));
    assert_eq!((&view["control"]["requested"], &view["control"]["stop_reason"]), (&json!("stopped"), &json!("placement_failed")), "{view}");
}

#[test]
fn a_held_fleet_starts_once_its_placement_is_confirmed_and_another_epoch_is_a_conflict() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    assert_eq!(create(&node, &rid(4), 3600, Some(1)).0, 202);
    node.tick();
    let (_, view) = node.get(&format!("/fleets/{FLEET}"));
    assert_ne!(view["phase"], "running", "{view}");
    assert_eq!(view["placement"], json!({"epoch": 1, "confirmed": false}), "{view}");

    let (status, v) = node.post(&format!("/fleets/{FLEET}/placement"), &json!({"placement": 2}));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");
    for _ in 0..2 {
        let (status, v) = node.post(&format!("/fleets/{FLEET}/placement"), &json!({"placement": 1}));
        assert_eq!((status, &v["fleet_id"]), (200, &json!(FLEET)), "{v}");
        assert_eq!(v["placement"]["confirmed"], true, "{v}");
    }
    assert_eq!(node.run(FLEET)["placement"], json!({"epoch": 1, "confirmed": true}));
    let (status, v) = node.post(&format!("/fleets/{FLEET}/placement"), &json!({}));
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
}

#[test]
fn funding_renews_a_cloud_funded_fleet_once_and_a_resend_replays_it() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let mut spec = fleet_file(1);
    spec["spec"]["lifetime"] = json!({"mode": "manual"});
    let body = json!({"request_id": rid(5), "fleet_id": FLEET, "funded_seconds": 60, "spec": spec});
    assert_eq!(node.post("/fleets", &body).0, 202);
    node.run(FLEET);
    let body = json!({"request_id": rid(6), "ceiling_seconds": 600});
    let (status, v) = node.post(&format!("/fleets/{FLEET}/funding"), &body);
    assert_eq!((status, v["fleet_id"].as_str(), &v["funding"]["ceiling_seconds"]), (200, Some(FLEET), &json!(600)), "{v}");
    let epoch = node.get(&format!("/fleets/{FLEET}")).1["control"]["epoch"].clone();
    assert_eq!(node.post(&format!("/fleets/{FLEET}/funding"), &body), (status, v));
    assert_eq!(node.get(&format!("/fleets/{FLEET}")).1["control"]["epoch"], epoch);
    let (status, v) = node.post(&format!("/fleets/{FLEET}/funding"), &json!({"request_id": rid(6), "ceiling_seconds": 900}));
    assert_eq!((status, v["error"]["code"].as_str()), (409, Some("conflict")), "{v}");
    let (status, v) = node.post(&format!("/fleets/{FLEET}/funding"), &json!({"request_id": rid(7)}));
    assert_eq!((status, v["error"]["code"].as_str()), (400, Some("bad_request")), "{v}");
}

#[test]
fn funding_a_fleet_with_a_finite_lifetime_is_refused() {
    let _turn = serial();
    let node = TestNode::new().with_host_service();
    assert_eq!(create(&node, &rid(5), 3600, None).0, 202);
    let (status, v) = node.post(&format!("/fleets/{FLEET}/funding"), &json!({"request_id": rid(6), "ceiling_seconds": 600}));
    assert_eq!((status, v["error"]["message"].as_str()), (400, Some("funding renewal requires a cloud-funded manual fleet")), "{v}");
}

#[test]
fn funding_clears_a_spent_lease_and_the_fleet_runs_again() {
    let _turn = serial();
    let node = TestNode::new().with_fleet_host();
    let mut spec = fleet_file(1);
    spec["spec"]["lifetime"] = json!({"mode": "manual"});
    let body = json!({"request_id": rid(5), "fleet_id": FLEET, "funded_seconds": 1, "spec": spec});
    assert_eq!(node.post("/fleets", &body).0, 202);
    node.run(FLEET);
    // The metered run time passes the funded second: the fleet is stopped for want of funding.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    node.tick();
    node.tick();
    let (_, view) = node.get(&format!("/fleets/{FLEET}"));
    let causes: Vec<_> = view["control"]["constraints"].as_array().unwrap().iter().map(|c| c["cause"].clone()).collect();
    assert_eq!((&view["control"]["effective"], causes), (&json!("stopped"), vec![json!("authorization_exhausted")]), "{view}");
    let spent = view["control"]["epoch"].as_u64().unwrap();

    let body = json!({"request_id": rid(6), "ceiling_seconds": 600});
    let (status, v) = node.post(&format!("/fleets/{FLEET}/funding"), &body);
    assert_eq!((status, &v["funding"]["ceiling_seconds"]), (200, &json!(600)), "{v}");
    let (_, view) = node.get(&format!("/fleets/{FLEET}"));
    assert_eq!((&view["control"]["effective"], &view["control"]["constraints"]), (&json!("running"), &json!([])), "{view}");
    assert_eq!(view["control"]["epoch"].as_u64(), Some(spent + 1), "{view}");
    // A resend replays the answer and changes nothing.
    assert_eq!(node.post(&format!("/fleets/{FLEET}/funding"), &body), (status, v));
    assert_eq!(node.get(&format!("/fleets/{FLEET}")).1["control"]["epoch"].as_u64(), Some(spent + 1));
}
