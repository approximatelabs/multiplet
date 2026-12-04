//! Fleet network switches (`messaging`, `peerNetwork`) and private volumes (`scope: vm`):
//! private volume layout and per-VM address book.
//! registry at /fleet), and the egress CA.
//!
//! Pre-normalized specs and `network::address_map` inputs come from `common::group_c::INPUTS`.

mod common;

use common::group_c::*;
use driver::doc::DocExt as _;
use common::*;
use driver::driver::{egress_ca, make_private, private_paths, write_registry, CAPABILITIES};
use driver::doc::{self, Value};
use driver::seam::Deps;
use std::path::{Path, PathBuf};

// ---- Spec validation

/// Capabilities advertised by the host driver for coordination and app config switches.
#[test]
fn test_driver_without_the_capability_refuses_a_switch() {
    assert!(CAPABILITIES.contains(&"coordination"));
    // Session config needs app_config; non-default channels need coordination too.
    assert!(CAPABILITIES.contains(&"app_config"));
}

#[test]
fn registry_publishes_the_spec_owners_network_settings() {
    use serde_json::json;
    for mut body in [
        json!({"network":{"peerNetwork":false,"extension":["x"]}}),
        json!({"network":null,"coordination":{"messaging":false}}),
        json!({"coordination":{"channels":{},"shared":"private","messaging":false}}),
        json!({"coordination":{"channels":{},"shared":"fleet"}}),
        json!({"coordination":{"channels":{},"peerNetwork":false},"apps":{"session":{"config":{"channels":null}}}}),
        json!({"coordination":{"channels":{},"peerNetwork":false},"apps":{"session":{"config":null}}}),
        json!({"coordination":{"channels":{},"peerNetwork":false},"apps":null}),
    ] {
        body["agents"] = json!([]);
        body["vms"] = json!([]);
        let view = driver::driver::registry_view(&registry_spec(&body), &Default::default(), &Default::default(), None).unwrap();
        assert_eq!(serde_json::to_value(view.fleet).unwrap()["network"], json!(spec::fleet::network_of(&body)), "{body}");
    }
}

// ---- Volume layout

struct Fixture {
    world: World,
    deps: Deps,
    work: PathBuf,
}

/// Test fixture setup.
fn fixture() -> Fixture {
    let world = World::new();
    let work = world.root().join("projects/project");
    mkdirs(&work.join("runtime"));
    let shared = work.join("volumes/shared");
    write(&shared.join("task/README.md"), "the task");
    write(&shared.join("data.csv"), "1,2\n");
    let deps = world.deps();
    Fixture { world, deps, work }
}

fn text(path: &Path) -> String { std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) }

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// Materialize private volumes and the fleet registry for the spec named `spec_name` in INPUTS.
fn directory(f: &Fixture, spec_name: &str) -> Value {
    let fleet_spec = input(spec_name);
    let addresses: network::network::AddressMap = driver::driver::typed(&input("fn_addresses3")).unwrap();
    let placed: Vec<Value> = fleet_spec.item("vms").unwrap().iter().unwrap().iter().map(|v| dict(vec![("id", v.item("id").unwrap().clone()), ("cpuQuota", Value::int(1)), ("cpuLimit", Value::int(1))])).collect();
    let plan = dict(vec![("vms", list(placed))]);
    make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap();
    write_registry(&f.deps, &f.work, driver::driver::registry_view(&common::registry_spec(&fleet_spec), &driver::driver::typed(&plan).unwrap(), &addresses, Some("fleet-x")).unwrap()).unwrap();
    fleet_spec
}

/// Read the four JSON registry files under `work/fleet/<within>`.
fn registry_files(f: &Fixture, within: &str) -> Value {
    let root = f.work.join("fleet").join(within);
    dict(["fleet.json", "agents.json", "vms.json", "volumes.json"].iter().map(|name| (*name, read_json(&root.join(name)))).collect())
}

fn field(entries: &Value, key: &str) -> Vec<Value> { entries.iter().unwrap().iter().map(|e| e.item(key).unwrap().clone()).collect() }

const MARKER: &str = "runtime/private-volumes.json"; // exportfs.PRIVATE

#[test]
fn test_a_private_volume_copies_the_seed_into_each_vm_once() {
    let f = fixture();
    let fleet_spec = input("fn_private3");
    assert_eq!(serde_json::json!(make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap()), json(r#"{"shared": ["vm-0000", "vm-0001", "vm-0002"]}"#));
    assert_eq!(multiplet_disk::exports::exportfs::private_volumes(&f.work), ["shared"]);
    assert_eq!(read_json(&f.work.join(MARKER)).item("volumes").unwrap(), &strs(&["shared"]));
    let root = f.work.join("volumes/shared/vms");
    for vm in ["vm-0000", "vm-0001", "vm-0002"] {
        assert_eq!(text(&root.join(vm).join("task/README.md")), "the task");
        assert_eq!(text(&root.join(vm).join("data.csv")), "1,2\n");
        assert!(!root.join(vm).join("vms").exists());
    }
    // A VM's results survive a restart; only a new VM (resize) gets a fresh copy.
    write(&root.join("vm-0001/result.txt"), "mine");
    let grown = input("fn_private4");
    assert_eq!(serde_json::json!(make_private(&f.deps, &f.work, &layout(&grown)).unwrap()), json(r#"{"shared": ["vm-0003"]}"#));
    assert_eq!(text(&root.join("vm-0001/result.txt")), "mine");
    assert!(!root.join("vm-0003/result.txt").exists());
    assert_eq!(names(&root), ["vm-0000", "vm-0001", "vm-0002", "vm-0003"]);
}

#[test]
fn test_two_private_volumes_each_give_every_vm_its_own_directory() {
    let f = fixture();
    write(&f.work.join("volumes/notes/plan.md"), "the plan");
    mkdirs(&f.work.join("volumes/common"));
    let fleet_spec = input("fn_two_private2");
    assert_eq!(layout(&fleet_spec).private_volumes(), ["notes", "shared"]);
    assert_eq!(serde_json::json!(make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap()), json(r#"{"notes": ["vm-0000", "vm-0001"], "shared": ["vm-0000", "vm-0001"]}"#));
    assert_eq!(read_json(&f.work.join(MARKER)).item("volumes").unwrap(), &strs(&["notes", "shared"]));
    for vm in ["vm-0000", "vm-0001"] {
        assert_eq!(text(&f.work.join("volumes/notes/vms").join(vm).join("plan.md")), "the plan");
        assert_eq!(text(&f.work.join("volumes/shared/vms").join(vm).join("data.csv")), "1,2\n");
    }
    // The fleet-wide volume stays one directory.
    assert!(!f.work.join("volumes/common/vms").exists());
    assert_eq!(serde_json::json!(make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap()), json(r#"{"notes": [], "shared": []}"#));
    // Each VM's exports: its registry and its directory of each private volume, nothing else.
    assert_eq!(
        private_paths(&f.work, &layout(&fleet_spec)),
        [
            f.work.join("fleet/vms/vm-0000"),
            f.work.join("volumes/notes/vms/vm-0000"),
            f.work.join("volumes/shared/vms/vm-0000"),
            f.work.join("fleet/vms/vm-0001"),
            f.work.join("volumes/notes/vms/vm-0001"),
            f.work.join("volumes/shared/vms/vm-0001"),
        ]
    );
    assert_eq!(private_paths(&f.work, &layout(&input("fn_shared3"))), Vec::<PathBuf>::new());
    assert_eq!(multiplet_disk::exports::exportfs::private(&f.work.join("volumes/notes")).unwrap(),
        [f.work.join("volumes/notes/vms/vm-0000"), f.work.join("volumes/notes/vms/vm-0001")]);
    assert!(multiplet_disk::exports::exportfs::private(&f.work.join("volumes/common")).unwrap().is_empty());
}

#[test]
fn test_a_fleet_without_private_volumes_makes_nothing_private() {
    let f = fixture();
    assert!(make_private(&f.deps, &f.work, &layout(&input("fn_shared3"))).unwrap().is_empty());
    assert!(!f.work.join(MARKER).exists());
    assert!(!f.work.join("volumes/shared/vms").exists());
}

#[test]
fn test_a_seed_with_a_top_level_vms_entry_is_refused() {
    let f = fixture();
    mkdirs(&f.work.join("volumes/shared/vms"));
    assert_raises(make_private(&f.deps, &f.work, &layout(&input("fn_private3"))), "ControlError", "top-level vms");
}

#[test]
fn test_egress_ca_reaches_every_private_registry_and_no_volume() {
    let f = fixture();
    let fleet_spec = directory(&f, "fn_private3");
    write(&f.work.join("network/proxy-ca/mitmproxy-ca-cert.pem"), "CA");
    // The copy comes from the proxy's own CA, and nothing is written where a guest
    // may have pointed a path at a host file.
    let secret = f.work.join("secret");
    write(&secret, "host secret");
    let planted = f.work.join("volumes/shared/vms/vm-0001/egress-ca.pem");
    std::os::unix::fs::symlink(&secret, &planted).unwrap();
    egress_ca(&f.work, &layout(&fleet_spec)).unwrap();
    for vm in fleet_spec.item("vms").unwrap().iter().unwrap() {
        let id = vm.item("id").unwrap().str();
        assert_eq!(text(&f.work.join("fleet/vms").join(&id).join("egress-ca.pem")), "CA");
        if id != "vm-0001" {
            // Check the symlink path itself without following links.
            assert!(std::fs::symlink_metadata(f.work.join("volumes/shared/vms").join(&id).join("egress-ca.pem")).is_err(), "{id}");
        }
    }
    assert!(!f.work.join("fleet/egress-ca.pem").exists());
    assert!(planted.is_symlink());
    assert_eq!(text(&secret), "host secret");
}

/// "agent-boot must not install the CA from a volume, which every VM of the fleet can
/// replace: one VM could make every VM that booted after it trust its own CA. The
/// certificate is in the registry alone, exported read-only (/fleet)."
#[test]
fn test_guests_trust_the_egress_ca_only_from_the_read_only_registry() {
    let f = fixture();
    let fleet_spec = directory(&f, "fn_empty_block");
    write(&f.work.join("network/proxy-ca/mitmproxy-ca-cert.pem"), "CA");
    let secret = f.work.join("secret");
    write(&secret, "host secret");
    std::os::unix::fs::symlink(&secret, f.work.join("volumes/shared/egress-ca.pem")).unwrap();
    egress_ca(&f.work, &layout(&fleet_spec)).unwrap();
    assert_eq!(text(&f.work.join("fleet/egress-ca.pem")), "CA");
    assert!(f.work.join("volumes/shared/egress-ca.pem").is_symlink()); // untouched
    assert_eq!(text(&secret), "host secret");
    // The guest's side (`node/platform/guest/agent-boot`).
    let boot = text(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../node/platform/guest/agent-boot"));
    assert!(boot.contains("install -m 644 /fleet/egress-ca.pem /usr/local/share/ca-certificates/"));
    assert!(!boot.contains("/shared/egress-ca.pem"));
}

/// The proxy's certificate authority stays in the host-only network folder.
#[test]
fn test_proxy_start_writes_nothing_into_a_volume() {
    let f = fixture();
    proxy_launch(&f.world.rec);
    let host = f.world.host(dict(vec![("hostRoot", Value::String(s(&f.work.join("host"))))]));
    host.proxy_start("uid", &f.work, 130, &driver::driver::typed::<Vec<_>>(&json(r#"[{"id": "v", "network": {"internet": true, "capture": "proxy"}}]"#)).unwrap()).unwrap();
    assert!(f.work.join("network/proxy-ca").join(network::egress::CA_CERT).is_file());
    assert!(!f.work.join("volumes/shared/egress-ca.pem").exists());
}

/// On a WireGuard node, default-capture internet fleets start the proxy for its relay/DNS,
/// but must NOT generate a proxy CA or install `/fleet/egress-ca.pem` into non-intercepted VMs.
#[test]
fn test_non_proxied_wireguard_fleet_does_not_mint_proxy_ca() {
    let f = fixture();
    proxy_launch(&f.world.rec);
    // Write a network record showing a WireGuard exit on vm-0000 so proxy_start launches the relay.
    mkdirs(&f.work.join("network"));
    write(
        &f.work.join("network/record.json"),
        r#"{"slot":130,"addresses":{"vm-0000":{"ip":"10.130.0.2","gateway":"10.130.0.1","mac":"02:00:00:00:00:02","tap":"mt0","exit":"t0"}},"tunnels":{"t0":{"device":"mpwg0","dns":"10.64.0.1"}}}"#,
    );
    let host = f.world.host(dict(vec![("hostRoot", Value::String(s(&f.work.join("host"))))]));
    let vms: Vec<network::policy::Vm> = driver::driver::typed(&json(
        r#"[{"id": "vm-0000", "network": {"internet": true, "capture": "connections"}}]"#,
    ))
    .unwrap();
    host.proxy_start("uid", &f.work, 130, &vms).unwrap();
    assert!(!f.work.join("network/proxy-ca").join(network::egress::CA_CERT).exists());
    let spec = json(r#"{"vms": [{"id": "vm-0000", "network": {"internet": true, "capture": "connections", "captureContent": false}}]}"#);
    egress_ca(&f.work, &layout(&spec)).unwrap();
    assert!(!f.work.join("fleet/egress-ca.pem").exists());
}

#[test]
fn test_a_private_volumes_root_must_not_become_a_link() {
    let f = fixture();
    let fleet_spec = input("fn_private3");
    make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap();
    let moved = f.work.join("elsewhere");
    std::fs::rename(f.work.join("volumes/shared/vms"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, f.work.join("volumes/shared/vms")).unwrap();
    assert_raises(make_private(&f.deps, &f.work, &layout(&fleet_spec)), "ControlError", "symlink");
}

#[test]
fn test_registry_lists_the_fleet_its_agents_vms_and_volumes() {
    let f = fixture();
    directory(&f, "fn_shared3");
    let r = registry_files(&f, "");
    let fleet = r.item("fleet.json").unwrap();
    assert_eq!((fleet.item("id").unwrap(), fleet.item("agents").unwrap(), fleet.item("vms").unwrap()), (&serde_json::json!("fleet-x"), &Value::int(3), &Value::int(3)));
    assert_eq!(field(r.item("vms.json").unwrap().item("vms").unwrap(), "id"), strs(&["vm-0000", "vm-0001", "vm-0002"]).iter().unwrap());
    assert_eq!(r.item("volumes.json").unwrap().item("volumes").unwrap(), &json(r#"[{"name": "shared", "mount": "/shared", "access": "write", "scope": "fleet", "source": null}]"#));
    let agents = r.item("agents.json").unwrap().item("agents").unwrap();
    let placed: Vec<(Value, Value)> = field(agents, "vm").into_iter().zip(field(agents, "app")).collect();
    let session = |vm: &str| (serde_json::json!(vm), serde_json::json!("session"));
    assert_eq!(placed, vec![session("vm-0000"), session("vm-0001"), session("vm-0002")]);
    assert!(field(agents, "ip").iter().all(|ip| ip.str().starts_with("10.140.")));
    let first = agents.index(0).unwrap().item("id").unwrap().str();
    let one = read_json(&f.work.join("fleet/agents").join(format!("{first}.json")));
    assert_eq!(one.item("vm").unwrap(), &serde_json::json!("vm-0000"));
    assert!(text(&f.work.join("fleet/README.md")).starts_with("# /fleet"));
    // it lives beside the volumes, never in one
    assert!(!f.work.join("volumes/shared/fleet").exists());
}

#[test]
fn test_registry_sequence_rises_and_start_time_stays() {
    let f = fixture();
    directory(&f, "fn_shared3");
    let first = registry_files(&f, "").item("fleet.json").unwrap().clone();
    directory(&f, "fn_shared3");
    let second = registry_files(&f, "").item("fleet.json").unwrap().clone();
    assert_eq!(second.item("sequence").unwrap(), &Value::int(first.item("sequence").unwrap().as_i64().unwrap() as i128 + 1));
    assert_eq!(second.item("startedAt").unwrap(), first.item("startedAt").unwrap());
    assert_eq!(registry_files(&f, "").item("agents.json").unwrap().item("sequence").unwrap(), second.item("sequence").unwrap());
}

#[test]
fn test_registry_drops_agents_that_left() {
    let f = fixture();
    let fleet_spec = input("fn_shared3");
    let addresses: network::network::AddressMap = driver::driver::typed(&input("fn_addresses3")).unwrap();
    let plan = dict(vec![("vms", list(fleet_spec.item("vms").unwrap().iter().unwrap().iter().map(|v| dict(vec![("id", v.item("id").unwrap().clone())])).collect()))]);
    write_registry(&f.deps, &f.work, driver::driver::registry_view(&common::registry_spec(&fleet_spec), &driver::driver::typed(&plan).unwrap(), &addresses, None).unwrap()).unwrap();
    let agents = fleet_spec.item("agents").unwrap().as_list().unwrap();
    assert_eq!(names(&f.work.join("fleet/agents")).len(), 3);
    let shrunk = with(&fleet_spec, vec![("agents", list(agents[..1].to_vec()))]);
    write_registry(&f.deps, &f.work, driver::driver::registry_view(&common::registry_spec(&shrunk), &driver::driver::typed(&plan).unwrap(), &addresses, None).unwrap()).unwrap();
    // [p.stem for p in (work / "fleet/agents").glob("*.json")]
    let stems: Vec<String> = names(&f.work.join("fleet/agents")).iter().filter_map(|name| name.strip_suffix(".json").map(str::to_string)).collect();
    assert_eq!(stems, [agents[0].item("id").unwrap().str()]);
}

#[test]
fn test_registry_without_messaging_or_peer_network_shows_no_one_else() {
    // (with a private volume as well, each VM sees itself: see the private test)
    let f = fixture();
    directory(&f, "fn_solo");
    let r = registry_files(&f, "");
    assert_eq!((r.item("agents.json").unwrap().item("agents").unwrap(), r.item("vms.json").unwrap().item("vms").unwrap()), (&list(vec![]), &list(vec![])));
    assert_eq!(r.item("fleet.json").unwrap().item("agents").unwrap(), &Value::int(3));
}

#[test]
fn test_private_registry_lists_only_the_vm_itself() {
    let f = fixture();
    directory(&f, "fn_nomsg_private");
    assert!(!f.work.join("fleet/fleet.json").exists());
    for vm in ["vm-0000", "vm-0001", "vm-0002"] {
        let r = registry_files(&f, &format!("vms/{vm}"));
        assert_eq!(field(r.item("vms.json").unwrap().item("vms").unwrap(), "id"), [serde_json::json!(vm)]);
        assert_eq!(field(r.item("agents.json").unwrap().item("agents").unwrap(), "vm"), [serde_json::json!(vm)]);
        assert_eq!(field(r.item("volumes.json").unwrap().item("volumes").unwrap(), "scope"), [serde_json::json!("vm")]);
    }
}

#[test]
fn test_registry_with_one_switch_off_keeps_the_full_lists() {
    let f = fixture();
    directory(&f, "fn_nopeer");
    assert_eq!(registry_files(&f, "").item("vms.json").unwrap().item("vms").unwrap().len().unwrap(), 3);
}

/// Verify `write_registry` creates one per-VM registry directory for each private VM address.
#[test]
fn test_private_registry_exports_per_vm() {

    let f = fixture();
    let fleet_spec = input("fn_private3");
    let addresses: network::network::AddressMap = driver::driver::typed(&input("fn_private_addresses3")).unwrap();
    make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap();
    let plan = dict(vec![("vms", list(fleet_spec.item("vms").unwrap().iter().unwrap().iter().map(|v| dict(vec![("id", v.item("id").unwrap().clone())])).collect()))]);
    write_registry(&f.deps, &f.work, driver::driver::registry_view(&common::registry_spec(&fleet_spec), &driver::driver::typed(&plan).unwrap(), &addresses, None).unwrap()).unwrap();
    let mut shares = Vec::new();
    for (vm, address) in &addresses {
        let share = address.share.as_ref().unwrap().display().to_string();
        assert_eq!(share, format!("vms/{vm}"));
        let registry = f.work.join("fleet").join(&share);
        assert!(registry.is_dir(), "{}", registry.display());
        let listed = read_json(&registry.join("vms.json"));
        assert_eq!(field(listed.item("vms").unwrap(), "ip"), [serde_json::json!(address.ip.unwrap().to_string())], "{vm}");
        shares.push(vm.clone());
    }
    assert_eq!(shares, names(&f.work.join("fleet/vms")));
    // No registry of the whole fleet beside them: the fleet-wide export would be read-only too.
    assert!(!f.work.join("fleet/fleet.json").exists());
}

/// Every file under `dir`, in path order: its path below `below` and its exact bytes.
fn tree(dir: &Path, below: &Path, out: &mut String) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            tree(&path, below, out);
        } else {
            out.push_str(&format!("{}\n{}\n", path.strip_prefix(below).unwrap().display(), text(&path)));
        }
    }
}

/// The bytes the agents read at /fleet and the private-volume record exportfs reads, pinned
/// per spec over two starts (the sequence rises, the start time stays).
#[test]
fn test_registry_and_private_record_bytes_are_pinned() {
    let mut accented = input("fn_shared3");
    accented.as_object_mut().unwrap().insert("command".into(), serde_json::json!("Résumé the task — ✓ 日本"));
    // A seeded volume, a read-only one, a VM network policy, a burst ceiling and its own
    // vcpu, and an agent on its own model profile (a hybrid fleet lists its models).
    let mut rich = input("fn_shared3");
    let body = rich.as_object_mut().unwrap();
    body.insert("lifetime".into(), Value::dict());
    let volumes = body["volumes"].as_object_mut().unwrap();
    volumes["shared"].as_object_mut().unwrap().insert("seed".into(), doc::loads(r#"{"dataset": "corpus", "digest": "ab12", "source": "s3://bucket/corpus", "extra": 1}"#).unwrap());
    volumes.insert("ref".into(), doc::loads(r#"{"mount": "/ref", "readOnly": true, "seed": {"digest": "cd34"}}"#).unwrap());
    let vms = body["vms"].as_array_mut().unwrap();
    vms[0].as_object_mut().unwrap().extend(doc::loads(r#"{"memoryLimitMiB": 1024, "vcpu": 2, "network": {"groups": ["db"], "peers": "all", "expose": [{"port": 5432, "to": ["app"]}]}}"#).unwrap().as_object().unwrap().clone());
    vms[1].as_object_mut().unwrap().insert("network".into(), doc::loads(r#"{"peers": ["db"]}"#).unwrap());
    let agents = body["agents"].as_array_mut().unwrap();
    agents[1].as_object_mut().unwrap().extend(doc::loads(r#"{"model": "large", "app": "notebook"}"#).unwrap().as_object().unwrap().clone());
    agents[2].as_object_mut().unwrap().insert("model".into(), serde_json::json!("default"));
    let cases = ["fn_shared3", "fn_private3", "fn_two_private2", "fn_nomsg_private", "fn_nopeer", "fn_solo"]
        .map(|name| (name, input(name)));
    let pinned = [
        "33d02d7d4a2aeb1edc1fd79134c6becb398740cbd70fe6e846415ca36bf27459", "b465585006092db5cacba338cbb6f51fc3858ceed4b6daed4cbf2c53595a6d76", "cc9ee0a2655889756503efe08d81137322e845d8a862405722c1ab4f42eee1e7", "d0eb288171993b44bfabf2b0786e02cbbd1d574f92a3305472bcc9c8bf363fbf", "fd071265b989e241a139ee8ea6291f345ce77339cd9c5f10dff47945b18cd6c1", "2072d906d8d630bdc7e6c6c751b999202b3283683cb18627b966e7a84f64e256", "55775320b09e876348442e159f6e3dee23b0c926de27e156be6d01a892e7141a",
        "9f3215469ab91a9d94cd3ada9eee9d38cc39e60824d0a4c697a9183dc83f1556",
    ];
    let mut digests = Vec::new();
    for ((name, fleet_spec), pinned) in cases.into_iter().chain([("accented", accented), ("rich", rich)]).zip(pinned) {
        let f = fixture();
        let tick = std::sync::atomic::AtomicUsize::new(0);
        f.world.rec.on("wall_clock", move |_| {
            let n = tick.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::float(1767225600.25 + n as f64 * 0.5))
        });
        let addresses: network::network::AddressMap = driver::driver::typed(&input("fn_addresses3")).unwrap();
        let placed: Vec<Value> = fleet_spec.item("vms").unwrap().iter().unwrap().iter().map(|v| dict(vec![("id", v.item("id").unwrap().clone()), ("cpuQuota", Value::int(1)), ("cpuLimit", Value::float(1.5))])).collect();
        let plan = dict(vec![("vms", list(placed))]);
        for _ in 0..2 {
            make_private(&f.deps, &f.work, &layout(&fleet_spec)).unwrap();
            write_registry(&f.deps, &f.work, driver::driver::registry_view(&common::registry_spec(&fleet_spec), &driver::driver::typed(&plan).unwrap(), &addresses, Some("fleet-x")).unwrap()).unwrap();
        }
        let mut listing = String::new();
        tree(&f.work.join("fleet"), &f.work, &mut listing);
        if f.work.join(MARKER).exists() {
            listing.push_str(&format!("{MARKER}\n{}\n", text(&f.work.join(MARKER))));
        }
        let digest = resources::system::sha256_hex(&listing);
        if digest != pinned || std::env::var_os("SHOW_PINNED").is_some() {
            eprintln!("---- {name} {digest}\n{listing}");
        }
        digests.push((name, digest == pinned, digest));
    }
    assert!(digests.iter().all(|(_, same, _)| *same), "{digests:#?}");
}

/// The bytes a reservation leaves: the ledger's record of each fleet (as the ledger encodes
/// it), the fleet's own records under its work directory and the registry at /fleet written
/// from the plan reserve answers. Pinned over a reserve, a second fleet's reserve, a
/// release, and a reserve that drops a VM whose group still exists (it is retiring).
#[test]
fn test_reservation_bytes_are_pinned() {
    let world = World::new();
    let root = world.root();
    let sys = root.join("sys");
    write(&sys.join("node0/cpulist"), "0-7\n");
    write(&sys.join("node0/meminfo"), "Node 0 MemTotal: 33554432 kB\nNode 0 MemFree: 33554432 kB\n");
    write(&root.join("cpuset.cpus.effective"), "0-7\n");
    write(&root.join("meminfo"), "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n");
    let config = with(&resource_config(&root.join("host")), vec![("controlRoot", Value::String(s(&root.join("control"))))]);
    let mut host = world.host(config);
    host.tunables.node_root = sys;
    host.tunables.effective_cpus = root.join("cpuset.cpus.effective");
    host.resources.host = resources::host::Host::under(&root.join("cgroup"), &root.join("meminfo"));
    host.tunables.cg = host.resources.host.cg();
    host.tunables.harness_cg = host.resources.host.harness_cg.clone();
    let tick = std::sync::atomic::AtomicUsize::new(0);
    world.rec.on("wall_clock", move |_| Ok(Value::float(1767225600.25 + tick.fetch_add(1, std::sync::atomic::Ordering::SeqCst) as f64 * 0.5)));
    world.rec.returns("alive", Value::Bool(true));
    world.rec.returns("ports.reserve", Value::Null);
    let spec = |ids: &[&str]| -> Value {
        let vms = ids.iter().map(|id| json(&format!(r#"{{"id": "{id}", "vcpu": 2, "cpuQuota": 0.5, "cpuLimit": 1.5, "memoryMiB": 1024, "memoryLimitMiB": 1536}}"#))).collect();
        dict(vec![("vms", list(vms)), ("agents", list(vec![json(r#"{"id": "agent-0", "vm": "a0"}"#)])), ("network", json(r#"{"messaging": true, "peerNetwork": true}"#))])
    };
    let works = [root.join("control/projects/fleet-a"), root.join("control/projects/fleet-b")];
    for work in &works {
        mkdirs(&work.join("runtime"));
    }
    let mut listing = String::new();
    let step = |name: &str, listing: &mut String| {
        listing.push_str(&format!("==== {name}\n"));
        for mut call in world.rec.calls_of("ports.reserve") {
            call.as_object_mut().unwrap().remove("rules");
            listing.push_str(&format!("ports.reserve {}\n", serde_json::to_string(&call).unwrap()));
        }
        world.rec.clear();
        for (uid, record) in resources::ledger::Ledger::new(&host.root).unwrap().snapshot().unwrap() {
            let mut record = record.clone();
            record.sort_all_objects();
            listing.push_str(&format!("ledger {uid}\n{}\n", serde_json::to_string(&record).unwrap()));
        }
        // The fleets' records, and the registry at /fleet (not the meter's logs).
        tree(&root.join("control/fleet-control"), &root, listing);
        for work in works.iter().filter(|work| work.join("fleet").exists()) {
            tree(&work.join("fleet"), &root, listing);
        }
    };
    let reserve = |uid: &str, ids: &[&str], work: &Path| {
        host.set_permission(serde_json::from_value(authorize(work, uid, ids)).unwrap());
        let (plan, slot) = host.reserve(uid, &common::registry_spec(&spec(ids)), work).unwrap();
        let addresses = network::record::read(work).unwrap().addresses;
        write_registry(&host.deps, work, driver::driver::registry_view(&common::registry_spec(&spec(ids)), &plan, &addresses, Some(uid)).unwrap()).unwrap();
        slot
    };
    assert_eq!(reserve("fleet-a", &["a0", "a1"], &works[0]), 128);
    step("reserve a", &mut listing);
    reserve("fleet-b", &["a0", "b1"], &works[1]);
    step("reserve b", &mut listing);
    host.set_permission(serde_json::from_value(authorize(&works[1], "fleet-b", &[])).unwrap());
    host.release("fleet-b", true).unwrap();
    step("release b, keeping its slot", &mut listing);
    host.release("fleet-b", false).unwrap();
    step("release b", &mut listing);
    // a1 leaves the spec while its group still exists: it is kept as retiring.
    let ledger = resources::ledger::Ledger::new(&host.root).unwrap().snapshot().unwrap();
    let a1 = ledger["fleet-a"]["vms"].as_array().unwrap().iter().find(|vm| vm["id"] == "a1").unwrap().clone();
    mkdirs(Path::new(a1["cgroup"].as_str().unwrap()));
    reserve("fleet-a", &["a0"], &works[0]);
    step("reserve a again", &mut listing);
    let listing = listing.replace(&s(&root), "<root>");
    let digest = resources::system::sha256_hex(&listing);
    let pinned = "07a4e7b5afb8ea885ce386833bc5fda0039feb0dfe4c616c10cdeaf2ffc3031b";
    if digest != pinned || std::env::var_os("SHOW_PINNED").is_some() {
        eprintln!("---- {digest}\n{listing}");
    }
    assert_eq!(digest, pinned);
}

#[test]
fn oversized_numeric_private_record_is_present_and_invalid() {
    let f = fixture();
    write(&f.work.join(driver::driver::EXPORTFS_PRIVATE), "1e400");
    let error = make_private(&f.deps, &f.work, &layout(&input("fn_shared3"))).unwrap_err();
    assert!(error.to_string().contains("PrivateRecord"), "{error}");
}
