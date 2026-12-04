//! Heterogeneous fleets with multiple `vmGroups` of different sizes and images:
//! launch (each VM boots its own image), `/fleet` registry, and per-tag build reuse.
//!
//! Normalized spec and placement plan inputs come from `common::group_c::INPUTS` ("het").

mod common;

use common::group_c::*;
use driver::doc::{DocMapExt as _, DocExt as _};
use common::*;
use driver::doc::{self, JsonMap, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A start of the "het" fleet, its spec with `extra` fields added; answers the world, the
/// workspace and the VMs booted with their images.
fn start_het(extra: Vec<(&str, Value)>, before: impl FnOnce(&World, &Path)) -> (World, std::path::PathBuf, Arc<Mutex<Vec<(String, String)>>>, driver::Result<Value>) {
    let het = input("het");
    let (fleet_spec, plan) = (with(het.item("spec").unwrap(), extra), het.item("plan").unwrap().clone());
    let placed = common::group_b::placed(plan.item("vms").unwrap());
    let plan = with(&plan, vec![("resourceContract", Value::int(1)), ("vms", placed.item("vms").unwrap().clone())]);
    let world = World::new();
    let rec = &world.rec;
    let work = world.root().join("projects/f");
    mkdirs(&work);
    before(&world, &work);
    let config = dict(vec![("hostRoot", Value::String(s(&work.join("host"))))]);
    let host = world.host(config.clone());
    host.set_permission(serde_json::from_value(authorize(&work, "uid", &[])).unwrap());
    let mut addresses = JsonMap::new();
    for (i, v) in fleet_spec.item("vms").unwrap().iter().unwrap().iter().enumerate() {
        addresses.set(&v.item("id").unwrap().str(), dict(vec![("ip", Value::String(format!("10.9.0.{}", i + 2)))]));
    }
    let addresses = Value::Object(addresses);
    let booted: Arc<Mutex<Vec<(String, String)>>> = Default::default();
    let request = dict(vec![
        ("operation_id", serde_json::json!("start")),
        ("workspace", Value::String(s(&work))),
        ("fleet_uid", serde_json::json!("uid")),
        ("spec", dict(vec![("spec", fleet_spec.clone())])),
    ]);
    // Default module-wide stub.
    rec.returns("vms.settle_cpu", Value::Null);
    // The test's own patches.
    group_b::reserved(rec, &host.root, list(vec![plan, Value::int(128), addresses]));
    for name in [
        "Host.logger",
        "network.setup",
        "nfs.serve",
        "network.taps",
        "vms.start",
        "vms.ready",
        "harness.start",
    ] {
        rec.returns(name, Value::Null);
    }
    let seen = booted.clone();
    rec.on("vms.prepare_disk", move |call| {
        seen.lock().unwrap().push((call.get("vm").item("id")?.str(), call.str("image")));
        Ok(Value::Null)
    });
    // Default stand-ins for a workspace that never ran, a config of `hostRoot` alone,
    // and VMs without startup scripts or published ports: nothing is released to cold storage or being packed,
    // no model cache is reserved, no run folder or disk needs renewing, readiness is
    // "auto", nothing is published.
    rec.returns("run_storage.before_start", Value::Null);
    rec.returns("harness.cache_admit", list(vec![]));
    rec.returns("vms.renew_guest_boot", list(vec![]));
    rec.returns("vms.startup", Value::Null);
    let answer = host.start(&operation_as("start", &request), None).map(|answer| serde_json::to_value(answer).unwrap());
    (world, work, booted, answer)
}

#[test]
fn test_start_boots_each_vm_from_its_own_image_and_lists_it() {
    let (_world, work, booted, answer) = start_het(vec![], |_, _| {});
    assert_eq!(answer.unwrap(), json(r#"{"status": "running"}"#));
    let mut images: Vec<(String, String)> =
        booted.lock().unwrap().iter().map(|(vm, image)| (vm.clone(), s(Path::new(image).strip_prefix(&work).expect("an image of this workspace")))).collect();
    images.sort();
    let expected: Vec<(String, String)> = [
        ("builder-0000", "images/big/prepared.ext4"),
        ("worker-0000", "images/small/prepared.ext4"),
        ("worker-0001", "images/small/prepared.ext4"),
        ("worker-0002", "images/small/prepared.ext4"),
    ]
    .iter()
    .map(|(vm, image)| (vm.to_string(), image.to_string()))
    .collect();
    assert_eq!(images, expected);
    let book = read_json(&work.join("fleet/vms.json")).item("vms").unwrap().clone();
    let listed: Vec<Value> = book
        .iter()
        .unwrap()
        .iter()
        .map(|e| {
            list(vec![
                e.item("id").unwrap().clone(),
                e.item("image").unwrap().clone(),
                e.item("vcpus").unwrap().clone(),
                e.item("cpuQuota").unwrap().clone(),
                e.item("memoryMiB").unwrap().clone(),
                Value::int(e.item("agents").unwrap().len().unwrap() as i128),
            ])
        })
        .collect();
    assert_eq!(
        list(listed),
        json(
            r#"[["builder-0000", "big", 4, 4, 8192, 1],
                ["worker-0000", "small", 1, 0.5, 1024, 2],
                ["worker-0001", "small", 1, 0.5, 1024, 2],
                ["worker-0002", "small", 1, 0.5, 1024, 2]]"#
        )
    );
}

#[test]
fn test_build_reflinks_every_image_from_its_own_tag() {
    let world = World::new();
    let rec = &world.rec;
    let directory = world.root();
    let host = world.host(dict(vec![("hostRoot", Value::String(s(&directory.join("host")))), ("controlRoot", Value::String(s(&directory)))]));
    let tags = [("big", format!("img-sha256-{}", "a".repeat(64))), ("small", format!("img-sha256-{}", "b".repeat(64)))];
    let request = dict(vec![
        ("operation", serde_json::json!("build")),
        ("fleet_uid", serde_json::json!("u")),
        ("workspace", Value::String(s(&directory))),
        ("payload", dict(vec![("tags", dict(tags.iter().map(|(name, tag)| (*name, Value::String(tag.clone()))).collect())), ("build", list(vec![]))])),
    ]);
    // Each stored tag is a real image naming its tag; the fleet's key is its own.
    for (_, tag) in &tags {
        ext4(&directory.join("image-store").join(tag).join("root.ext4"), &[("etc/tag", tag)]);
    }
    write(&directory.join("keys/id_ed25519.pub"), "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKeyOfTheFleet\n");
    rec.returns("Host.prepare", json(r#"{"status": "stopped"}"#));
    host.build(&operation(&request)).unwrap();
    for (name, tag) in &tags {
        let copy = directory.join("images").join(name).join("prepared.ext4");
        assert_eq!(ext4_file(&copy, "/etc/tag").as_deref(), Some(tag.as_str()), "{name}");
    }
}

/// The applied spec is written as the request carried it, byte for byte: a fleet that
/// keeps running across a release reads it back. A number as wide as a u64,
/// fields no release knows and text outside ASCII all survive.
#[test]
fn test_the_applied_spec_keeps_the_request_bytes() {
    let extra = vec![
        ("wide", json("18446744073709551615")),
        ("x-unknown", json(r#"{"name": "café ☕", "ratio": 0.10000000000000001, "list": [1, 2.50]}"#)),
    ];
    let (_world, work, _, answer) = start_het(extra, |_, _| {});
    assert_eq!(answer.unwrap(), json(r#"{"status": "running"}"#));
    let written = std::fs::read_to_string(work.join("runtime/applied-spec.json")).unwrap();
    let expected = concat!(
        r#"{"agents":[{"id":"builder-0000","prompt":"You own the build VM: run full builds when workers ask.","vm":"builder-0000"},"#,
        r#"{"id":"worker-0000","vm":"worker-0000"},{"id":"worker-0001","vm":"worker-0000"},{"id":"worker-0002","vm":"worker-0001"},"#,
        r#"{"id":"worker-0003","vm":"worker-0001"},{"id":"worker-0004","vm":"worker-0002"},{"id":"worker-0005","vm":"worker-0002"}],"#,
        r#""command":"Port the build to clang and keep the tests green.","#,
        r#""images":{"big":{"base":"golden","setup":{"asset":"45dd7125558b97d52766481714f741d51d47c373ca8a2de1750a134665a09bc3"}},"#,
        r#""small":{"base":"golden","setup":{"asset":"2f7d46be76a6bb727a8c0d82cc0194a736a41357f03aaf6487c0a23b802dd228"}}},"#,
        r#""lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"priority":0,"state":"running","#,
        r#""vms":[{"id":"builder-0000","image":"big","memoryMiB":8192,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":4},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0000","image":"small","memoryMiB":1024,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0001","image":"small","memoryMiB":1024,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0002","image":"small","memoryMiB":1024,"network":{"capture":"connections","captureContent":false,"internet":false},"vcpu":1}],"#,
        r#""wide":18446744073709551615,"x-unknown":{"list":[1,2.5],"name":"CAFE","ratio":0.1}}"#,
        "\n",
    );
    assert_eq!(written, expected.replace("CAFE", &format!("caf{0}u00e9 {0}u2615", char::from(92))));
}

/// A number wider than a u64 cannot be read as a fleet (the harness's record keeps unknown
/// fields through a flattened map): the start is refused before any model cache, VM or
/// file of the fleet is touched, as the harness refused it at its cache admission.
#[test]
fn test_a_start_of_a_number_past_u64_is_refused_before_anything_is_held() {
    let (world, work, booted, answer) = start_het(vec![("wide", json("123456789012345678901234567890"))], |_, _| {});
    assert_raises(answer, "InvalidValue", "u128");
    assert_eq!(world.rec.count("harness.cache_admit"), 0);
    assert!(booted.lock().unwrap().is_empty());
    assert!(!work.join("runtime/applied-spec.json").exists());
}

/// A start over an applied spec tells each agent whose VM changed where it now lives, once
/// its VMs are up: one message per moved agent, by an id of the operation and the agent.
/// An agent new to the fleet, or on the VM it had, is told nothing.
#[test]
fn test_a_start_tells_each_moved_agent_its_new_vm() {
    let (world, _work, _, answer) = start_het(vec![], |world, work| {
        let applied = r#"{"agents": [{"id": "worker-0000", "vm": "worker-0002"}, {"id": "worker-0001", "vm": "worker-0000"},
            {"id": "worker-0002", "vm": null}, {"id": "gone", "vm": "worker-0001"}], "vms": []}"#;
        mkdirs(&work.join("runtime"));
        write(&work.join("runtime/applied-spec.json"), applied);
        world.rec.returns("harness.message", Value::Null);
    });
    assert_eq!(answer.unwrap(), json(r#"{"status": "running"}"#));
    let sent: Vec<Value> = world.rec.calls_of("harness.message").into_iter().map(|call| common::group_d::without(&call, "work")).collect();
    let expected = json(&format!(
        r#"[{{"operation": "{}", "targets": ["worker-0000"], "payload": {{"assigned_vm": "worker-0000", "text": "Your home VM is now 'worker-0000'. Files were not moved. Check your workspace."}}}},
            {{"operation": "{}", "targets": ["worker-0002"], "payload": {{"assigned_vm": "worker-0001", "text": "Your home VM is now 'worker-0001'. Files were not moved. Check your workspace."}}}}]"#,
        resources::system::sha256_hex("startworker-0000"), resources::system::sha256_hex("startworker-0002"),
    ));
    assert_eq!(Value::Array(sent), expected);
}

/// A start of a fleet with volumes (shared and private), egress settings and keys no
/// release names: the applied spec keeps the request's bytes, and what the start makes
/// of the spec (the file server's exports, the registry, the egress CA in each VM's own
/// registry) is pinned with it.
#[test]
fn test_the_applied_spec_of_a_fleet_with_volumes_and_egress_keeps_the_request_bytes() {
    let mut vms = input("het").item("spec").unwrap().item("vms").unwrap().clone();
    for vm in vms.as_array_mut().unwrap() {
        let network = vm.as_object_mut().unwrap().get_mut("network").unwrap().as_object_mut().unwrap();
        network.insert("allow".into(), json(r#"["pypi.org", "*.github.com"]"#));
        network.insert("bandwidthMbps".into(), json("50"));
        network.insert("x-vm-unknown".into(), json(r#"{"kept": [1, 2.50]}"#));
    }
    let extra = vec![
        ("vms", vms),
        ("volumes", json(r#"{"results": {"mount": "/results", "readOnly": false, "archive": true, "scope": "fleet", "x-vol": 1},
                             "scratch": {"mount": "/scratch", "readOnly": false, "archive": false, "scope": "vm"}}"#)),
        ("network", json(r#"{"egress": {"allow": ["example.org"]}, "x-net": "kept"}"#)),
        ("x-unknown", json(r#"{"name": "café ☕", "ratio": 0.10000000000000001}"#)),
    ];
    let (world, work, _, answer) = start_het(extra, |_, work| {
        for name in ["results", "scratch"] {
            mkdirs(&work.join("volumes").join(name));
        }
        mkdirs(&work.join("network/proxy-ca"));
        write(&work.join("network/proxy-ca").join(driver::driver::CA_CERT), "-----BEGIN CERTIFICATE-----\nfleet\n");
    });
    assert_eq!(answer.unwrap(), json(r#"{"status": "running"}"#));
    let at_work = |text: String| text.replace(&s(&work), "WORK");
    let written = std::fs::read_to_string(work.join("runtime/applied-spec.json")).unwrap();
    let network = r#""network":{"allow":["pypi.org","*.github.com"],"bandwidthMbps":50,"capture":"connections","captureContent":false,"internet":false,"x-vm-unknown":{"kept":[1,2.5]}}"#;
    let expected = concat!(
        r#"{"agents":[{"id":"builder-0000","prompt":"You own the build VM: run full builds when workers ask.","vm":"builder-0000"},"#,
        r#"{"id":"worker-0000","vm":"worker-0000"},{"id":"worker-0001","vm":"worker-0000"},{"id":"worker-0002","vm":"worker-0001"},"#,
        r#"{"id":"worker-0003","vm":"worker-0001"},{"id":"worker-0004","vm":"worker-0002"},{"id":"worker-0005","vm":"worker-0002"}],"#,
        r#""command":"Port the build to clang and keep the tests green.","#,
        r#""images":{"big":{"base":"golden","setup":{"asset":"45dd7125558b97d52766481714f741d51d47c373ca8a2de1750a134665a09bc3"}},"#,
        r#""small":{"base":"golden","setup":{"asset":"2f7d46be76a6bb727a8c0d82cc0194a736a41357f03aaf6487c0a23b802dd228"}}},"#,
        r#""lifetime":{"finish":"cold","seconds":3600,"warnings":[]},"model":{"profile":"default"},"#,
        r#""network":{"egress":{"allow":["example.org"]},"x-net":"kept"},"priority":0,"state":"running","#,
        r#""vms":[{"id":"builder-0000","image":"big","memoryMiB":8192,NETWORK,"vcpu":4},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0000","image":"small","memoryMiB":1024,NETWORK,"vcpu":1},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0001","image":"small","memoryMiB":1024,NETWORK,"vcpu":1},"#,
        r#"{"cpuQuota":0.5,"id":"worker-0002","image":"small","memoryMiB":1024,NETWORK,"vcpu":1}],"#,
        r#""volumes":{"results":{"archive":true,"mount":"/results","readOnly":false,"scope":"fleet","x-vol":1},"#,
        r#""scratch":{"archive":false,"mount":"/scratch","readOnly":false,"scope":"vm"}},"#,
        r#""x-unknown":{"name":"CAFE","ratio":0.1}}"#,
        "\n",
    );
    assert_eq!(written, expected.replace("NETWORK", network).replace("CAFE", &format!("caf{0}u00e9 {0}u2615", char::from(92))));
    let ids = json(r#"["builder-0000", "worker-0000", "worker-0001", "worker-0002"]"#);
    let rec = &world.rec;
    // The reservation is asked for the spec as the request carried it.
    assert_eq!(doc::encode(rec.calls_of("Host.reserve")[0].item("spec").unwrap()).unwrap(), written.trim_end());
    assert_eq!(rec.calls_of("vms.renew_guest_boot")[0].item("vms").unwrap(), &ids);
    let policy = rec.calls_of("network.setup")[0].item("vms").unwrap().clone();
    assert_eq!(Value::Array(policy.as_array().unwrap().iter().map(|vm| vm.item("id").unwrap().clone()).collect()), ids);
    assert_eq!(
        doc::dumps(policy.index(1).unwrap()),
        r#"{"id": "worker-0000", "network": {"internet": false, "capture": "connections", "captureContent": false, "allow": ["pypi.org", "*.github.com"], "bandwidthMbps": 50.0, "uploadMbps": null, "ports": [], "groups": [], "peers": null, "expose": null}}"#
    );
    let served = rec.calls_of("nfs.serve");
    assert_eq!(served.len(), 1);
    let request = served[0].item("request").unwrap();
    assert_eq!(request.item("vms").unwrap(), &ids);
    assert_eq!(
        at_work(doc::dumps(request.item("volumes").unwrap())),
        r#"[{"path": "WORK/volumes/results", "name": "results", "mount": "/results", "readOnly": false, "scope": "fleet"}, {"path": "WORK/volumes/scratch", "name": "scratch", "mount": "/scratch", "readOnly": false, "scope": "vm"}]"#
    );
    assert_eq!(at_work(doc::dumps(served[0].item("registry").unwrap())), r#""WORK/fleet""#);
    assert_eq!(read_json(&work.join(driver::driver::EXPORTFS_PRIVATE)).item("volumes").unwrap(), &json(r#"["scratch"]"#));
    let mut files: Vec<String> = walk(&work.join("fleet")).into_iter().map(|p| s(p.strip_prefix(&work).unwrap())).collect();
    files.sort();
    let mut expected_files = Vec::new();
    for (vm, agents) in [("builder-0000", &["builder-0000"][..]), ("worker-0000", &["worker-0000", "worker-0001"]), ("worker-0001", &["worker-0002", "worker-0003"]), ("worker-0002", &["worker-0004", "worker-0005"])] {
        expected_files.push(format!("fleet/vms/{vm}/README.md"));
        expected_files.push(format!("fleet/vms/{vm}/agents.json"));
        expected_files.extend(agents.iter().map(|agent| format!("fleet/vms/{vm}/agents/{agent}.json")));
        expected_files.extend(["egress-ca.pem", "fleet.json", "vms.json", "volumes.json"].map(|file| format!("fleet/vms/{vm}/{file}")));
        assert_eq!(std::fs::read_to_string(work.join(format!("fleet/vms/{vm}/egress-ca.pem"))).unwrap(), "-----BEGIN CERTIFICATE-----\nfleet\n");
        assert_eq!(
            read_json(&work.join(format!("fleet/vms/{vm}/volumes.json"))).item("volumes").unwrap(),
            &json(r#"[{"access": "write", "mount": "/results", "name": "results", "scope": "fleet", "source": null}, {"access": "write", "mount": "/scratch", "name": "scratch", "scope": "vm", "source": null}]"#)
        );
    }
    assert_eq!(files, expected_files);
}

/// Every file and link beneath `root`.
fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
