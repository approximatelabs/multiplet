//! Each fleet's own NFS server (nfs): its config, supervision, bounded stop and cgroup,
//! and that nothing calls the kernel NFS server any more.
//!
//! The lifecycle tests run a stand-in for the sealed entry (a shell script named as the
//! server) in a real cgroup, only where MULTIPLET_TEST_CGROUP names a delegated cgroup of
//! the tests' own, with the server's two
//! tmpfs as plain directories; the real sealed server is attacked in
//! test_export_isolation.rs (root, opt-in).

mod exports_common;

use exports_common::*;
use multiplet_disk::exports::errors::Error;
use multiplet_disk::exports::nfs::{self, Entry, Nfs};
use multiplet_disk::exports::sealed::{self, Sealed};
use multiplet_disk::exports::system;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const UID: &str = "abcdef0123456789abcdef0123456789";

fn entry(id: i64, path: &str, clients: &str, read_only: bool, pseudo: &str) -> Entry {
    Entry { id, path: path.into(), clients: clients.into(), read_only, pseudo: pseudo.into() }
}

fn control(result: multiplet_disk::exports::Result<impl std::fmt::Debug>, part: &str) {
    let error = result.unwrap_err();
    assert!(error.is_control(), "{error:?}");
    assert!(error.to_string().contains(part), "{part}: {error}");
}

mod render_tests {
    use super::*;

    #[test]
    fn mixed_exports_mount_table_and_plan_golden() {
        let entries = export_entries(
            "10.140.0.0/16", None, &[json!({"id": "b"}), json!({"id": "a"})],
            &json!({
                "a": {"index": 0, "ip": "10.140.1.2", "share": "vms/a"},
                "b": {"index": 3, "ip": "10.140.1.5", "share": "vms/b"}
            }),
            &[
                json!({"name": "seed", "path": "/data/seed", "readOnly": true}),
                json!({"name": "copy", "path": "/data/seed", "readOnly": true}),
                json!({"name": "out", "path": "/work/out", "readOnly": false, "scope": "vm"}),
            ],
        ).unwrap();
        assert_eq!(entries, [
            entry(65519, "/data/seed", "10.140.0.0/16", true, "/volumes/seed"),
            entry(65520, "/data/seed", "10.140.0.0/16", true, "/volumes/copy"),
            entry(1, "/work/out/vms/a", "10.140.1.2", false, "/volumes/out/a"),
            entry(4, "/work/out/vms/b", "10.140.1.5", false, "/volumes/out/b"),
        ]);
        let plan = nfs::mounts(&entries);
        assert_eq!(serde_json::from_str::<Value>(&nfs::plan_json(&plan)).unwrap(), json!([
            ["/data/seed", "/conf/x/volumes/seed", true],
            ["/work/out/vms/a", "/conf/x/volumes/out/a", false],
            ["/work/out/vms/b", "/conf/x/volumes/out/b", false]
        ]));
        assert_eq!(nfs::mtab(&plan), concat!(
            "export0 /conf/x/volumes/seed xfs ro 0 0\n",
            "export1 /conf/x/volumes/out/a xfs rw 0 0\n",
            "export2 /conf/x/volumes/out/b xfs rw 0 0\n"
        ));
    }

    #[test]
    fn whole_float_indexes_and_null_mount_fields_still_export() {
        let entries = export_entries(
            "10.140.0.0/16", None, &[json!({"id": "a"})],
            &json!({"a": {"index": 0.0, "ip": "10.140.1.2", "share": "vms/a"}}),
            &[
                json!({"name": "shared", "path": "/data/shared", "readOnly": true, "mount": null, "scope": null}),
                json!({"name": "out", "path": "/work/out", "readOnly": false, "scope": "vm"}),
            ],
        ).unwrap();
        assert_eq!(entries, [
            entry(nfs::VOLUME_EXPORT, "/data/shared", "10.140.0.0/16", true, "/volumes/shared"),
            entry(1, "/work/out/vms/a", "10.140.1.2", false, "/volumes/out/a"),
        ]);
        let refused = export_entries(
            "10.140.0.0/16", None, &[json!({"id": "a"})],
            &json!({"a": {"index": 1.5, "ip": "10.140.1.2", "share": "vms/a"}}),
            &[json!({"name": "out", "path": "/work/out", "readOnly": false, "scope": "vm"})],
        );
        assert!(refused.is_err(), "a fractional VM index is not an index");
    }

    #[test]
    fn test_required_settings() {
        let text = nfs::render(
            UID,
            "10.140.0.1",
            "/w/network/nfs/recovery",
            &[entry(65519, "/w/volumes/shared", "10.140.0.0/16", false, "/volumes/shared"), entry(1, "/w/fleet", "10.140.0.0/16", true, "/fleet")],
            false,
        );
        for setting in [
            "Protocols = 4;",
            "Bind_addr = 10.140.0.1;",
            "NFS_Port = 2049;",
            "RPC_Max_Connections = 10000;",
            "Enable_NLM = false; Enable_RQUOTA = false; Enable_UDP = false;",
            "Delegations = false; Minor_Versions = 1, 2;",
            "RecoveryRoot = \"/w/network/nfs/recovery\";",
            "Grace_Period = 90;",
            "Graceless = false;",
            "Dbus_Name_Prefix = mpabcdef0123;",
        ] {
            assert!(text.contains(setting), "{setting}");
        }
        assert_eq!(text.matches("FSAL { Name = VFS; }").count(), 2);
        assert_eq!(text.matches("Attr_Expiration_Time = 0;").count(), 2); // the host writes beside the guests
        assert!(text.contains("Path = \"/w/volumes/shared\"; Pseudo = \"/volumes/shared\";")); // the entries as given
        assert!(text.contains("Squash = No_Root_Squash;"));
        assert!(text.contains("CLIENT { Clients = 10.140.0.0/16; Access_Type = RW; }"));
        assert!(text.contains("Squash = Root_Squash;"));
        assert!(text.contains("CLIENT { Clients = 10.140.0.0/16; Access_Type = RO; }"));
        assert!(nfs::render(UID, "10.140.0.1", "/r", &[], true).contains("Graceless = true;"));
    }

    #[test]
    fn test_each_export_is_one_mount_and_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        let dataset = format!("/c/datasets/{}", "ab".repeat(32));
        let volumes = vec![
            json!({"name": "corpus", "mount": "/data", "path": dataset, "readOnly": true}),
            json!({"name": "out", "mount": "/out", "path": p(&work.join("volumes/out")), "readOnly": false}),
            json!({"name": "shared", "mount": "/shared", "path": p(&work.join("volumes/shared")), "readOnly": false}),
        ];
        let fleet = |vms: &[Value], addresses: &Value, volumes: &[Value]| {
            nfs::mounts(&export_entries("10.140.0.0/16", Some(&work.join("fleet")), vms, addresses, volumes).unwrap())
        };
        // A build: its seeds alone, read-only, and no registry.
        assert_eq!(
            nfs::mounts(&export_entries("c", None, &[], &json!({}), &volumes[..1]).unwrap()),
            vec![(dataset.clone(), "/conf/x/volumes/corpus".to_string(), true)]
        );
        assert_eq!(
            fleet(&[], &json!({}), &volumes), // no registry directory yet: not exported
            vec![
                (dataset.clone(), "/conf/x/volumes/corpus".to_string(), true),
                (p(&work.join("volumes/out")), "/conf/x/volumes/out".to_string(), false),
                (p(&work.join("volumes/shared")), "/conf/x/volumes/shared".to_string(), false),
            ]
        );
        std::fs::create_dir(work.join("fleet")).unwrap();
        assert_eq!(fleet(&[], &json!({}), &volumes)[0], (p(&work.join("fleet")), "/conf/x/fleet".to_string(), true)); // read-only by the kernel
        // A private volume: each VM's own export of it and of the registry, each its
        // own mount; not the volume's or registry's image, which hold every VM's.
        std::fs::create_dir_all(work.join("fleet/vms/a")).unwrap();
        std::fs::create_dir_all(work.join("fleet/vms/b")).unwrap();
        let private = json!({"a": {"index": 0, "ip": "10.140.1.2", "share": "vms/a"}, "b": {"index": 1, "ip": "10.140.1.3", "share": "vms/b"}});
        let mut private_volume = volumes[2].clone();
        private_volume["scope"] = json!("vm");
        let mixed = vec![volumes[0].clone(), volumes[1].clone(), private_volume];
        let plan = fleet(&[json!({"id": "a"}), json!({"id": "b"})], &private, &mixed);
        assert_eq!(
            plan.iter().map(|(_, target, _)| target.as_str()).collect::<Vec<_>>(),
            ["/conf/x/volumes/corpus", "/conf/x/volumes/out", "/conf/x/volumes/shared/a", "/conf/x/fleet/a", "/conf/x/volumes/shared/b", "/conf/x/fleet/b"]
        );
        assert!(!plan.iter().any(|(source, _, _)| *source == p(&work.join("volumes/shared"))));
        assert_eq!(plan.iter().map(|(_, _, ro)| *ro).collect::<Vec<_>>(), [true, false, false, true, false, true]);
    }

    #[test]
    fn test_export_ids_are_stable_per_vm_and_volume() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        std::fs::create_dir_all(work.join("fleet/vms/a")).unwrap();
        let volumes: Vec<Value> = [("a", "vm"), ("b", "fleet"), ("c", "vm")]
            .iter()
            .map(|(n, scope)| json!({"name": n, "mount": format!("/{n}"), "path": p(&work.join("volumes").join(n)), "readOnly": false, "scope": scope}))
            .collect();
        let entries = export_entries(
            "c",
            Some(&work.join("fleet")),
            &[json!({"id": "a"}), json!({"id": "z"})],
            &json!({"a": {"index": 0, "ip": "i0", "share": "vms/a"}, "z": {"index": 3, "ip": "i3", "share": "vms/z"}}),
            &volumes,
        )
        .unwrap();
        assert_eq!(
            entries.iter().map(|e| (e.id, e.pseudo.as_str())).collect::<Vec<_>>(),
            [
                (nfs::VOLUME_EXPORT + 1, "/volumes/b"),
                (1, "/volumes/a/a"),
                (2, "/volumes/c/a"),
                (nfs::PRIVATE_REGISTRY, "/fleet/a"),
                (7, "/volumes/a/z"),
                (8, "/volumes/c/z"), // VM z has no registry directory yet
            ]
        );
        assert_eq!(nfs::VOLUME_EXPORT + 16, 65535); // 17 volumes fit the 16-bit id space
    }

    /// Path is the export's place in the server's namespace; Pseudo, what a guest
    /// mounts, names no host path.
    #[test]
    fn test_sealed_config_names_paths_inside_and_keeps_what_guests_mount() {
        let fleet = [
            entry(1, "/w/fleet", "10.140.0.0/16", true, "/fleet"),
            entry(65519, "/c/datasets/d1", "10.140.0.0/16", true, "/volumes/corpus"),
            entry(65520, "/w/volumes/shared", "10.140.0.0/16", false, "/volumes/shared"),
        ];
        let plan = nfs::mounts(&fleet);
        let text = nfs::render(UID, "10.140.0.1", sealed::RECOVERY, &nfs::sealed_entries(&fleet, &plan).unwrap(), false);
        assert!(text.contains("Path = \"/conf/x/volumes/shared\"; Pseudo = \"/volumes/shared\";"));
        assert!(text.contains("Path = \"/conf/x/fleet\"; Pseudo = \"/fleet\";"));
        assert!(text.contains("Path = \"/conf/x/volumes/corpus\"; Pseudo = \"/volumes/corpus\";"));
        assert!(text.contains("RecoveryRoot = \"/var/recovery\";"));
        assert!(!text.contains("/w/")); // no host path at all
        let private = [entry(1, "/w/volumes/shared/vms/a", "10.140.1.2", false, "/volumes/shared/a"), entry(32768, "/w/fleet/vms/a", "10.140.1.2", true, "/fleet/a")];
        let plan = nfs::mounts(&private);
        assert_eq!(
            nfs::sealed_entries(&private, &plan).unwrap().iter().map(|e| (e.path.as_str(), e.pseudo.as_str())).collect::<Vec<_>>(),
            [("/conf/x/volumes/shared/a", "/volumes/shared/a"), ("/conf/x/fleet/a", "/fleet/a")]
        );
        // Nothing is rendered that is not a mount of its own: not the workspace, not a
        // directory inside a mounted image (it would share that image's filesystem).
        for outside in ["/w", "/w/volumes/shared", "/w/network", "/", "/w/volumes/shared/vms/a/sub", "/w/fleet/vms"] {
            control(nfs::sealed_entries(&[entry(1, outside, "c", false, "/x")], &plan), "not one of the server's mounts");
        }
    }

    /// The server follows a lookup into any filesystem of its table: the table is
    /// the boundary, so its root, /conf and /var are not in it.
    #[test]
    fn test_mount_table_lists_the_exports_and_nothing_else() {
        let plan = vec![
            ("/w/volumes/shared/vms/a".to_string(), "/conf/x/volumes/shared/a".to_string(), false),
            ("/w/fleet/vms/a".to_string(), "/conf/x/fleet/a".to_string(), true),
        ];
        assert_eq!(nfs::mtab(&plan), "export0 /conf/x/volumes/shared/a xfs rw 0 0\nexport1 /conf/x/fleet/a xfs ro 0 0\n");
        assert!(!nfs::mtab(&plan).contains("/w/")); // no host path
        assert_eq!(nfs::mtab(&[]), "");
    }

    /// The entry is the program `multiplet-nfs-sealed` and the state.
    #[test]
    fn test_entry_is_the_sealed_start_and_the_server_is_told_only_inside_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let n = nfs_with(FakeHost::new(scratch.path()), scratch.path());
        let argv = n.entry(Path::new("/w/network/nfs"));
        assert_eq!(argv, vec![nfs::sealed_program(), "/w/network/nfs".to_string()]);
        assert!(argv[0].ends_with("multiplet-nfs-sealed"));
        assert_eq!(
            sealed::arguments("fresh.conf"),
            ["ganesha.nfsd", "-F", "-f", "/conf/fresh.conf", "-p", "/var/ganesha.pid", "-L", "STDERR", "-N", "NIV_EVENT"]
        );
        // The supervisor passes the first run's config, then the restart's, to the entry.
        assert!(nfs::SUPERVISE.contains("\"$@\" \"$conf\""));
        assert!(!nfs::SUPERVISE.contains("/var")); // it takes nothing from the server's state
    }

    /// The last check before anything is bound: a plain directory would put its
    /// whole filesystem within a forged handle's reach.
    #[test]
    fn test_sealed_entry_refuses_a_directory_that_is_not_a_filesystem_of_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path();
        std::fs::create_dir(state.join("plain")).unwrap();
        let entry = Sealed::new(Arc::new(multiplet_disk::exports::unmounts::Unmounts::new()));
        for (plan, message) in [
            (json!([[p(&state.join("plain")), "/conf/x/shared", false]]), "not a filesystem of its own"),
            (json!([["/proc", "/conf/../etc", false]]), "not below /conf/x"),
            (json!([["/proc", "/var/x", false]]), "not below /conf/x"),
        ] {
            std::fs::write(state.join(sealed::PLAN), plan.to_string()).unwrap();
            match entry.enter(state, "fresh.conf") {
                Err(Error::Exit(text)) => assert!(text.contains(message), "{message}: {text}"), // ProcessExit
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn test_program_root_holds_the_server_and_no_host_state() {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::fs::metadata(sealed::GANESHA).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false);
        if !executable {
            eprintln!("skipped: needs the Ganesha package");
            return;
        }
        let mut s = Sealed::default();
        let files = s.program_files().unwrap();
        assert!(files.contains(&sealed::GANESHA.to_string()));
        assert!(files.contains(&format!("{}/libfsalvfs.so", sealed::plugins_dir())));
        assert!(files.iter().all(|path| path.starts_with("/usr/") || path.starts_with("/lib") || path.starts_with("/lib64/")), "{files:?}");
        let key = s.root_key(&files).unwrap();
        assert_eq!(key, s.root_key(&files.clone()).unwrap());
        assert_ne!(s.root_key(&files[..files.len() - 1]).unwrap(), key); // a change of the files is a new root
        s.etc[0].1 = "other\n".into();
        assert_ne!(s.root_key(&files).unwrap(), key); // and so is a change of the layout
        let links: std::collections::BTreeSet<&str> = sealed::LINKS.iter().map(|(_, to)| *to).collect();
        assert_eq!(links, ["/conf/mtab", "/var/tmp"].into_iter().collect());
        let others: String = sealed::ETC.iter().filter(|(k, _)| *k != "passwd").map(|(_, v)| *v).collect();
        assert!(!others.contains("root:x:0:0"));
    }

    #[test]
    fn test_address_is_never_a_group_gateway() {
        let gateways = ["10.140.1.1", "10.140.2.1", "10.140.3.1"];
        assert!(!gateways.contains(&system::nfs_address(140).as_str()));
        assert_eq!(system::nfs_address(140), "10.140.0.1");
    }

    #[test]
    fn test_private_ids_are_bounded() {
        let private = vec![json!({"name": "p", "mount": "/p", "path": "/w/volumes/p", "readOnly": false, "scope": "vm"})];
        control(
            export_entries("c", None, &[json!({"id": "v"})], &json!({"v": {"index": 40000, "ip": "10.1.2.3", "share": "vms/v"}}), &private),
            "supports 32751 VMs",
        );
        let mut second = private[0].clone();
        second["name"] = json!("q");
        control(
            export_entries("c", None, &[json!({"id": "v"})], &json!({"v": {"index": 20000, "ip": "10.1.2.3", "share": "vms/v"}}), &[private[0].clone(), second]),
            "with 2 private volumes supports 16383 VMs",
        );
    }
}

/// stop and serve without real cgroups: what they refuse, and that a record never
/// chooses what is signalled.
mod stop_safety_tests {
    use super::*;

    struct Fixture {
        directory: tempfile::TempDir,
        cg: PathBuf,
        work: PathBuf,
        state: PathBuf,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let cg = directory.path().join("cg");
        std::fs::create_dir_all(cg.join("nfs")).unwrap();
        let work = directory.path().join("work");
        let state = nfs::state_dir(&work);
        std::fs::create_dir_all(&state).unwrap();
        Fixture { directory, cg, work, state }
    }

    impl Fixture {
        /// The cgroup tree in a directory (the shim forbids every signal).
        fn host(&self) -> FakeHost {
            FakeHost::new(&self.cg)
        }
        fn nfs(&self, host: FakeHost) -> Nfs {
            let mut n = nfs_with(host, &self.directory.path().join("locks"));
            n.stop_timeout_s = 0.3;
            n.kill_timeout_s = 0.3;
            n
        }
    }

    #[test]
    fn test_serve_refuses_without_the_delegated_tree() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        let mut host = t.host();
        host.root = PathBuf::from("/nonexistent");
        // spawn is not replaced: FakeHost panics "started" if a process is launched.
        control(t.nfs(host).serve(UID, &t.work, 140, &exports_common::request(&[], &json!({}), &[]).unwrap(), &json!({}), None), "delegated cgroup tree");
    }

    #[test]
    fn test_stop_without_the_tree_signals_nothing() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        system::atomic_json(&t.state.join(nfs::SUPERVISOR), &json!({"pid": 1, "start_ticks": "1", "group": "/sys/fs/cgroup"})).unwrap();
        let mut host = t.host();
        host.root = PathBuf::from("/nonexistent");
        t.nfs(host).stop(UID, &t.work, false).unwrap();
        assert!(t.state.join("stop").exists());
    }

    /// A supervisor record containing `{"pid": 1}` and a foreign group: `stop` reads only
    /// NFS_CG/<uid>, which does not exist here, so nothing is signalled or killed.
    #[test]
    fn test_a_record_never_chooses_the_group_or_the_process() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        let foreign = t.directory.path().join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("cgroup.procs"), "1\n").unwrap();
        system::atomic_json(&t.state.join(nfs::SUPERVISOR), &json!({"pid": 1, "group": p(&foreign)})).unwrap();
        std::fs::create_dir(t.state.join("var")).unwrap();
        std::fs::write(t.state.join("var/ganesha.pid"), "1\n").unwrap();
        let n = t.nfs(t.host());
        n.stop(UID, &t.work, false).unwrap();
        assert!(!foreign.join("cgroup.kill").exists());
        assert!(!t.state.join(nfs::SUPERVISOR).exists());
    }

    #[test]
    fn test_stop_refuses_a_group_holding_this_process() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        let group = t.cg.join("nfs").join(UID);
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("cgroup.procs"), format!("{}\n", std::process::id())).unwrap();
        control(t.nfs(t.host()).stop(UID, &t.work, false), "contains this process");
        assert!(!group.join("cgroup.kill").exists());
    }

    #[test]
    fn test_members_named_init_or_not_in_the_group_are_never_signalled() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        let group = t.cg.join("nfs").join(UID);
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("cgroup.procs"), "1\n").unwrap();
        let host = Arc::new(t.host());
        let mut n = t.nfs(t.host());
        n.host = host.clone();
        control(n.stop(UID, &t.work, false), "refusing to signal pid 1");
        // A listed PID that is not (or no longer) in the group: cgroup.kill, then the
        // group's own survivors are reported; the process itself is never signalled.
        let mut outsider = std::process::Command::new("cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        std::fs::write(group.join("cgroup.procs"), format!("{}\n", outsider.id())).unwrap();
        control(n.stop(UID, &t.work, false), "survived SIGKILL");
        assert_eq!(std::fs::read_to_string(group.join("cgroup.kill")).unwrap(), "1");
        assert!(outsider.try_wait().unwrap().is_none());
        drop(outsider.stdin.take());
        let _ = outsider.wait();
    }

    /// vms.nfs_group_path, which stop and serve take the group from.
    #[test]
    fn test_group_path_is_strictly_under_the_nfs_tree() {
        if under_shim(Some("EXPORTS_FORBID_SIGNALS")) { return; }
        let t = fixture();
        let n = t.nfs(t.host());
        assert_eq!(n.group_path(UID).unwrap(), t.cg.join("nfs").join(UID).canonicalize().unwrap_or(multiplet_disk::exports::paths::realpath(&t.cg.join("nfs").join(UID))));
        for uid in [Value::Null, json!(1)] { control(n.stop(uid, &t.work, false), "invalid fleet uid"); }
        for uid in ["", "..", "../x", "a/b", "/abs", &format!("{UID}/..")] {
            let error = n.group_path(uid).unwrap_err();
            assert!(error.is_control(), "{uid:?}");
        }
        std::os::unix::fs::symlink(t.directory.path(), t.cg.join("nfs").join(UID)).unwrap(); // a link out of the tree
        control(n.group_path(UID), "not directly under");
        let mut host = t.host();
        host.nfs_cg = t.cg.clone();
        control(t.nfs(host).group_path(UID), "not directly under"); // NFS_CG may not be ROOT itself
    }
}

mod kernel_nfs_removed_tests {
    use super::*;

    /// Over the node's sources: nothing names
    /// the kernel NFS server's tools or files.
    #[test]
    fn test_no_code_calls_the_kernel_nfs_server() {
        let files = production_sources();
        assert!(files.len() >= 8);
        for path in files {
            let text = std::fs::read_to_string(&path).unwrap();
            // (exportfs.rs is the node's own export images, not the kernel server's tool.)
            for word in ["\"exportfs\"", "exportfs -", "sbin/exportfs", "rpc.nfsd", "/proc/fs/nfsd", "exports.d"] {
                assert!(!text.contains(word), "{}: {word}", path.display());
            }
        }
    }
}

