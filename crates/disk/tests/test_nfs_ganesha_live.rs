//! The per-fleet NFS-Ganesha for
//! real: `serve` in a real cgroup, guests in network namespaces mounting with agent-boot's
//! options, a crash and restart, an export reload, and a bounded stop that touches nothing
//! outside the fleet's group.
//!
//! Root only, and only in a disposable VM: it creates network devices, namespaces, a loop
//! XFS, cgroups and mounts. Every test is `#[ignore]` and returns at once unless
//! MULTIPLET_LIVE_GANESHA=1 and running as root. The tests share one server and run in
//! their order:
//!
//!     sudo MULTIPLET_LIVE_GANESHA=1 cargo test --test test_nfs_ganesha_live -- --ignored --test-threads=1
//!
//! `exports_common::live_host` supplies the cgroup, launcher and probe for the live suite.

mod exports_common;

use exports_common::*;
use multiplet_disk::exports::nfs::{self, Nfs};
use multiplet_disk::exports::system;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const UID: &str = "feedface0123456789abcdef01234567";
const SLOT: u32 = 140;
/// node/platform/guest/agent-boot's mount options.
const OPTIONS: &str = "vers=4.2,hard,timeo=600,retrans=2,lookupcache=pos,actimeo=1";
const CGROOT: &str = "/sys/fs/cgroup/multiplet-live-test";

fn guests() -> usize {
    std::env::var("MULTIPLET_LIVE_GUESTS").ok().and_then(|n| n.parse().ok()).unwrap_or(4)
}

struct Live {
    tmp: PathBuf,
    mount: PathBuf,
    work: PathBuf,
    shared: PathBuf,
    n: Nfs,
    vms: Vec<Value>,
    addresses: Value,
    volumes: Vec<Value>,
}

static LIVE: OnceLock<Option<Mutex<Live>>> = OnceLock::new();

/// Initialize the shared live Ganesha test fixture once per test binary.
fn live() -> Option<std::sync::MutexGuard<'static, Live>> {
    LIVE.get_or_init(|| {
        if std::env::var("MULTIPLET_LIVE_GANESHA").as_deref() != Ok("1") || euid() != 0 {
            eprintln!("skipped: root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1)");
            return None;
        }
        sh(&["modprobe", "nfsv4"]); // /sys/fs/nfs, for the per-namespace client identities
        let tmp = tempfile::Builder::new().prefix("mp-live-").tempdir().unwrap().keep();
        let image = tmp.join("xfs.img");
        sh(&["truncate", "-s", "2G", &p(&image)]);
        sh(&["mkfs.xfs", "-q", &p(&image)]);
        let mount = tmp.join("data");
        std::fs::create_dir(&mount).unwrap();
        sh(&["mount", "-o", "loop,prjquota", &p(&image), &p(&mount)]);
        let work = mount.join("fleet");
        let shared = work.join("volumes/shared");
        std::fs::create_dir_all(&shared).unwrap();
        let x = Arc::new(real_exportfs(&tmp.join("locks")));
        x.ensure(&shared, false, true).unwrap(); // what a server exports is an image of its own
        // The node's routed layout, reduced: the fleet's NFS address on its gateway
        // dummy device, one veth per guest with the group gateway on the host side.
        let address = system::nfs_address(SLOT);
        sh(&["ip", "link", "add", "mpgw140", "type", "dummy"]);
        sh(&["ip", "addr", "add", &format!("{address}/32"), "dev", "mpgw140"]);
        sh(&["ip", "link", "set", "mpgw140", "up"]);
        for i in 0..guests() {
            let (ns, host) = (format!("mpg{i}"), format!("mph{i}"));
            sh(&["ip", "netns", "add", &ns]);
            sh(&["ip", "link", "add", &host, "type", "veth", "peer", "name", "eth0", "netns", &ns]);
            sh(&["ip", "addr", "add", &format!("10.{SLOT}.1.1/32"), "dev", &host]);
            sh(&["ip", "link", "set", &host, "up"]);
            sh(&["ip", "route", "add", &format!("10.{SLOT}.1.{}/32", i + 2), "dev", &host]);
            for command in [
                format!("ip addr add 10.{SLOT}.1.{}/32 dev eth0", i + 2),
                "ip link set eth0 up".to_string(),
                "ip link set lo up".to_string(),
                format!("ip route add 10.{SLOT}.1.1/32 dev eth0"),
                format!("ip route add default via 10.{SLOT}.1.1"),
            ] {
                let mut argv = vec!["ip", "netns", "exec", ns.as_str()];
                argv.extend(command.split(' '));
                sh(&argv);
            }
            // Each guest its own NFS client identity, as nfs.nfs4_unique_id gives every VM
            // (otherwise the namespaces share one client and replace each other's state).
            let identify = format!("echo mp-live-{i}-$(cat /proc/sys/kernel/random/uuid) > /sys/fs/nfs/net/nfs_client/identifier");
            sh(&["ip", "netns", "exec", &ns, "sh", "-c", &identify]);
        }
        std::fs::create_dir_all(CGROOT).unwrap();
        std::fs::write(Path::new(CGROOT).join("cgroup.subtree_control"), "+memory +pids").unwrap();
        let host = live_host(Path::new(CGROOT));
        let mut n = nfs_with(host, &tmp.join("locks"));
        n.exportfs = x;
        n.unmounts = n.exportfs.unmounts.clone();
        n.sealed = Arc::new(multiplet_disk::exports::sealed::Sealed::new(n.unmounts.clone()));
        let vms: Vec<Value> = (0..guests()).map(|i| json!({"id": format!("vm-{i:04}")})).collect();
        // network.address_map(UID, SLOT, vms): no private volume, so no `share`.
        let addresses = Value::Object(
            (0..guests()).map(|i| (format!("vm-{i:04}"), json!({"index": i, "ip": format!("10.{SLOT}.1.{}", i + 2), "gateway": format!("10.{SLOT}.1.1")}))).collect(),
        );
        // The fleet's one writable volume, as driver.volume_exports lists it.
        let volumes = vec![json!({"name": "shared", "mount": "/shared", "path": p(&shared), "readOnly": false, "scope": "fleet"})];
        Some(Mutex::new(Live { tmp, mount, work, shared, n, vms, addresses, volumes }))
    })
    .as_ref()
    .map(|live| live.lock().unwrap_or_else(|e| e.into_inner()))
}

impl Live {
    fn serve(&self) -> multiplet_kernel::process::Identity {
        self.n.serve(UID, &self.work, SLOT, &exports_common::request(&self.vms, &self.addresses, &self.volumes).unwrap(), &json!({}), Some(&self.work.join("fleet"))).unwrap()
    }

    /// Run `script` in guest `index`'s namespace with the volume shared mounted (mount
    /// namespaces of `ip netns exec` do not persist across calls).
    fn guest(&self, index: usize, script: &str) -> String {
        let body = format!(
            "set -e; mkdir -p /mnt/g{index}; mount -t nfs4 -o {OPTIONS},clientaddr=10.{SLOT}.1.{} {}:{} /mnt/g{index}; cd /mnt/g{index}; {script}; cd /; umount /mnt/g{index}",
            index + 2,
            system::nfs_address(SLOT),
            nfs::pseudo("shared")
        );
        sh(&["ip", "netns", "exec", &format!("mpg{index}"), "unshare", "-m", "sh", "-c", &body])
    }

    /// Tear down the shared live Ganesha test fixture.
    fn tear_down(&self) {
        let _ = self.n.stop(UID, &self.work, false);
        for i in 0..guests() {
            sh_unchecked(&["ip", "netns", "del", &format!("mpg{i}")]);
            sh_unchecked(&["ip", "link", "del", &format!("mph{i}")]);
        }
        sh_unchecked(&["ip", "link", "del", "mpgw140"]);
        for path in [self.work.join("fleet"), self.shared.clone()] {
            let _ = self.n.exportfs.release(&path);
        }
        sh_unchecked(&["umount", &p(&self.mount)]);
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn group_of(t: &Live) -> PathBuf {
    t.n.group_path(UID).unwrap()
}

#[test]
#[ignore = "root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1)"]
fn test_1_serve_mount_write_claim() {
    let Some(t) = live() else { return };
    let began = std::time::Instant::now();
    let identity = t.serve();
    println!("\nserve answered in {:.2} s", began.elapsed().as_secs_f64());
    let group = group_of(&t);
    assert_eq!(system::cgroup_of(identity.pid).unwrap(), Some(group.clone()));
    let conf = std::fs::read_to_string(nfs::state_dir(&t.work).join("conf/ganesha.conf")).unwrap();
    let address = system::nfs_address(SLOT);
    for setting in ["RPC_Max_Connections = 10000;".to_string(), "Delegations = false;".to_string(), format!("Bind_addr = {address};")] {
        assert!(conf.contains(&setting), "{setting}");
    }
    assert!(group.parent().unwrap().join("memory.max").is_file());
    assert!(!group.join("memory.max").exists()); // memory is capped for every fleet's server together
    // Listens on the fleet's address only.
    let listening = sh(&["ss", "-Htln", "sport", "=", ":2049"]);
    // (Ganesha binds the IPv4-mapped form, [::ffff:10.<slot>.0.1].)
    assert!(listening.contains(&format!("{address}:2049")) || listening.contains(&format!("{address}]:2049")), "{listening}");
    for any in ["0.0.0.0:2049", "[::]:2049", "*:2049"] {
        assert!(!listening.contains(any), "{listening}");
    }
    t.guest(0, "echo hello > hello.txt; mkdir claim-1");
    assert_eq!(std::fs::read_to_string(t.shared.join("hello.txt")).unwrap(), "hello\n");
    // Exactly one guest wins a mkdir claim.
    let won: Vec<String> = (0..guests()).map(|i| t.guest(i, "mkdir claim-2 2>/dev/null && echo won || echo lost").trim().to_string()).collect();
    assert_eq!(won.iter().filter(|w| *w == "won").count(), 1, "{won:?}");
}

#[test]
#[ignore = "root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1)"]
fn test_2_crash_restarts_and_guests_resume() {
    let Some(t) = live() else { return };
    t.serve();
    let group = group_of(&t);
    let server = t.n.server_pid(&group).unwrap().unwrap();
    // A guest writing across the crash: its hard mount waits, then resumes.
    let script = format!(
        "set -e; mkdir -p /mnt/w; mount -t nfs4 -o {OPTIONS} {}:{} /mnt/w; for n in $(seq 1 60); do echo $n >> /mnt/w/across-crash.txt; sleep 0.5; done; umount /mnt/w",
        system::nfs_address(SLOT),
        nfs::pseudo("shared")
    );
    let mut writer = std::process::Command::new("ip")
        .args(["netns", "exec", "mpg1", "unshare", "-m", "sh", "-c", &script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    assert!(system::signal_member(server, &group, libc::SIGKILL).unwrap());
    let crashed = std::time::Instant::now();
    while matches!(t.n.server_pid(&group).unwrap(), None | Some(_) if t.n.server_pid(&group).unwrap().map(|pid| pid == server).unwrap_or(true))
        && crashed.elapsed().as_secs() < 30
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let again = t.n.server_pid(&group).unwrap();
    assert!(again.is_some() && again != Some(server));
    let (_, err, status) = system::communicate(&mut writer, 240.0).unwrap().expect("writer timed out after 240 seconds");
    assert_eq!(status, 0, "{err}");
    let lines: Vec<String> = std::fs::read_to_string(t.shared.join("across-crash.txt")).unwrap().split_whitespace().map(str::to_string).collect();
    assert_eq!(lines, (1..=60).map(|n| n.to_string()).collect::<Vec<_>>());
    println!("\nwriter finished {:.1} s after the crash; no line lost", crashed.elapsed().as_secs_f64());
}

#[test]
#[ignore = "root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1)"]
fn test_3_a_new_mount_adds_the_registry_export() {
    let Some(t) = live() else { return };
    let identity = t.serve();
    std::fs::create_dir_all(t.work.join("fleet")).unwrap();
    t.n.exportfs.ensure(&t.work.join("fleet"), false, true).unwrap();
    std::fs::write(t.work.join("fleet/fleet.json"), "{}\n").unwrap();
    assert_eq!(t.serve(), identity); // same supervisor; the server again, in a namespace with the new mount
    let body = format!(
        "set -e; mkdir -p /mnt/r; mount -t nfs4 -o {OPTIONS},ro {}:/fleet /mnt/r; cat /mnt/r/fleet.json; touch /mnt/r/x 2>/dev/null && echo writable || echo readonly; umount /mnt/r",
        system::nfs_address(SLOT)
    );
    let began = std::time::Instant::now();
    let mut out;
    loop {
        out = sh_unchecked(&["ip", "netns", "exec", "mpg2", "unshare", "-m", "sh", "-c", &body]);
        if out.0 || began.elapsed().as_secs() > 20 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    assert!(out.0, "{}", out.2);
    assert_eq!(out.1.split_whitespace().collect::<Vec<_>>(), ["{}", "readonly"]);
}

#[test]
#[ignore = "root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1)"]
fn test_4_stop_is_bounded_and_spares_everything_else() {
    let Some(t) = live() else { return };
    t.serve();
    let group = group_of(&t);
    let mut bystander = std::process::Command::new("sleep").arg("120").spawn().unwrap(); // root, outside the fleet's group
    system::atomic_json(&nfs::state_dir(&t.work).join(nfs::SUPERVISOR), &json!({"pid": 1, "start_ticks": "1"})).unwrap(); // forged
    let began = std::time::Instant::now();
    t.n.stop(UID, &t.work, false).unwrap();
    let took = began.elapsed().as_secs_f64();
    println!("\nstop took {took:.2} s");
    assert!(took < t.n.stop_timeout_s + t.n.kill_timeout_s);
    assert!(!group.exists());
    assert!(bystander.try_wait().unwrap().is_none());
    assert_eq!(sh_unchecked(&["pgrep", "-x", "ganesha.nfsd"]).1, "");
    assert!(!sh(&["ss", "-Htln", "sport", "=", ":2049"]).contains(":2049"));
    let _ = bystander.kill();
    let _ = bystander.wait();
}

/// Every guest takes one whole-file lock in a loop (flock(1); NFSv4 maps it to a
/// POSIX lock), appends a line and releases it. Prints each guest's lock waits:
/// polling clients wait in the Linux client's backoff steps (1, 2, 4, 8, 16, 30 s),
/// so a starved waiter's total lands on 1, 3, 7, 15, 31, 61, 91 s. Also the last test:
/// it tears down the shared fixture.
#[test]
#[ignore = "root in a disposable VM only (MULTIPLET_LIVE_GANESHA=1); the measurement itself also needs MULTIPLET_LIVE_LOCKS=1 (2 minutes)"]
fn test_5_contended_lock_waits() {
    let Some(t) = live() else { return };
    if std::env::var("MULTIPLET_LIVE_LOCKS").as_deref() != Ok("1") {
        eprintln!("skipped: a 2-minute measurement (MULTIPLET_LIVE_LOCKS=1)");
        t.tear_down();
        return;
    }
    t.serve();
    let seconds: u64 = std::env::var("MULTIPLET_LIVE_LOCK_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(120);
    std::fs::write(t.shared.join("lockfile"), "").unwrap();
    let script = format!(
        "end=$(($(date +%s) + {seconds})); while [ $(date +%s) -lt $end ]; do a=$(date +%s.%N); flock lockfile sh -c 'echo $$ >> locked.log'; b=$(date +%s.%N); echo \"$a $b\"; done"
    );
    let procs: Vec<_> = (0..guests())
        .map(|i| {
            let body = format!(
                "set -e; mkdir -p /mnt/l{i}; mount -t nfs4 -o {OPTIONS} {}:{} /mnt/l{i}; cd /mnt/l{i}; {script}; cd /; umount /mnt/l{i}",
                system::nfs_address(SLOT),
                nfs::pseudo("shared")
            );
            std::process::Command::new("ip")
                .args(["netns", "exec", &format!("mpg{i}"), "unshare", "-m", "sh", "-c", &body])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut waits: Vec<f64> = Vec::new();
    for (i, mut process) in procs.into_iter().enumerate() {
        let (out, _, _) = system::communicate(&mut process, seconds as f64 + 400.0).unwrap().expect("lock writer timed out");
        let mine: Vec<f64> = out
            .lines()
            .map(|line| {
                let words: Vec<_> = line.split_whitespace().collect();
                let [a,b] = words.as_slice() else { panic!("invalid lock timing row {line:?}"); };
                b.parse::<f64>().unwrap() - a.parse::<f64>().unwrap()
            })
            .collect();
        assert!(!mine.is_empty(), "guest {i} took no lock");
        let longest = mine.iter().cloned().fold(0.0, f64::max);
        let mut slow: Vec<f64> = mine.iter().filter(|w| **w > 0.9).map(|w| (w * 10.0).round() / 10.0).collect();
        slow.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("\nguest {i}: {} locks, max wait {longest:.1} s, waits > 0.9 s: {slow:?}", mine.len());
        waits.extend(mine);
    }
    println!("\nall: {} locks in {seconds} s by {} guests; max wait {:.1} s", waits.len(), guests(), waits.iter().cloned().fold(0.0, f64::max));
    t.tear_down();
}
