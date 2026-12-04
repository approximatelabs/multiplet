//! The WireGuard tunnel check of the host's periodic observation (`Host::wireguard_check`,
//! `Host::wireguard_repair`): it reads the VMs from the observe request's fleet document,
//! and its failure never fails the observation. Fake keys only; no tunnel is brought up.

mod common;

use common::*;
use common::group_d::put_json;
use driver::doc::{Value, DocExt as _};
use std::path::{Path, PathBuf};

/// The observe request's document as the host reads it.
fn fleet_document(doc: Value) -> driver::hostops::FleetDocument {
    serde_json::from_value(doc).unwrap()
}

/// The fleet document as the controller sends it: the VMs are under its own `spec`.
fn document() -> Value {
    json(r#"{"apiVersion": "multiplet/v1", "kind": "Fleet", "metadata": {"name": "f"},
             "spec": {"vms": [{"id": "vm-0", "network": {"internet": true, "capture": "proxy"}}]}}"#)
}

struct Fleet {
    world: World,
    work: PathBuf,
    config: PathBuf,
    _pool: tempfile::TempDir,
}

/// A running fleet whose network record gives vm-0 a tunnel exit, on slot `slot`.
fn fleet(slot: i64) -> Fleet {
    let world = World::new();
    let base = world.root();
    let work = base.join("projects/f");
    mkdirs(&work.join("runtime"));
    let config = base.join("platform.json");
    put_json(&config, &dict(vec![("controlRoot", Value::String(s(&base))), ("hostRoot", Value::String(s(&base.join("host"))))]));
    // Written as the file is, so that a broken section (a slot no lease can be) can be too.
    write_network(&work, serde_json::json!({"owner": "abcdef0123456789", "slot": slot, "lease": "leased", "layout": 2, "addresses": {"vm-0": {
        "ip": "10.140.1.2", "tap": "mtabcdef0000", "index": 0, "exit": {"tunnel": "t0", "device": "mpwgabcdef000", "dns": "10.64.0.1"}}}}));
    let pool = tempfile::tempdir().unwrap();
    multiplet_config::set_thread(multiplet_config::config_with(serde_json::json!({"network.wireguard_dir": pool.path()})));
    let _rec = &world.rec;
    Fleet { world, work, config, _pool: pool }
}

/// The fleet record's network section, as stored.
fn network_of(work: &Path) -> serde_json::Value {
    let file = kernel::fleet_record::home(work).unwrap().join(kernel::fleet_record::NAME);
    serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(file).unwrap()).unwrap()["network"].clone()
}

fn write_network(work: &Path, section: serde_json::Value) {
    let home = kernel::fleet_record::home(work).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(kernel::fleet_record::NAME), serde_json::json!({"network": section}).to_string()).unwrap();
}

/// The tunnel check of one observation pass: `{"wireguard": report}`, or `{}` for none. It
/// answers a report, never an error, so it cannot fail the observation it rides on.
fn observe(f: &Fleet, doc: Value) -> Value {
    let doc = fleet_document(doc);
    let config = driver::system::read_platform(&f.config).unwrap().unwrap();
    let host = driver::host::Host::new(config, f.world.deps()).unwrap();
    let mut observation = driver::hostops::Observation::default();
    host.wireguard_check("abcdef0123456789", &f.work, &doc, &mut observation);
    Value::Object(observation.rest)
}

#[test]
fn the_vms_are_read_from_the_fleet_documents_own_spec() {
    let vms = driver::host::fleet_vms(&fleet_document(document())).unwrap();
    assert_eq!(vms.len(), 1);
    assert!(vms[0].network.internet);
    for spec in [r#"{"spec": {}}"#, r#"{"spec": {"vms": null}}"#] {
        let error = driver::host::fleet_vms(&fleet_document(json(spec))).unwrap_err();
        assert!(error.to_string().contains("spec.vms"), "{spec}: {error}");
    }
}

#[test]
fn a_broken_network_section_is_the_checks_error_and_the_observation_answers() {
    // A slot no lease can be: the section does not read, the check reports it, nothing is run.
    let f = fleet(300);
    let observation = observe(&f, document());
    let report = observation.item("wireguard").unwrap();
    assert_eq!(report.item("running").unwrap(), &Value::Bool(true));
    let error = report.item("error").unwrap().as_str().unwrap().to_owned();
    assert!(error.contains("the fleet record's network"), "{error}");
    assert!(!error.contains("'vms'"), "{error}");
}

#[test]
fn a_failing_tunnel_check_is_reported_and_never_fails_the_observation() {
    let f = fleet(140);
    let observation = observe(&f, json(r#"{"spec": {}}"#));

    let error = observation.item("wireguard").unwrap().item("error").unwrap().as_str().unwrap().to_owned();
    assert!(error.starts_with("tunnel check failed: "), "{error}");
    assert!(error.contains("spec.vms"), "{error}");
}

#[test]
fn a_persisting_check_error_is_reported_once_and_its_end_once() {
    // A fleet document without VMs: the check fails the same way every pass.
    let f = fleet(140);
    let broken = || json(r#"{"spec": {}}"#);
    let first = observe(&f, broken());
    assert!(first.item("wireguard").unwrap().item("error").is_ok());
    for _ in 0..3 {
        let again = observe(&f, broken());
        assert_eq!(again.find("wireguard").unwrap(), None, "the same error is not reported every pass");
    }
    // The fleet no longer has tunnel exits: the check passes, and its end is reported once.
    let mut network = network_of(&f.work);
    network["addresses"]["vm-0"].as_object_mut().unwrap().remove("exit");
    write_network(&f.work, network);
    let recovered = observe(&f, document());
    let report = recovered.item("wireguard").unwrap();
    assert!(report.item("recovered").unwrap().as_str().unwrap().contains("spec.vms"));
    assert_eq!(observe(&f, document()).find("wireguard").unwrap(), None);
}

#[test]
fn a_fleet_set_up_by_an_earlier_version_is_not_checked_until_its_own_stop() {
    // No `wireguard_layout` in its record: its tunnels (an earlier version's rules and
    // marks) are left exactly as they are; the observation carries no tunnel report.
    let f = fleet(300);
    let mut network = network_of(&f.work);
    network["layout"] = 1.into();
    network["slot"] = 140.into();
    write_network(&f.work, network);
    let observation = observe(&f, document());
    assert!(observation.item("wireguard").is_err(), "{observation:?}");
    // Nor is a released record (a stopped fleet whose pass read the record before the stop).
    let f = fleet(300);
    let mut network = network_of(&f.work);
    network["lease"] = "released".into();
    network["slot"] = 140.into();
    write_network(&f.work, network);
    assert!(observe(&f, document()).item("wireguard").is_err());
}
