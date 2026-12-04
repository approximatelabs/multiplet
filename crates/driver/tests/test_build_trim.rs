//! A finished image build keeps its records and logs, not its disks.
//!
//! The driver trims the build workspace (`projects/_build-<tag>`) when a build op
//! ends for good (`Host::trim_build`), removing the base copy and any failed setup
//! VM disk. A build's seeds are dataset versions mounted read-only from the node's
//! cache and are never deleted here.

mod common;

use common::group_c::*;
use driver::doc::DocExt as _;
use common::*;
use driver::errors::Error;
use driver::host::Host;
use driver::doc::Value;
use nodecore::buildqueue::{Build, Trimmed};
use std::path::{Path, PathBuf};


const OPERATION: &str = "0123456789abcdef0123456789abcdef";

fn tag() -> String { format!("img-sha256-{}", "ab".repeat(32)) }

/// "A build workspace as a build op leaves it, and the image store's copy."
fn fill(work: &Path, control: Option<&Path>) -> Option<PathBuf> {
    for (name, text) in [
        ("images/image/prepared.ext4", "the image"),
        ("images/image/prepared.json", "{}"),
        ("images/image/setup.log", "Reading package lists...\nBUILD OK\n"),
        ("preparations/image/vms/setup/root.ext4", "the setup disk"),
        ("preparations/image/vms/setup/console.log", "booted\n"),
        ("inputs/image/setup.sh", "true\n"),
        ("failures.log", "[1] attempt 1: network: reset\n"),
        ("keys/id_ed25519.pub", "key"),
    ] {
        write(&work.join(name), text);
    }
    kernel::fleet_record::update::<Build, _>(work, |build| Ok(build.retired = Some(OPERATION.into()))).unwrap();
    control.map(|control| {
        let stored = control.join("image-store").join(tag()).join("root.ext4");
        write(&stored, "the image"); // a copy of its own (cp --reflink), never a link
        stored
    })
}

const BULK: [&str; 3] = ["images/image/prepared.ext4", "images/image/prepared.json", "preparations/image/vms/setup/root.ext4"];
const KEPT: [&str; 5] = [
    "images/image/setup.log",
    "failures.log",
    "inputs/image/setup.sh",
    "preparations/image/vms/setup/console.log",
    "keys/id_ed25519.pub",
];

struct Fixture {
    world: World,
    root: PathBuf,
    host: Host,
    work: PathBuf,
    request: Value,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    let root = world.root();
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&root.join("host")))), ("controlRoot", Value::String(s(&root)))]));
    let work = root.join("projects/_build-abab");
    let request = dict(vec![
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", Value::String(format!("build-{}", tag()))),
        ("operation", serde_json::json!("build")),
        ("operation_id", serde_json::json!(OPERATION)),
        ("payload", dict(vec![("tags", dict(vec![("image", Value::String(tag()))])), ("build", strs(&["image"]))])),
    ]);
    Fixture { world, root, host, work, request }
}

fn present(work: &Path, names: &[&str]) -> Vec<String> { names.iter().filter(|name| work.join(name).exists()).map(|name| name.to_string()).collect() }

fn all(names: &[&str]) -> Vec<String> { names.iter().map(|name| name.to_string()).collect() }

// ---- Build trim tests

#[test]
fn test_a_built_image_leaves_its_records_and_the_store_keeps_the_image() {
    let f = fixture();
    let stored = fill(&f.work, Some(&f.root)).unwrap();
    assert!(f.host.trim_build(&operation(&f.request), true, None).unwrap());
    assert_eq!(present(&f.work, &BULK), Vec::<String>::new());
    assert_eq!(present(&f.work, &KEPT), all(&KEPT));
    // The published image is a file of its own: what fleets copy their disks from.
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "the image");
    let build = kernel::fleet_record::read::<Build>(&f.work).unwrap();
    assert_eq!((build.trimmed.unwrap(), build.retired), (Trimmed { operation_id: OPERATION.into(), built: true, error: None }, Some(OPERATION.into())));
    // The operation, run again, has nothing to do and never sets up without its seed.
    f.world.rec.raises("Host.prepare", Error::new("Assertion", "set up again"));
    assert_eq!(serde_json::to_string(&f.host.build(&operation(&f.request)).unwrap()).unwrap(), r#"{"status":"stopped","retirement_verified":true}"#);
}

#[test]
fn test_an_image_that_is_not_in_the_store_keeps_its_workspace() {
    let f = fixture();
    fill(&f.work, None);
    assert!(!f.host.trim_build(&operation(&f.request), true, None).unwrap());
    assert_eq!(present(&f.work, &BULK), all(&BULK));
}

#[test]
fn test_a_build_that_failed_for_good_is_trimmed_and_answers_the_same_again() {
    let f = fixture();
    let rec = &f.world.rec;
    fill(&f.work, None);
    let error = Error::control("setup.sh for image image failed (see image/setup.log); last output:\nexit 3");
    assert!(f.host.trim_build(&operation(&f.request), false, Some(&error)).unwrap());
    assert_eq!(present(&f.work, &BULK), Vec::<String>::new());
    assert_eq!(present(&f.work, &KEPT), all(&KEPT));
    rec.raises("Host.prepare", Error::new("Assertion", "set up again"));
    assert_raises(f.host.build(&operation(&f.request)), "ControlError", "setup.sh for image image failed");
    // A new attempt is a new operation: it builds.
    rec.forget("Host.prepare");
    rec.clear();
    // Its setup leaves a real image, which is published and keyed.
    let image = f.work.join("images/image/prepared.ext4");
    rec.on("Host.prepare", move |_| {
        ext4(&image, &[]);
        Ok(json(r#"{"status": "stopped"}"#))
    });
    // The earlier attempt's preparation is this workspace's: cleanup stops it first, and
    // the record says the new operation builds and the earlier one is retired.
    rec.returns("Host.stop", stop_answer());
    f.host.build(&operation(&with(&f.request, vec![("operation_id", Value::String("f".repeat(32)))]))).unwrap();
    assert_eq!(rec.count("Host.prepare"), 1);
    let setup = hostbase::values::hash_parts(&[f.request.item("fleet_uid").unwrap(), &serde_json::json!(":prepare:"), &serde_json::json!("image")]).unwrap();
    assert_eq!(rec.calls_of("Host.stop")[0].item("request").unwrap().item("fleet_uid").unwrap(), &serde_json::json!(&setup[..32]));
    let build = kernel::fleet_record::read::<Build>(&f.work).unwrap();
    assert_eq!((build.operation_id, build.retired), (Some("f".repeat(32)), Some(OPERATION.into())));
    // The same operation again retires nothing more.
    let generation = kernel::fleet_record::generation(&f.work).unwrap();
    f.host.build(&operation(&with(&f.request, vec![("operation_id", Value::String("f".repeat(32)))]))).unwrap();
    assert_eq!((rec.count("Host.stop"), kernel::fleet_record::generation(&f.work).unwrap()), (1, generation));
}

#[test]
fn test_an_attempt_the_controller_runs_again_keeps_its_staged_inputs() {
    let f = fixture();
    fill(&f.work, None);
    for error in [
        Error::capacity("placement does not fit"),
        Error::timeout_expired(&["ssh".to_string()], Some(20.0), None, None),
        Error::new("SignalInterrupt", ""),
    ] {
        assert!(!f.host.trim_build(&operation(&f.request), false, Some(&error)).unwrap(), "{}", error.repr());
    }
    assert_eq!(present(&f.work, &BULK), all(&BULK));
    assert_eq!(kernel::fleet_record::read::<Build>(&f.work).unwrap().trimmed, None);
}

#[test]
fn test_nothing_is_removed_under_a_retained_setup_allocation() {
    let f = fixture();
    fill(&f.work, Some(&f.root));
    let setup = hostbase::values::hash_parts(&[f.request.item("fleet_uid").unwrap(), &serde_json::json!(":prepare:"), &serde_json::json!("image")]).unwrap();
    store_registry(&f.host.root, &dict(vec![(&setup[..32], dict(vec![("work", Value::String(s(&f.work.join("preparations/image"))))]))]));
    assert!(!f.host.trim_build(&operation(&f.request), true, None).unwrap());
    assert_eq!(present(&f.work, &BULK), all(&BULK));
}

#[test]
fn test_a_fleets_workspace_is_never_trimmed() {
    let f = fixture();
    let work = f.root.join("projects/fleet-a");
    fill(&work, Some(&f.root));
    assert!(!f.host.trim_build(&operation(&with(&f.request, vec![("workspace", Value::String(s(&work)))])), true, None).unwrap());
    assert!(work.join("images/image/prepared.ext4").exists());
}

/// The record's write is made to fail with a real IoError: its file is a directory that is
/// not empty, which the rename of the temporary file cannot replace.
#[test]
fn test_a_trim_that_fails_never_fails_the_build() {
    let f = fixture();
    fill(&f.work, Some(&f.root));
    let record = f.root.join("fleet-control/_build-abab/fleet.json");
    std::fs::remove_file(&record).unwrap();
    write(&record.join("in-the-way"), "");
    assert!(!f.host.trim_build(&operation(&f.request), true, None).unwrap());
    // It was the marker's write that failed, and it was reported, not raised.
    let reported: Vec<String> = f.world.rec.calls_of("stderr").iter().map(|line| line.str()).collect();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert!(reported[0].starts_with("build workspace trim failed: "), "{reported:?}");
    assert!(record.is_dir());
}

// ---- Trimmed build API: "What reads a build workspace afterwards still reads it: the
// build log, the build's status, and the next attempt's staging."
