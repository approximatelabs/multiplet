//! A release is a set of programs: `derive` makes a new release from a sealed one with some
//! programs replaced (every other file a hard link into it), and `swap` points `app` at a
//! sealed release and restarts only the services whose programs differ, with no drain.
//!
//! `swap` keeps the live switch's guarantees: the two releases must declare the same storage
//! layout and harness contract (`runtime_break`), and the systemd units the target renders for
//! this node must be the installed ones (a swap installs nothing); the target's own
//! `check-deploy --live` checks the store schema and that admission is held; the restarted
//! host and memory services must be `KillMode=process`, so running VMs and harnesses survive
//! and the restarted host adopts them. A failed start goes back to the previous release and
//! restarts the same services.
use super::{
    activate,
    config::{write_atomic, PlatformConfig, ReleaseName, Result},
    current,
    inventory::{verify_release_binaries, PACKAGED_BINARIES, SERVICES},
    publish::{artifact, ReleaseMarker, MARKER},
    run::{self, Run},
    same_file_contents,
    upgrade::{self, run_step, SWITCH_JOURNAL},
    units,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The programs multiplet-host runs from its own release directory (host_service.rs
/// `Programs::for_release`): a new one is used only after the host restarts.
pub const HOST_HELPERS: &[&str] = &[
    "launcher",
    "vm_exec",
    "outbox_post",
    "image_validation_worker",
    "connection_log",
    "multiplet-nfs-sealed",
    "archive_job",
    "multiplet-egress",
];

fn packaged(name: &str) -> bool {
    PACKAGED_BINARIES.iter().any(|g| g.binaries.contains(&name))
}

/// The programs of `bin` that differ from `other_bin` (by inode first, then content).
fn changed_programs(bin: &Path, other_bin: &Path) -> Result<Vec<String>> {
    let mut changed = vec![];
    for group in PACKAGED_BINARIES {
        for &name in group.binaries {
            let (a, b) = (bin.join(name), other_bin.join(name));
            let same_inode = match (a.metadata(), b.metadata()) {
                (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
                _ => false,
            };
            if !same_inode && !same_file_contents(&a, &b)? {
                changed.push(name.to_owned());
            }
        }
    }
    Ok(changed)
}

/// The services to restart for these changed programs, in start order.
pub fn units_for(changed: &[String]) -> Vec<&'static str> {
    let has = |n: &str| changed.iter().any(|c| c == n);
    SERVICES
        .iter()
        .filter(|s| has(s.binary) || (s.unit == "multiplet-host" && HOST_HELPERS.iter().any(|h| has(h))))
        .map(|s| s.unit)
        .collect()
}

/// `derive ROOT NAME BIN_DIR [--from RELEASE] [--record JSON]`: the release NAME is FROM
/// (default: the current one) with each program in BIN_DIR that differs replaced. Every other
/// file is a hard link into FROM (nothing in a sealed release is ever written in place).
/// `bin/native.sha256`, `build.json` (`multiplet_commit` and `hotfix` from the record) and
/// the seal are rewritten. Refused when no program differs.
pub fn derive(root: &Path, name: &ReleaseName, programs: &Path, from: Option<&str>, record: Value) -> Result<Value> {
    let releases = root.join("releases");
    let from = match from {
        Some(f) => ReleaseName::parse(f)?,
        None => ReleaseName::parse(&current(&root.join("app")).ok_or("node is not on versioned releases")?)?,
    };
    let source = releases.join(from.as_str());
    if !source.join(MARKER).is_file() {
        return Err(format!("release {from} is not sealed").into());
    }
    let target = releases.join(name.as_str());
    if target.symlink_metadata().is_ok() {
        return Err(format!("release {name} exists").into());
    }
    let mut offered = vec![];
    for entry in fs::read_dir(programs)? {
        let entry = entry?;
        let file = entry.file_name().into_string().map_err(|_| "non-UTF8 program name")?;
        if entry.file_type()?.is_file() {
            if !packaged(&file) {
                return Err(format!("{file} is not a packaged program").into());
            }
            offered.push(file);
        }
    }
    offered.sort();
    let mut changed = vec![];
    for file in &offered {
        if !same_file_contents(&programs.join(file), &source.join("bin").join(file))? {
            changed.push(file.clone());
        }
    }
    if changed.is_empty() {
        return Err(format!("nothing to derive: every program equals {from}'s").into());
    }
    let partial = tempfile::Builder::new()
        .prefix(&format!(".{}.", name.as_str()))
        .suffix(".partial")
        .tempdir_in(&releases)?;
    let tree = partial.path();
    run_step(Command::new("cp").args(["-al", "--"]).arg(source.join(".")).arg(tree))?;
    for file in &changed {
        let mut tmp = tempfile::NamedTempFile::new_in(tree.join("bin"))?;
        std::io::copy(&mut File::open(programs.join(file))?, &mut tmp)?;
        tmp.as_file().set_permissions(fs::Permissions::from_mode(0o755))?;
        tmp.as_file().sync_all()?;
        tmp.persist(tree.join("bin").join(file))?;
    }
    let mut sums = String::new();
    for line in fs::read_to_string(tree.join("bin/native.sha256"))?.lines() {
        match line.split_once("  bin/") {
            Some((_, file)) if changed.iter().any(|c| c == file) => {
                sums.push_str(&format!("{}  bin/{file}\n", super::stage::sha256_file(&tree.join("bin").join(file))?))
            }
            _ => sums.push_str(&format!("{line}\n")),
        }
    }
    write_atomic(&tree.join("bin/native.sha256"), sums.as_bytes(), 0o644)?;
    verify_release_binaries(tree)?;
    let mut build: Value = serde_json::from_slice(&fs::read(tree.join("build.json"))?)?;
    let commit = record["commit"].as_str().map(str::to_owned).unwrap_or_else(|| name.as_str().to_owned());
    build["multiplet_commit"] = json!(commit);
    build["files"]["bin/native.sha256"] = json!(super::stage::sha256_file(&tree.join("bin/native.sha256"))?);
    build["hotfix"] = json!({"from": from.as_str(), "programs": changed, "record": record});
    write_atomic(&tree.join("build.json"), &[serde_json::to_vec_pretty(&build)?, b"\n".to_vec()].concat(), 0o644)?;
    let digest = artifact(tree)?;
    let marker = ReleaseMarker {
        name: name.as_str().to_owned(),
        commit: Some(commit),
        sealed_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64(),
        artifact: Some(digest.clone()),
    };
    write_atomic(&tree.join(MARKER), &[serde_json::to_vec(&marker)?, b"\n".to_vec()].concat(), 0o644)?;
    fs::set_permissions(tree, fs::Permissions::from_mode(0o755))?;
    fs::rename(partial.keep(), &target)?;
    File::open(&releases)?.sync_all()?;
    Ok(json!({"derived": name.as_str(), "from": from.as_str(), "programs": changed, "artifact": digest}))
}

/// Why `swap` from `previous` to `target` is refused (the change needs a drained switch).
fn refusal(previous: &Path, target: &Path) -> Result<Option<String>> {
    upgrade::check_layout(previous, target)?;
    if upgrade::runtime_break(previous)? != upgrade::runtime_break(target)? {
        return Ok(Some("the harness contract (runtime_break) changes".into()));
    }
    Ok(None)
}

fn restart_and_check(units: &[&str], config: &PlatformConfig, systemctl: &Path) -> Result<()> {
    if !units.is_empty() {
        run_step(Command::new(systemctl).arg("restart").args(units))?;
        // Type=simple is active at fork: a start that dies within the settle window is caught.
        std::thread::sleep(Duration::from_secs(config.release.restart_settle_secs));
    }
    for s in SERVICES {
        run_step(Command::new(systemctl).args(["is-active", "--quiet", s.unit]))?;
    }
    let wait = Duration::from_secs(config.release.host_socket_wait_secs);
    units::wait_socket(&config.host_root.join("control.sock"), wait)?;
    let port = config.service.port.filter(|&p| p != 0).unwrap_or(config.release.default_console_port);
    upgrade::wait_healthz(port, wait)
}

/// `swap ROOT NAME`: see the module documentation. Failure exit codes as `switch-upgrade`'s:
/// `run::UNCHANGED` (refused, or recovered onto the previous release), `run::STOPPED`
/// (the recovery failed too).
pub fn swap(root: &Path, name: &ReleaseName, run: &Run) -> Result<Value> {
    swap_with(root, name, run, Path::new("systemctl"), true)
}

pub fn swap_with(root: &Path, name: &ReleaseName, run: &Run, systemctl: &Path, system: bool) -> Result<Value> {
    if system {
        upgrade::installed_node(root)?;
    }
    let releases = root.join("releases");
    let guard = File::open(&releases)?;
    guard.lock()?;
    if releases.join(SWITCH_JOURNAL).exists() {
        return Err("an interrupted switch-upgrade must be finished first".into());
    }
    let previous = current(&root.join("app")).ok_or("node is not on versioned releases")?;
    *run.from.lock().unwrap() = Some(previous.clone());
    let (prev_dir, target) = (releases.join(&previous), releases.join(name.as_str()));
    if previous == name.as_str() {
        return Ok(json!({"swapped": false, "current": previous}));
    }
    if !target.join(MARKER).is_file() {
        return Err(format!("release {name} is not sealed").into());
    }
    run.step("verify");
    verify_release_binaries(&target)?;
    if let Some(why) = refusal(&prev_dir, &target)? {
        return Err(format!("swap refused: {why}; release it with a drained deploy").into());
    }
    let platform_file = root.join("platform.json");
    let (config, raw, _) = PlatformConfig::load(&platform_file)?;
    // A swap installs nothing, so the units this release would write for this node must be the
    // installed ones. They are compared as rendered: two trees can differ in a file the units
    // are rendered from and still render the same units.
    if system && !units::installed_matches_target(&target, &platform_file, &config, &raw, Path::new(units::SYSTEMD_DIR), Path::new(units::NEEDRESTART_POLICY))? {
        return Err("swap refused: this release renders systemd units that differ from the installed ones; release it with a drained deploy".into());
    }
    let changed = changed_programs(&target.join("bin"), &prev_dir.join("bin"))?;
    let restart = units_for(&changed);
    if system {
        for s in SERVICES.iter().filter(|s| s.kill_mode_process && restart.contains(&s.unit)) {
            let out = Command::new(systemctl).args(["show", "--property=KillMode", "--value", s.unit]).output()?;
            if out.stdout != b"process\n" {
                return Err(format!("swap refused: {} must use KillMode=process to keep its VMs", s.unit).into());
            }
        }
        // The target's own schema check, as the database owner; it also requires admission held.
        run.step("check-deploy");
        let mut check = upgrade::owner_command(&config.control_root, &target.join("bin/release-tree"))?;
        run_step(check.arg("check-deploy").arg(root).arg(&config.control_root).arg("--live"))?;
    }
    let binary = config.harness_binary.as_deref();
    let reload_admission = changed.iter().any(|c| c == "resource-io");
    run.step("activate");
    let switched = (|| -> Result<()> {
        activate(root, name, binary)?;
        run.step(&format!("restart {}", if restart.is_empty() { "nothing".into() } else { restart.join(" ") }));
        restart_and_check(&restart, &config, systemctl)?;
        *run.verified_at.lock().unwrap() = Some(std::time::Instant::now());
        if reload_admission && system {
            run.step("reload admission");
            resources::admission_reload::run(&platform_file, &target.join("bin/resource-io"), true)?;
        }
        Ok(())
    })();
    if let Err(e) = switched {
        run.step("recover");
        let back = ReleaseName::parse(&previous)?;
        let recovered = activate(root, &back, binary).and_then(|_| restart_and_check(&restart, &config, systemctl));
        *run.exit.lock().unwrap() = if recovered.is_ok() { run::UNCHANGED } else { run::STOPPED };
        return Err(match recovered {
            Ok(()) => format!("{e}; recovered: {previous} serves").into(),
            Err(r) => format!("{e}; recovery onto {previous} failed too: {r}").into(),
        });
    }
    let restarted: BTreeSet<&str> = restart.iter().copied().collect();
    Ok(json!({"swapped": true, "from": previous, "to": name.as_str(), "programs": changed, "restarted": restarted}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;

    fn release(root: &Path, name: &str, programs: &[(&str, &str)]) {
        let tree = root.join("releases").join(name);
        for dir in ["bin", "ops", "runtime"] {
            fs::create_dir_all(tree.join(dir)).unwrap();
        }
        let mut sums = String::new();
        for group in PACKAGED_BINARIES {
            for &p in group.binaries {
                let body = programs.iter().find(|(n, _)| *n == p).map_or("same", |(_, b)| b);
                fs::write(tree.join("bin").join(p), format!("\x7fELF{body}")).unwrap();
                sums.push_str(&format!("{}  bin/{p}\n", super::super::stage::sha256_file(&tree.join("bin").join(p)).unwrap()));
            }
        }
        fs::write(tree.join("bin/native.sha256"), sums).unwrap();
        fs::write(tree.join("ops/layout.json"), r#"{"features":["effects-per-fleet"]}"#).unwrap();
        fs::write(tree.join("ops/unit-policy.sha256"), "p\n").unwrap();
        fs::write(tree.join("runtime/affordance.lock.json"), r#"{"runtime_break":1}"#).unwrap();
        fs::write(tree.join("build.json"), r#"{"multiplet_commit":"base","files":{}}"#).unwrap();
        fs::write(tree.join(MARKER), format!(r#"{{"name":"{name}","commit":"base","sealed_at":1}}"#)).unwrap();
    }

    #[test]
    fn units_follow_the_programs_each_service_runs() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(units_for(&v(&["multiplet-node"])), ["multiplet-console"]);
        assert_eq!(units_for(&v(&["launcher", "multiplet"])), ["multiplet-host"]);
        assert_eq!(units_for(&v(&["memreclaim", "multiplet-node", "multiplet-host"])), ["multiplet-host", "multiplet-memreclaim", "multiplet-console"]);
        assert!(units_for(&v(&["multiplet", "release-tree", "indexes", "resource-io"])).is_empty());
    }

    #[test]
    fn derive_replaces_only_changed_programs_and_links_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        release(root, "a", &[]);
        std::os::unix::fs::symlink("releases/a", root.join("app")).unwrap();
        let built = root.join("built");
        fs::create_dir(&built).unwrap();
        fs::write(built.join("multiplet-node"), "\x7fELFnew").unwrap();
        fs::write(built.join("launcher"), "\x7fELFsame").unwrap();
        let name = ReleaseName::parse("a-hotfix-1").unwrap();
        let out = derive(root, &name, &built, None, json!({"commit": "base-hotfix-1", "diff": "d"})).unwrap();
        assert_eq!(out["programs"], json!(["multiplet-node"]));
        let (a, b) = (root.join("releases/a"), root.join("releases/a-hotfix-1"));
        assert_eq!(fs::read(b.join("bin/multiplet-node")).unwrap(), b"\x7fELFnew");
        assert_eq!(fs::read(a.join("bin/multiplet-node")).unwrap(), b"\x7fELFsame", "the source release is untouched");
        let ino = |p: &Path| p.metadata().unwrap().ino();
        assert_eq!(ino(&a.join("bin/launcher")), ino(&b.join("bin/launcher")));
        assert_eq!(ino(&a.join("ops/layout.json")), ino(&b.join("ops/layout.json")));
        assert_ne!(ino(&a.join("bin/native.sha256")), ino(&b.join("bin/native.sha256")));
        verify_release_binaries(&a).unwrap();
        verify_release_binaries(&b).unwrap();
        let build: Value = serde_json::from_slice(&fs::read(b.join("build.json")).unwrap()).unwrap();
        assert_eq!(build["multiplet_commit"], "base-hotfix-1");
        assert_eq!(build["hotfix"]["record"]["diff"], "d");
        assert_eq!(changed_programs(&b.join("bin"), &a.join("bin")).unwrap(), ["multiplet-node"]);
        // Nothing new, an existing name, an unknown program: refused.
        fs::remove_file(built.join("multiplet-node")).unwrap();
        assert!(derive(root, &ReleaseName::parse("x").unwrap(), &built, None, json!({})).is_err());
        assert!(derive(root, &name, &built, Some("a"), json!({})).is_err());
        fs::write(built.join("rogue"), "\x7fELF").unwrap();
        assert!(derive(root, &ReleaseName::parse("y").unwrap(), &built, None, json!({})).unwrap_err().to_string().contains("not a packaged"));
    }

    #[test]
    fn swap_refuses_layout_and_contract_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        release(root, "a", &[]);
        release(root, "b", &[("multiplet-node", "new")]);
        let (a, b) = (root.join("releases/a"), root.join("releases/b"));
        assert_eq!(refusal(&a, &b).unwrap(), None);
        fs::write(b.join("runtime/affordance.lock.json"), r#"{"runtime_break":2}"#).unwrap();
        assert!(refusal(&a, &b).unwrap().unwrap().contains("harness contract"));
        fs::write(b.join("ops/layout.json"), r#"{"features":["effects-per-fleet","other"]}"#).unwrap();
        assert!(refusal(&a, &b).is_err() || refusal(&a, &b).unwrap().unwrap().contains("layout"));
    }

    /// A swap restarts only the changed program's service, and a start that does not come up
    /// puts the previous release back.
    #[test]
    fn swap_restarts_only_changed_services_and_recovers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        release(root, "a", &[]);
        release(root, "b", &[("multiplet-node", "new")]);
        release(root, "c", &[("launcher", "new")]);
        std::os::unix::fs::symlink("releases/a", root.join("app")).unwrap();
        let host = root.join("host");
        fs::create_dir(&host).unwrap();
        let _sock = UnixListener::bind(host.join("control.sock")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let _ = s.read(&mut [0u8; 256]);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        fs::write(
            root.join("platform.json"),
            json!({"service": {"port": port}, "controlRoot": root.join("control"), "hostRoot": host,
                   "release": {"restartSettleSecs": 0, "hostSocketWaitSecs": 1}})
            .to_string(),
        )
        .unwrap();
        let log = root.join("systemctl.log");
        let systemctl = root.join("systemctl");
        crate::executables::write_executable(&systemctl, &format!("#!/bin/sh\necho \"$@\" >> {}\n[ ! -e {}/fail ] || [ \"$1\" != is-active ]\n", log.display(), root.display()));
        let swap = |n: &str| swap_with(root, &ReleaseName::parse(n).unwrap(), &Run::start("start"), &systemctl, false);

        let out = swap("b").unwrap();
        assert_eq!(out["restarted"], json!(["multiplet-console"]));
        assert_eq!(current(&root.join("app")).as_deref(), Some("b"));
        assert!(fs::read_to_string(&log).unwrap().starts_with("restart multiplet-console\n"));
        // b -> c: the console's program and a host helper differ.
        fs::remove_file(&log).unwrap();
        assert_eq!(swap("c").unwrap()["restarted"], json!(["multiplet-console", "multiplet-host"]));
        assert!(fs::read_to_string(&log).unwrap().starts_with("restart multiplet-host multiplet-console\n"));
        assert_eq!(swap("c").unwrap()["swapped"], false);
        // A service that does not come up: back on c.
        fs::write(root.join("fail"), "").unwrap();
        let run = Run::start("start");
        let e = swap_with(root, &ReleaseName::parse("a").unwrap(), &run, &systemctl, false).unwrap_err();
        assert_eq!(current(&root.join("app")).as_deref(), Some("c"));
        assert!(e.to_string().contains("recovery onto c failed"), "{e}");
        assert_eq!(*run.exit.lock().unwrap(), run::STOPPED);
    }
}
