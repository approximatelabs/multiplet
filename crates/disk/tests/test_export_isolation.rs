//! NFS client allowlists and host-side filesystem isolation.
//!
//! Live namespace checks require root, Ganesha, loop mounts, `MULTIPLET_EXPORT_TESTS=1`,
//! and `MULTIPLET_EXPORT_SCRATCH` on the data filesystem.

mod exports_common;

use exports_common::*;
use multiplet_disk::exports::exportfs::{self, Exportfs};
use multiplet_disk::exports::nfs::{self, Entry, Mount, Nfs};
use multiplet_disk::exports::sealed::{self, Sealed};
use serde_json::{json, Value};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const UID: &str = "5ea1ed00000000000000000000000001";

fn scratch() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let scratch = std::env::var("MULTIPLET_EXPORT_SCRATCH").ok().filter(|s| !s.is_empty())?;
    let ganesha = std::fs::metadata(sealed::GANESHA).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false);
    let on = std::env::var("MULTIPLET_EXPORT_TESTS").as_deref() == Ok("1") && euid() == 0 && ganesha;
    if !on {
        eprintln!("skipped: root with Ganesha and xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<a directory on the data filesystem>");
    }
    on.then(|| PathBuf::from(scratch))
}



/// The writable volume `shared` of the fleet in `work`, as driver.volume_exports lists it.
fn volume(work: &Path, scope: &str) -> Value {
    json!({"name": "shared", "mount": "/shared", "path": p(&work.join("volumes/shared")), "readOnly": false, "scope": scope})
}

struct Server {
    base: PathBuf,
    work: PathBuf,
    shared: PathBuf,
    registry: PathBuf,
    state: PathBuf,
    entries: Vec<Entry>,
    plan: Vec<Mount>,
    process: std::process::Child,
    x: Arc<Exportfs>,
    n: Nfs,
    roots_before: Vec<PathBuf>,
}

fn roots() -> Vec<PathBuf> {
    std::fs::read_dir(sealed::ROOTS).map(|d| d.map(|e| e.unwrap().path()).collect()).unwrap_or_default()
}

/// The production path: the fleet's export images, exports, mounts, staged state and
/// entry (`private`: the VMs and their addresses).
fn server(prefix: &str, private: &[(&str, &str)]) -> Option<Server> {
    let scratch = scratch()?;
    let roots_before = roots();
    let base = tempfile::Builder::new().prefix(prefix).tempdir_in(scratch).unwrap().keep().canonicalize().unwrap();
    let work = base.join("work");
    let (shared, registry) = (work.join("volumes/shared"), work.join("fleet"));
    std::fs::create_dir(base.join("outside")).unwrap(); // a directory of the data filesystem no export holds
    let x = Arc::new(real_exportfs(&base.join("locks")));
    for path in [&shared, &registry] {
        std::fs::create_dir_all(path).unwrap();
        x.ensure(path, false, true).unwrap();
    }
    if private.is_empty() {
        std::fs::write(shared.join("hello.txt"), "hello\n").unwrap();
        tree::chmod(&shared.join("hello.txt"), 0o666);
        std::fs::write(registry.join("fleet.json"), "{}\n").unwrap();
    } else {
        std::fs::create_dir_all(work.join(exportfs::PRIVATE).parent().unwrap()).unwrap();
        std::fs::write(work.join(exportfs::PRIVATE), r#"{"volumes": ["shared"]}"#).unwrap();
        std::fs::write(shared.join("seed.txt"), "the seed every VM's directory started from\n").unwrap();
        for (vm, _) in private {
            for top in [&shared, &registry] {
                let own = top.join("vms").join(vm);
                std::fs::create_dir_all(&own).unwrap();
                let name = format!("{}-of-{vm}.txt", top.file_name().unwrap().to_string_lossy());
                std::fs::write(own.join(name), format!("{vm}'s own\n")).unwrap();
                x.ensure(&own, false, true).unwrap(); // adopted, as Host.provision does
            }
            tree::chmod(&shared.join("vms").join(vm).join(format!("shared-of-{vm}.txt")), 0o666);
        }
    }
    let state = nfs::state_dir(&work);
    std::fs::create_dir_all(&state).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let guard = x.unmounts.clone();
    let mut n = Nfs::new(Arc::new(FakeHost::new(Path::new("/nonexistent"))), Arc::new(Sealed::new(guard.clone())), x.clone(), guard);
    n.port = port;
    n.sealed_entry = vec![env!("CARGO_BIN_EXE_multiplet-nfs-sealed").to_string()];
    let vms: Vec<Value> = private.iter().map(|(vm, _)| json!({"id": vm})).collect();
    let addresses = Value::Object(private.iter().enumerate().map(|(index, (vm, ip))| (vm.to_string(), json!({"index": index, "ip": ip, "share": format!("vms/{vm}")}))).collect());
    let volumes = [volume(&work, if private.is_empty() { "fleet" } else { "vm" })];
    let entries = export_entries("127.0.0.0/8", Some(&registry), &vms, &addresses, &volumes).unwrap();
    let plan = nfs::mounts(&entries);
    for (source, _, _) in &plan {
        assert!(x.mounted(Path::new(source)).unwrap(), "{source}"); // what nfs.serve requires
    }
    n.stage(UID, &state, "127.0.0.1", &entries, &plan).unwrap();
    let log = std::fs::File::create(base.join("server.log")).unwrap();
    let mut argv = n.entry(&state);
    argv.push("fresh.conf".into());
    let mut process = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !accepts("127.0.0.1", port, 0.5) {
        let ended = process.try_wait().unwrap().is_some();
        if ended || std::time::Instant::now() > deadline {
            let log = std::fs::read_to_string(base.join("server.log")).unwrap_or_default();
            let fixture = Server { base, work, shared, registry, state, entries, plan, process, x, n, roots_before };
            drop(fixture);
            panic!("the server did not start:\n{}", multiplet_disk::exports::paths::tail(&log, 3000));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Some(Server { base, work, shared, registry, state, entries, plan, process, x, n, roots_before })
}

/// What a root test leaves in
/// /run (the program root it caused to be built) is removed again, nothing that was there
/// before.
impl Drop for Server {
    fn drop(&mut self) {
        if self.process.try_wait().ok().flatten().is_none() {
            unsafe { libc::kill(self.process.id() as i32, libc::SIGTERM) }; // only the process this test started
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while self.process.try_wait().ok().flatten().is_none() {
                if std::time::Instant::now() > deadline {
                    let _ = self.process.kill();
                    let _ = self.process.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        for path in [self.state.join("var"), self.state.join("conf")] {
            if sealed::is_mount(&path).unwrap() {
                let _ = self.n.drop_state(&path);
            }
        }
        let _ = self.x.release(&self.work); // every image below it, the deepest first
        for path in roots() {
            if !self.roots_before.contains(&path) {
                if sealed::is_mount(&path).unwrap() {
                    let _ = self.x.unmounts.unmount(&path, &multiplet_disk::exports::unmounts::Options::lazy());
                }
                let _ = std::fs::remove_dir(&path);
            }
        }
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn mounts_of(pid: u32) -> std::collections::BTreeMap<String, (Vec<String>, String)> {
    let table = std::fs::read_to_string(format!("/proc/{pid}/mountinfo")).unwrap();
    table
        .lines()
        .map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let dash = fields.iter().position(|f| *f == "-").unwrap();
            (fields[4].to_string(), (fields[5].split(',').map(str::to_string).collect(), fields[dash + 1].to_string()))
        })
        .collect()
}

mod sealed_exports {
    use super::*;

    fn fixture() -> Option<Server> {
        server("mp-export-test-", &[])
    }





    /// Pseudo paths contain only guest-visible directory names.
    #[test]
    #[ignore = "requires a live sealed Ganesha namespace"]
    fn test_pseudo_paths_hide_host_directories() {
        let Some(t) = fixture() else { return };
        // The host's part: no component of a pseudo path names where the fleet is on the node.
        let names: Vec<&str> = t.entries.iter().flat_map(|e| e.pseudo.split('/')).filter(|part| !part.is_empty()).collect();
        let work = p(&t.work);
        let host: Vec<&str> = work.split('/').filter(|part| !part.is_empty()).collect();
        assert!(!names.iter().any(|name| host.contains(name)));

    }

    /// The server runs with the minimal password database and staged config.
    #[test]
    #[ignore = "requires a live sealed Ganesha namespace"]
    fn test_program_root_has_minimal_password_database() {
        let Some(t) = fixture() else { return };
        let root = roots().into_iter().find(|path| sealed::is_mount(path).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("etc/passwd")).unwrap(), sealed::PASSWD);
        assert!(t.state.join("conf/ganesha.conf").is_file());

    }

    /// The server's mount table is the whole rule: the program root, /conf and the
    /// registry read-only, /var, and the two export images; and its hostname is not
    /// the node's.
    #[test]
    #[ignore = "root with Ganesha and xfsprogs: MULTIPLET_EXPORT_TESTS=1 MULTIPLET_EXPORT_SCRATCH=<a directory on the data filesystem>"]
    fn test_namespace_holds_only_the_exports() {
        let Some(t) = fixture() else { return };
        let pid = t.process.id();
        let mounts = mounts_of(pid);
        let kinds: Vec<(&str, &str)> = mounts.iter().map(|(point, (_, kind))| (point.as_str(), kind.as_str())).collect();
        assert_eq!(kinds, [("/", "tmpfs"), ("/conf", "tmpfs"), ("/conf/x/fleet", "xfs"), ("/conf/x/volumes/shared", "xfs"), ("/var", "tmpfs")]);
        for point in ["/", "/conf", "/conf/x/fleet"] {
            assert!(mounts[point].0.iter().any(|o| o == "ro"), "{point}");
        }
        for point in ["/var", "/conf/x/volumes/shared"] {
            assert!(mounts[point].0.iter().any(|o| o == "rw"), "{point}");
        }
        for (point, (options, _)) in &mounts {
            assert!(options.iter().any(|o| o == "nosuid") && options.iter().any(|o| o == "nodev"), "{point}");
        }
        assert_eq!(std::fs::read_link(format!("/proc/{pid}/root")).unwrap(), PathBuf::from("/"));
        assert!(!Path::new(&format!("/proc/{pid}/root/proc")).exists());
        assert!(!Path::new(&format!("/proc/{pid}/root/dev")).exists());
        assert_ne!(std::fs::read_link(format!("/proc/{pid}/ns/uts")).unwrap(), std::fs::read_link("/proc/self/ns/uts").unwrap());
        let name = sh(&["nsenter", "-t", &pid.to_string(), "-u", "hostname"]);
        assert_eq!(name.trim().as_bytes(), sealed::HOSTNAME);
    }
}

mod private_volume {
    use super::*;

    const VMS: [(&str, &str); 2] = [("a", "127.0.0.2"), ("b", "127.0.0.3")];

    #[test]
    fn private_exports_deny_other_clients_and_keep_registries_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("fleet");
        let vms = [json!({"id": "a"}), json!({"id": "b"})];
        let addresses = json!({
            "a": {"index": 0, "ip": "127.0.0.2", "share": "vms/a"},
            "b": {"index": 1, "ip": "127.0.0.3", "share": "vms/b"},
        });
        std::fs::create_dir_all(registry.join("vms/a")).unwrap();
        std::fs::create_dir_all(registry.join("vms/b")).unwrap();
        let entries = export_entries(
            "127.0.0.0/8",
            Some(&registry),
            &vms,
            &addresses,
            &[volume(dir.path(), "vm")],
        ).unwrap();
        let expected = [
            (1, "/volumes/shared/a", "127.0.0.2", "RW", "volumes/shared/vms/a"),
            (32768, "/fleet/a", "127.0.0.2", "RO", "fleet/vms/a"),
            (2, "/volumes/shared/b", "127.0.0.3", "RW", "volumes/shared/vms/b"),
            (32769, "/fleet/b", "127.0.0.3", "RO", "fleet/vms/b"),
        ];
        let rendered = nfs::render(UID, "127.0.0.1", "/recovery", &entries, false);
        let blocks: Vec<_> = rendered.split("EXPORT {").skip(1).collect();
        assert_eq!(entries.len(), expected.len());
        assert_eq!(blocks.len(), expected.len());
        for ((entry, block), (id, pseudo, client, access, source)) in entries.iter().zip(blocks).zip(expected) {
            assert_eq!(entry.id, id);
            assert_eq!(entry.pseudo, pseudo);
            assert_eq!(entry.path, p(&dir.path().join(source)));
            assert_eq!(entry.read_only, access == "RO");
            assert!(block.contains("Access_Type = None;"));
            assert!(block.contains(&format!("CLIENT {{ Clients = {client}; Access_Type = {access}; }}")));
        }
    }

    #[test]
    fn fleet_exports_enforce_cidr_allowlist_ro_squashing_and_mount_confinement() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("fleet");
        std::fs::create_dir_all(&registry).unwrap();
        let volumes = [
            json!({"name": "shared", "mount": "/shared", "path": p(&dir.path().join("volumes/shared")), "readOnly": false, "scope": "fleet"}),
            json!({"name": "corpus", "mount": "/corpus", "path": p(&dir.path().join("volumes/corpus")), "readOnly": true, "scope": "fleet"}),
        ];
        let entries = export_entries("10.140.0.0/16", Some(&registry), &[], &json!({}), &volumes).unwrap();
        let plan = nfs::mounts(&entries);
        let sealed_entries = nfs::sealed_entries(&entries, &plan).unwrap();
        let rendered = nfs::render(UID, "10.140.0.1", sealed::RECOVERY, &sealed_entries, false);

        // No host paths leak into the sealed server config, and another fleet's CIDR is absent.
        assert!(!rendered.contains(&p(dir.path())));
        assert!(!rendered.contains("10.141.0.0/16"));

        let blocks: Vec<_> = rendered.split("EXPORT {").skip(1).collect();
        assert_eq!(blocks.len(), 3);
        for block in &blocks {
            assert!(block.contains("Access_Type = None;"), "default deny missing:\n{block}");
        }
        let by_pseudo = |pseudo: &str| {
            blocks
                .iter()
                .find(|b| b.contains(&format!("Pseudo = \"{pseudo}\";")))
                .unwrap_or_else(|| panic!("missing export {pseudo}"))
        };
        // Registry and read-only volumes force RO + Root_Squash.
        for ro_pseudo in ["/fleet", "/volumes/corpus"] {
            let block = by_pseudo(ro_pseudo);
            assert!(block.contains("Squash = Root_Squash;"), "{ro_pseudo}:\n{block}");
            assert!(block.contains("CLIENT { Clients = 10.140.0.0/16; Access_Type = RO; }"), "{ro_pseudo}:\n{block}");
        }
        // Writable volume allows only the fleet's own CIDR.
        let rw = by_pseudo("/volumes/shared");
        assert!(rw.contains("CLIENT { Clients = 10.140.0.0/16; Access_Type = RW; }"), "{rw}");

        // Any path outside the server's mount plan is rejected.
        for outside in [p(dir.path()), p(&dir.path().join("volumes")), "/etc".into()] {
            let err = nfs::sealed_entries(
                &[Entry { id: 9.into(), path: outside, clients: "10.140.0.0/16".into(), read_only: true, pseudo: "/escape".into() }],
                &plan,
            )
            .unwrap_err();
            assert!(err.is_control(), "{err:?}");
        }
    }

    /// Each guest's volume and registry occupy separate filesystems.
    #[test]
    #[ignore = "requires a live sealed Ganesha namespace"]
    fn test_each_vm_has_separate_export_filesystems() {
        let Some(t) = server("mp-private-test-", &VMS) else { return };
        // The host's part: each export is its own filesystem; the fleet-wide images are
        // not in the server's namespace.
        let mut devices: Vec<u64> = t.plan.iter().map(|(source, _, _)| std::fs::metadata(source).unwrap().dev()).collect();
        devices.sort();
        devices.dedup();
        assert_eq!(devices.len(), 4);
        assert!(!t.plan.iter().any(|(source, _, _)| *source == p(&t.shared)));
        assert!(t.registry.join("vms/a").is_dir());
    }

}
