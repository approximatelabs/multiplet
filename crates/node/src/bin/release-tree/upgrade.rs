//! First installation, upgrade preparation, live/drained switching, and full rollback recovery.
use super::{
    activate,
    config::{
        ensure_resource_contract, replace_platform, PlatformConfig, ReleaseName, Result,
    },
    current, deploy_check,
    inventory::{verify_release_binaries, SERVICES},
    preflight,
    publish::{publish_local, PublishReceipt, MARKER},
    same_file_contents, stage,
    units::{
        self, installed_matches_target, InstallServicesOpts, ServiceUnits, UnitPaths,
        NEEDRESTART_POLICY, SYSTEMD_DIR,
    },
    ActivateReceipt,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File},
    io,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize)]
pub struct PrepareReceipt {
    pub prepared: String,
    pub artifact: String,
}

#[derive(Debug, Deserialize)]
struct LockContract {
    #[serde(default)]
    runtime_break: u64,
}

#[derive(Debug, Deserialize)]
struct LayoutFile {
    features: Vec<String>,
}

pub fn run_step(cmd: &mut Command) -> Result<()> {
    let status = cmd.process_group(0).stdout(io::stderr()).status()?;
    if !status.success() {
        return Err(format!("{cmd:?} exited with {status}").into());
    }
    Ok(())
}

/// Extract the `path=...` value from `systemctl show --property=ExecStart --value`.
fn parse_exec_start_path(raw: &str) -> Option<String> {
    let after = raw.split("path=").nth(1)?;
    let field = after.split(';').next()?.trim();
    if field.is_empty() {
        return None;
    }
    Some(field.to_owned())
}

pub(super) fn installed_node(root: &Path) -> Result<()> {
    let bin = root.join("app/bin");
    for svc in SERVICES {
        let output = Command::new("systemctl")
            .args(["show", "--property=ExecStart", "--value", svc.unit])
            .output()?;
        let expected = bin.join(svc.binary);
        let actual = String::from_utf8(output.stdout)
            .ok()
            .and_then(|s| parse_exec_start_path(&s));
        if !output.status.success() || actual.as_deref() != Some(expected.to_string_lossy().as_ref())
        {
            return Err(format!("{} must already run {}", svc.unit, expected.display()).into());
        }
    }
    Ok(())
}

fn require_first_install() -> Result<()> {
    for verb in ["is-enabled", "is-active"] {
        let status = Command::new("systemctl")
            .args([verb, "--quiet", "multiplet-console"])
            .status()?;
        match status.code() {
            Some(0) => {
                return Err(
                    "a node console is already installed or active; use the upgrade path".into(),
                );
            }
            Some(1 | 3 | 4) => (),
            _ => return Err(format!("systemctl {verb} failed: {status}").into()),
        }
    }
    Ok(())
}

pub(super) fn owner_command(control: &Path, program: &Path) -> Result<Command> {
    let uid = fs::metadata(control.join("control.sqlite"))?.uid();
    let mut cmd = Command::new("sudo");
    cmd.args(["-n", "-u", &format!("#{uid}"), "--"])
        .arg(program);
    Ok(cmd)
}

/// The switch's heavy work into `name` while the running release serves (RELEASE.md,
/// "Node upgrade contract"). No layout migration this release registers has any, so this
/// checks the release and answers `needed: false`. Under the release lock, so never beside
/// a switch.
pub fn prepare_switch(root: &Path, name: &ReleaseName, _run: &super::run::Run) -> Result<serde_json::Value> {
    installed_node(root)?;
    let releases = root.join("releases");
    let guard = File::open(&releases)?;
    guard.lock()?;
    let target = releases.join(name.as_str());
    if !target.join(MARKER).is_file() {
        return Err("release incomplete; prepare it before switching".into());
    }
    check_layout(&root.join("app"), &target)?;
    Ok(serde_json::json!({"needed": false}))
}

/// Build, verify, and publish a release from `node` into `<root>/releases/<name>`.
fn build_and_publish(root: &Path, node: &Path) -> Result<PublishReceipt> {
    if root
        .join("app/runtime/affordance/ref/tokenizers")
        .try_exists()?
    {
        return Err("move runtime/affordance/ref/tokenizers to runtime/tokenizers and update platform tokenizer paths before upgrading".into());
    }
    let git = Command::new("git")
        .arg("-C")
        .arg(node)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .stderr(Stdio::inherit())
        .output()?;
    if !git.status.success() {
        return Err("the installer needs a Git checkout of its release".into());
    }
    let commit = ReleaseName::parse(std::str::from_utf8(&git.stdout)?.trim())?;

    run_step(
        Command::new("sudo")
            .args(["-n", "--"])
            .arg(env::current_exe()?)
            .arg("check-host")
            .arg(root.join("platform.json")),
    )?;

    let staging = tempfile::tempdir()?;
    let tree = staging.path();
    fs::set_permissions(tree, fs::Permissions::from_mode(0o755))?;
    stage::stage_full_release(node, commit.as_str(), tree)?;

    let receipt = publish_local(tree, root, &commit)?;
    let sealed = ReleaseName::parse(&receipt.sealed)?;
    let release = root.join("releases").join(sealed.as_str());
    verify_release_binaries(&release)?;
    Ok(receipt)
}

pub fn install_new(root: &Path, node: &Path) -> Result<PublishReceipt> {
    require_first_install()?;
    eprintln!(
        "First install on this host:\n{}",
        fs::read_to_string(node.join("ops/host-changes.txt"))?
    );
    let receipt = build_and_publish(root, node)?;
    run_step(
        Command::new("sudo")
            .args(["-n", "--"])
            .arg(
                root.join("releases")
                    .join(&receipt.sealed)
                    .join("bin/release-tree"),
            )
            .arg("finish-first-install")
            .arg(root)
            .arg(&receipt.sealed),
    )?;
    Ok(receipt)
}

pub fn finish_first_install(root: &Path, name: &ReleaseName) -> Result<ActivateReceipt> {
    let releases = root.join("releases");
    let guard = File::open(&releases)?;
    guard.lock()?;
    require_first_install()?;
    let release = releases.join(name.as_str());
    let platform_path = root.join("platform.json");
    preflight::check(&platform_path)?;
    let (config, mut raw, original) = PlatformConfig::load(&platform_path)?;
    let changed = ensure_resource_contract(&config, &mut raw)?;
    let control = &config.control_root;
    let binary = config
        .harness_binary
        .as_deref()
        .ok_or("platform.json missing harnessBinary")?;

    match fs::metadata(control.join("control.sqlite")) {
        Ok(meta) => run_step(
            Command::new("sudo")
                .args(["-n", "-u", &format!("#{}", meta.uid()), "--"])
                .arg(release.join("bin/release-tree"))
                .arg("check-deploy")
                .arg(root)
                .arg(control)
                .arg("--first-install"),
        )?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            deploy_check::check(&root.join("app"), control, deploy_check::Mode::FirstInstall)?;
        }
        Err(e) => return Err(e.into()),
    }
    if changed {
        let mut bytes = serde_json::to_vec_pretty(&raw)?;
        bytes.push(b'\n');
        replace_platform(&platform_path, &format!("{:x}", Sha256::digest(&original)), &bytes)?;
    }
    let switched = activate(root, name, Some(binary))?;
    units::install_services(
        &release,
        InstallServicesOpts {
            platform: platform_path.clone(),
            user: None,
            port: None,
            policy_only: false,
            initialize: true,
        },
        Path::new(NEEDRESTART_POLICY),
    )?;
    resources::admission_reload::run(&platform_path, &release.join("bin/resource-io"), true)?;
    Ok(switched)
}

pub fn prepare_upgrade(root: &Path, node: &Path) -> Result<PrepareReceipt> {
    installed_node(root)?;
    let dirty = Command::new("git")
        .arg("-C")
        .arg(node)
        .args([
            "status",
            "--porcelain",
            "--",
            ".",
            "../Cargo.toml",
            "../Cargo.lock",
            "../rust-toolchain.toml",
            "../crates",
            "../spec",
            "../viewer/static",
        ])
        .output()?;
    if !dirty.status.success() || !dirty.stdout.is_empty() {
        return Err(format!(
            "uncommitted release sources; commit before deploying: {}",
            String::from_utf8_lossy(&dirty.stdout)
        )
        .into());
    }
    let receipt = build_and_publish(root, node)?;
    after_publish(root, receipt)
}

/// `prepare-upgrade` for a release tree staged elsewhere (`release-tree stage` on a build
/// machine, then copied here): the same host check, seal, indexes and collection, without a
/// build on this node. The tree's `build.json` names its commit; `publish` checks the copy
/// against the artifact digest of what was sealed.
pub fn prepare_staged(root: &Path, tree: &Path) -> Result<PrepareReceipt> {
    installed_node(root)?;
    let build: serde_json::Value = serde_json::from_slice(
        &fs::read(tree.join("build.json")).map_err(|e| format!("{}: {e}", tree.join("build.json").display()))?,
    )?;
    let commit = ReleaseName::parse(build["multiplet_commit"].as_str().ok_or("build.json names no commit")?)?;
    run_step(
        Command::new("sudo")
            .args(["-n", "--"])
            .arg(tree.join("bin/release-tree"))
            .arg("check-host")
            .arg(root.join("platform.json")),
    )?;
    let receipt = publish_local(tree, root, &commit)?;
    let sealed = ReleaseName::parse(&receipt.sealed)?;
    verify_release_binaries(&root.join("releases").join(sealed.as_str()))?;
    after_publish(root, receipt)
}

/// A sealed release's indexes are built and older releases collected.
fn after_publish(root: &Path, receipt: PublishReceipt) -> Result<PrepareReceipt> {
    let release = root.join("releases").join(&receipt.sealed);
    let cfg_out = Command::new("sudo")
        .args(["-n", "cat", "--"])
        .arg(root.join("platform.json"))
        .output()?;
    if !cfg_out.status.success() {
        return Err("cannot read the installed platform configuration".into());
    }
    let config: PlatformConfig = serde_json::from_slice(&cfg_out.stdout)?;
    let owner = Command::new("sudo")
        .args(["-n", "stat", "-c", "%u", "--"])
        .arg(config.control_root.join("control.sqlite"))
        .output()?;
    if !owner.status.success() {
        return Err("cannot find the controller database owner".into());
    }
    let uid: u32 = std::str::from_utf8(&owner.stdout)?.trim().parse()?;
    run_step(
        Command::new("sudo")
            .args(["-n", "-u", &format!("#{uid}"), "--"])
            .arg(release.join("bin/indexes"))
            .arg(&config.control_root),
    )?;
    if current(&root.join("app")).is_some() {
        if let Err(e) = run_step(
            Command::new("sudo")
                .args(["-n", "--"])
                .arg(release.join("bin/release-tree"))
                .arg("gc")
                .arg(root)
                .arg("--control")
                .arg(&config.control_root)
                .arg("--protect")
                .arg(&receipt.sealed),
        ) {
            eprintln!("release collection: {e}");
        }
    }
    Ok(PrepareReceipt {
        prepared: receipt.sealed,
        artifact: receipt.artifact,
    })
}

pub(super) fn runtime_break(release: &Path) -> Result<u64> {
    let lock: LockContract =
        serde_json::from_slice(&fs::read(release.join("runtime/affordance.lock.json"))?)?;
    Ok(lock.runtime_break)
}

/// Verify that both releases declare the same state layout features in `ops/layout.json`.
/// Any added or removed feature requires a storage layout migration and is refused.
pub(super) fn check_layout(app: &Path, target: &Path) -> Result<()> {
    let read_features = |tree: &Path| -> Result<Vec<String>> {
        let layout: LayoutFile = serde_json::from_slice(
            &fs::read(tree.join("ops/layout.json"))
                .map_err(|_| "missing state layout declaration")?,
        )?;
        Ok(layout.features)
    };
    let (old, new) = (read_features(app)?, read_features(target)?);
    if old.iter().any(|f| !new.contains(f)) || new.iter().any(|f| !old.contains(f)) {
        return Err(format!("release requires a storage layout migration ({old:?} -> {new:?})").into());
    }
    Ok(())
}

pub(super) fn wait_healthz(port: u16, timeout: Duration) -> Result<()> {
    // The address is pinned: no proxy from the environment sits between the tool and the node.
    let request = kernel::fetch::Request::get(format!("http://127.0.0.1:{port}/healthz"));
    let probe = || kernel::fetch::urlopen(&request, Duration::from_secs(2), Some("127.0.0.1")).is_ok();
    let deadline = Instant::now() + timeout;
    loop {
        if probe() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "console health endpoint http://127.0.0.1:{port}/healthz did not answer 200 OK within {timeout:?}"
            )
            .into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn start_and_check_services(action: &str, config: &PlatformConfig, systemctl: &Path) -> Result<()> {
    let forward: Vec<&str> = SERVICES.iter().map(|s| s.unit).collect();
    let tunables = &config.release;
    let settle = Duration::from_secs(tunables.restart_settle_secs);
    let ready_wait = Duration::from_secs(tunables.host_socket_wait_secs);
    let host_socket = config.host_root.join("control.sock");
    let console_port = config
        .service
        .port
        .filter(|&p| p != 0)
        .unwrap_or(tunables.default_console_port);

    let all_active = || -> Result<()> {
        for &unit in &forward {
            run_step(Command::new(systemctl).args(["is-active", "--quiet", unit]))?;
        }
        Ok(())
    };
    let verify_healthy = || -> Result<()> {
        // Type=simple reports active at fork; wait through the bounded settle window,
        // verify all services remain active, then confirm host socket and console /healthz.
        std::thread::sleep(settle);
        all_active()?;
        units::wait_socket(&host_socket, ready_wait)?;
        wait_healthz(console_port, ready_wait)?;
        all_active()
    };

    let attempt = || -> Result<()> {
        run_step(Command::new(systemctl).arg(action).args(&forward))?;
        verify_healthy()
    };

    if let Err(err) = attempt() {
        let mut limited = Vec::new();
        for &unit in &forward {
            let out = Command::new(systemctl)
                .args(["show", "-p", "Result", "--value", unit])
                .output()?;
            if out.status.success() && out.stdout == b"start-limit-hit\n" {
                limited.push(unit);
            }
        }
        if limited.is_empty() {
            return Err(err);
        }
        run_step(Command::new(systemctl).arg("reset-failed").args(&limited))?;
        run_step(Command::new(systemctl).arg("start").args(&limited))?;
        verify_healthy()?;
    }
    Ok(())
}

fn stop_for_switch(
    systemctl: &Path,
    live: bool,
    service_units: Option<&ServiceUnits>,
    paths: &UnitPaths<'_>,
    stop_attempted: &mut bool,
) -> Result<()> {
    if !live {
        if let Some(service_units) = service_units {
            service_units.stage(paths, systemctl)?;
            // Load the complete policy while all services are still up. Mount and start
            // jobs wait until the old services have stopped and the app has switched.
            // Nothing to load when no unit changes: a reload costs seconds on a node with many
            // mounts (11 s at ~33,000 units).
            units::reload_units(systemctl)?;
        }
    }
    *stop_attempted = true;
    units::stop_services(systemctl)?;
    Ok(())
}

/// Run every recovery step regardless of earlier failures and collect all errors.
fn run_recovery(
    activate_prev: impl FnOnce() -> Result<()>,
    restore_units: Option<impl FnOnce() -> Result<()>>,
    restart: impl FnOnce() -> Result<()>,
    rollback_admission: Option<impl FnOnce() -> Result<()>>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Err(e) = activate_prev() {
        errors.push(format!("restore previous release: {e}"));
    }
    if let Some(restore) = restore_units {
        if let Err(e) = restore() {
            errors.push(format!("restore systemd units: {e}"));
        }
    }
    if let Err(e) = restart() {
        errors.push(format!("restart services: {e}"));
    }
    if let Some(rollback) = rollback_admission {
        if let Err(e) = rollback() {
            errors.push(format!("rollback admission: {e}"));
        }
    }
    errors
}

/// The durable record of a switch in progress, in `ROOT/releases` (`run::Run::journal`).
pub const SWITCH_JOURNAL: &str = ".switch.json";

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// True when the rendered systemd units and needrestart policy of `name` already match
/// what is installed on this host (meaning a live switch does not need to rewrite units).
pub fn units_match(root: &Path, name: &ReleaseName) -> Result<bool> {
    let target = root.join("releases").join(name.as_str());
    let platform_file = root.join("platform.json");
    let (config, raw, _) = PlatformConfig::load(&platform_file)?;
    installed_matches_target(
        &target,
        &platform_file,
        &config,
        &raw,
        Path::new(SYSTEMD_DIR),
        Path::new(NEEDRESTART_POLICY),
    )
}

/// A failure sets `run.exit` (`run::UNCHANGED` or `run::STOPPED`).
pub fn switch_upgrade(root: &Path, name: &ReleaseName, live: bool, run: &super::run::Run) -> Result<ActivateReceipt> {
    installed_node(root)?;
    let releases = root.join("releases");
    let guard = File::open(&releases)?;
    guard.lock()?;

    let app = root.join("app");
    let journal_path = releases.join(SWITCH_JOURNAL);
    let interrupted = match fs::read(&journal_path) {
        Ok(bytes) => {
            // Until replay verifies a serving release, a failure needs operator attention.
            *run.exit.lock().unwrap() = super::run::STOPPED;
            let record: serde_json::Value = serde_json::from_slice(&bytes)?;
            if record["to"].as_str() != Some(name.as_str()) {
                return Err(format!("resume the interrupted switch to {} first", record["to"]).into());
            }
            Some(record)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let active = current(&app).ok_or("node is not on versioned releases")?;
    let previous = match &interrupted {
        // The target symlink can already be visible before its services have started.
        Some(record) => record["from"].as_str().ok_or("invalid switch journal: missing from")?.to_owned(),
        None => active,
    };
    *run.from.lock().unwrap() = Some(previous.clone());
    let previous_name = ReleaseName::parse(&previous)?;
    let previous_dir = releases.join(previous_name.as_str());
    let target = releases.join(name.as_str());
    if !target.symlink_metadata()?.is_dir() || !target.join(MARKER).is_file() {
        return Err("release incomplete; prepare it before switching".into());
    }

    verify_release_binaries(&target)?;
    check_layout(&previous_dir, &target)?;

    let platform_file = root.join("platform.json");
    let (config, raw, original) = PlatformConfig::load(&platform_file)?;
    let control = &config.control_root;
    let binary = config
        .harness_binary
        .as_deref()
        .ok_or("platform.json missing harnessBinary")?;

    let tool = env::current_exe()?;
    let run_deploy_check = || -> Result<()> {
        let mut cmd = owner_command(control, &tool)?;
        cmd.arg("check-deploy").arg(root).arg(control);
        if live {
            cmd.arg("--live");
        }
        run_step(&mut cmd)
    };
    run_deploy_check()?;

    // Compare unit-policy hashes between releases. If the source hash differs
    // (e.g. a crate/import refactor inside release-tree), compare the rendered unit
    // files directly against what is installed so harmless code refactors stay live switches.
    let policy_changed = if fs::read(previous_dir.join("ops/unit-policy.sha256"))?
        != fs::read(target.join("ops/unit-policy.sha256"))?
    {
        !installed_matches_target(
            &target,
            &platform_file,
            &config,
            &raw,
            Path::new(SYSTEMD_DIR),
            Path::new(NEEDRESTART_POLICY),
        )?
    } else {
        false
    };

    let unit_paths = UnitPaths::system(Path::new(NEEDRESTART_POLICY));
    let target_resource_io = target.join("bin/resource-io");
    let prev_resource_io = previous_dir.join("bin/resource-io");
    // Reload admission daemons whenever resource-io changes, including on rollback.
    let reload_admission = target_resource_io.is_file()
        && !same_file_contents(&target_resource_io, &prev_resource_io)?;

    if live {
        for svc in SERVICES.iter().filter(|s| s.kill_mode_process) {
            let output = Command::new("systemctl")
                .args(["show", "--property=KillMode", "--value", svc.unit])
                .output()?;
            if !output.status.success() || output.stdout != b"process\n" {
                return Err(
                    format!("--live refused: {} must use KillMode=process", svc.unit).into(),
                );
            }
        }
        if runtime_break(&previous_dir)? != runtime_break(&target)? {
            return Err(
                "--live refused: the harness contract changes; drain fleets first".into(),
            );
        }
        if policy_changed {
            return Err(
                "--live refused: systemd unit or host service policy changes; drain fleets first"
                    .into(),
            );
        }
    }

    INTERRUPTED.store(false, Ordering::Relaxed);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        if unsafe { libc::signal(sig, interrupt as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error().into());
        }
    }

    let service_units = if policy_changed {
        let settings = units::resolve_settings(&config, None, None)?;
        let service_units = ServiceUnits::render(&target, &platform_file, &config, &raw, settings)?;
        units::prepare_proxy_account()?;
        Some(service_units)
    } else {
        None
    };
    let unit_snapshot = service_units
        .as_ref()
        .map(|service_units| service_units.snapshot(&unit_paths))
        .transpose()?;
    run.journal(&journal_path, previous_name.as_str(), name.as_str())?;
    let systemctl = Path::new("systemctl");
    let mut stop_attempted = false;
    let mut admission_attempted = false;

    let switched = (|| -> Result<ActivateReceipt> {
        run.step("stop services");
        *run.stopped_at.lock().unwrap() = Some(std::time::Instant::now());
        stop_for_switch(
            systemctl,
            live,
            service_units.as_ref(),
            &unit_paths,
            &mut stop_attempted,
        )?;
        run_deploy_check()?;
        if fs::read(&platform_file)? != original {
            return Err("platform.json changed during deployment; retry".into());
        }
        if !live {
            run.step("hand over shared locks");
            multiplet_meter::system::hand_over(control).map_err(|e| e.to_string())?;
        }
        run.step("activate and start services");
        let receipt = activate(root, name, Some(binary))?;
        if let Some(service_units) = &service_units {
            service_units.start_dependencies(&unit_paths, systemctl)?;
        }
        start_and_check_services(if live { "restart" } else { "start" }, &config, systemctl)?;
        *run.verified_at.lock().unwrap() = Some(std::time::Instant::now());
        if reload_admission {
            admission_attempted = true;
            resources::admission_reload::run(&platform_file, &target_resource_io, true)?;
        }
        Ok(receipt)
    })();

    if let Err(e) = switched {
        run.step("recover");
        if interrupted.is_some() {
            // The original unit snapshot belonged to the killed process.
            units::stop_services(systemctl)?;
            return Err(format!("replay failed: {e}; services stopped; retry the interrupted switch").into());
        }
        eprintln!(
            "switch failed: {e}; recovering services on {}",
            app.display()
        );
        let restore_units = unit_snapshot
            .as_ref()
            .map(|snapshot| || snapshot.restore(systemctl));
        let rollback_admission = if admission_attempted {
            Some(|| {
                if prev_resource_io.is_file() {
                    resources::admission_reload::run(&platform_file, &prev_resource_io, true)?;
                    Ok(())
                } else {
                    Err(format!(
                        "missing previous admission binary {}",
                        prev_resource_io.display()
                    )
                    .into())
                }
            })
        } else {
            None
        };
        let recovery_errors = run_recovery(
            || {
                if !stop_attempted {
                    return Ok(());
                }
                activate(root, &previous_name, Some(binary)).map(|_| ())
            },
            restore_units,
            || {
                if stop_attempted {
                    start_and_check_services("restart", &config, systemctl)?;
                }
                Ok(())
            },
            rollback_admission,
        );
        if recovery_errors.is_empty() {
            *run.verified_at.lock().unwrap() = Some(std::time::Instant::now());
            run.close_journal();
            *run.exit.lock().unwrap() = super::run::UNCHANGED;
            return Err(e);
        }
        if stop_attempted {
            // The verification itself may fail after systemd has started some units.
            if let Err(stop) = units::stop_services(systemctl) {
                eprintln!("could not stop services after failed recovery: {stop}");
            }
            *run.exit.lock().unwrap() = super::run::STOPPED;
        }
        for err in &recovery_errors {
            eprintln!("service recovery failed: {err}");
        }
        return Err(format!(
            "{e}; service recovery also had {} error(s): {}",
            recovery_errors.len(),
            recovery_errors.join("; ")
        )
        .into());
    }

    let result = switched.unwrap();
    run.close_journal();
    if INTERRUPTED.load(Ordering::Relaxed) {
        eprintln!("signal received during switch; switch completed successfully");
    }
    Ok(result)
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;

    #[test]
    fn check_layout_allows_identical_features_and_refuses_differences() {
        let dir = tempfile::tempdir().unwrap();
        let release = |name: &str, features: &str| {
            let tree = dir.path().join(name);
            fs::create_dir_all(tree.join("ops")).unwrap();
            fs::write(tree.join("ops/layout.json"), format!(r#"{{"features":{features}}}"#)).unwrap();
            tree.canonicalize().unwrap()
        };
        let (old, new) = (release("old", r#"["fleet-control"]"#), release("new", r#"["fleet-control","effects-per-fleet"]"#));
        let unknown = release("unknown", r#"["fleet-control","effects-per-fleet","other"]"#);
        assert!(check_layout(&new, &new).is_ok());
        assert!(check_layout(&old, &new).unwrap_err().to_string().contains("storage layout migration"));
        assert!(check_layout(&new, &old).unwrap_err().to_string().contains("storage layout migration"));
        assert!(check_layout(&new, &unknown).unwrap_err().to_string().contains("storage layout migration"));
    }

    #[test]
    fn parse_exec_start_extracts_exact_path() {
        assert_eq!(
            parse_exec_start_path(
                "{ path=/data/multiplet/app/bin/multiplet-host ; argv[]=/data/multiplet/app/bin/multiplet-host /data/multiplet/platform.json ; ignore_errors=no }"
            )
            .as_deref(),
            Some("/data/multiplet/app/bin/multiplet-host")
        );
        assert_eq!(
            parse_exec_start_path(
                "{ path=/srv/my node/app/bin/multiplet-node ; argv[]=... }"
            )
            .as_deref(),
            Some("/srv/my node/app/bin/multiplet-node")
        );
        assert_eq!(parse_exec_start_path(""), None);
    }

    #[test]
    fn run_recovery_executes_every_step_and_reports_all_errors() {
        let ran = std::cell::RefCell::new(Vec::new());
        let errors = run_recovery(
            || {
                ran.borrow_mut().push("activate");
                Err("activate boom".into())
            },
            Some(|| {
                ran.borrow_mut().push("restore_units");
                Err("units boom".into())
            }),
            || {
                ran.borrow_mut().push("restart");
                Err("restart boom".into())
            },
            Some(|| {
                ran.borrow_mut().push("admission");
                Err("admission boom".into())
            }),
        );
        assert_eq!(
            *ran.borrow(),
            ["activate", "restore_units", "restart", "admission"]
        );
        assert_eq!(errors.len(), 4);
        assert!(errors[0].contains("activate boom"));
        assert!(errors[1].contains("units boom"));
        assert!(errors[2].contains("restart boom"));
        assert!(errors[3].contains("admission boom"));
    }

    #[test]
    fn drained_switch_and_recovery_each_reload_once_after_writing_all_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let control = root.join("control");
        let projects = control.join("projects");
        let target = root.join("releases/new");
        let systemd = root.join("systemd");
        let runtime = root.join("runtime");
        let policy = root.join("needrestart.conf");
        let paths = UnitPaths {
            systemd: &systemd,
            policy: &policy,
            system_control: &systemd,
            runtime_control: &runtime,
        };
        let raw = serde_json::json!({
            "controlRoot": control,
            "hostRoot": root.join("host"),
            "capacity": {"memoryMiB": 2048},
            "hostReserveMiB": 1024,
        });
        let config = serde_json::from_value(raw.clone())?;
        fs::create_dir_all(target.join("ops"))?;
        fs::create_dir_all(&projects)?;
        fs::create_dir_all(systemd.join("system.slice.d"))?;
        fs::create_dir_all(systemd.join("multi-user.target.wants"))?;
        fs::create_dir_all(runtime.join("multiplet.slice.d"))?;
        fs::write(target.join("ops/needrestart.conf"), "new-policy")?;
        fs::write(systemd.join("multiplet.slice"), "[Slice]\nMemoryMax=80M\n")?;
        fs::write(
            runtime.join("multiplet.slice.d/50-MemoryMax.conf"),
            "[Slice]\nMemoryMax=83886080\n",
        )?;
        fs::write(
            systemd.join("system.slice.d/50-multiplet.conf"),
            "old-weight",
        )?;
        fs::write(systemd.join("multiplet-host.service"), "old-host")?;
        fs::write(&policy, "old-policy")?;
        let units = ServiceUnits::render(
            &target,
            &root.join("platform.json"),
            &config,
            &raw,
            ("multiplet".into(), 8118),
        )?;
        let snapshot = units.snapshot(&paths)?;

        let systemctl = root.join("systemctl");
        crate::executables::write_executable(
            &systemctl,
            r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
echo "$*" >>calls
mount_unit=$(systemd-escape --path --suffix=mount "$PWD/control/projects")
case "$*" in
  "--no-reload mask "*)
    ln -s /dev/null systemd/nfs-ganesha.service
    ln -s /dev/null systemd/nfs-ganesha-lock.service
    ;;
  "--no-reload enable "*)
    mkdir systemd/local-fs.target.wants
    ln -s "../$mount_unit" "systemd/local-fs.target.wants/$mount_unit"
    ;;
  daemon-reload | "stop multiplet-console "*)
    if [ -e recovering ]; then
      grep -Fxq 'MemoryMax=80M' systemd/multiplet.slice
      grep -Fxq 'MemoryMax=83886080' runtime/multiplet.slice.d/50-MemoryMax.conf
      grep -Fxq old-weight systemd/system.slice.d/50-multiplet.conf
      grep -Fxq old-host systemd/multiplet-host.service
      grep -Fxq old-policy needrestart.conf
      [ ! -e "systemd/$mount_unit" ]
      [ ! -L "systemd/local-fs.target.wants/$mount_unit" ]
      [ ! -L systemd/nfs-ganesha.service ]
      [ ! -e systemd/multiplet-console.service ]
    else
      grep -Fxq 'MemoryMax=3072M' systemd/multiplet.slice
      [ ! -e runtime/multiplet.slice.d/50-MemoryMax.conf ]
      grep -Fxq 'CPUWeight=1000' systemd/system.slice.d/50-multiplet.conf
      grep -Fxq new-policy needrestart.conf
      grep -Fxq 'Options=bind,nosuid,nodev' "systemd/$mount_unit"
      [ -e "systemd/local-fs.target.wants/$mount_unit" ]
      [ -L systemd/nfs-ganesha.service ]
      for unit in multiplet-host multiplet-memreclaim multiplet-console; do
        grep -q '^ExecStart=' "systemd/$unit.service"
      done
    fi
    ;;
esac
"#,
        );
        let mut stop_attempted = false;
        stop_for_switch(&systemctl, false, Some(&units), &paths, &mut stop_attempted)?;
        assert!(stop_attempted);
        let mountinfo = root.join("mountinfo");
        fs::write(
            &mountinfo,
            format!(
                "42 1 0:1 / {} rw,nosuid,nodev - ext4 /dev/test rw\n",
                projects.display()
            ),
        )?;
        units.start_dependencies_with(&paths, &systemctl, &mountinfo)?;
        units::start_services(&systemctl)?;
        let calls = fs::read_to_string(root.join("calls"))?;
        assert_eq!(calls.lines().filter(|call| *call == "daemon-reload").count(), 1);

        fs::write(root.join("recovering"), "")?;
        let errors = run_recovery(
            || Ok(()),
            Some(|| snapshot.restore(&systemctl)),
            || run_step(Command::new(&systemctl).args(["restart", "multiplet-host"])),
            None::<fn() -> Result<()>>,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let calls = fs::read_to_string(root.join("calls"))?;
        let mount = calls
            .lines()
            .nth(1)
            .unwrap()
            .split_whitespace()
            .nth(2)
            .unwrap();
        assert_eq!(
            calls,
            format!(concat!(
                "--no-reload mask nfs-ganesha.service nfs-ganesha-lock.service\n",
                "--no-reload enable {} multiplet-host multiplet-memreclaim multiplet-console\n",
                "daemon-reload\n",
                "stop multiplet-console multiplet-memreclaim multiplet-host\n",
                "stop nfs-ganesha.service nfs-ganesha-lock.service\n",
                "start {}\n",
                "start multiplet-host multiplet-memreclaim multiplet-console\n",
                "daemon-reload\n",
                "restart multiplet-host\n"
            ), mount, mount)
        );
        Ok(())
    }

    #[test]
    fn wait_healthz_checks_http_200_and_rejects_unhealthy_responses() {
        let ok_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = ok_listener.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        assert!(wait_healthz(ok_port, Duration::from_secs(2)).is_ok());
        server.join().unwrap();

        let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        let bad_server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = bad_listener.accept() {
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
            }
        });
        assert!(wait_healthz(bad_port, Duration::ZERO).is_err());
        bad_server.join().unwrap();
    }

    #[test]
    fn drained_restart_services_settles_and_checks_socket_and_healthz() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("host");
        let control = tmp.path().join("control");
        fs::create_dir_all(&host).unwrap();
        fs::create_dir_all(&control).unwrap();

        let systemctl = Path::new("/bin/true");

        let health_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = health_listener.local_addr().unwrap().port();
        let health_done = std::sync::Arc::new(AtomicBool::new(false));
        let done_flag = health_done.clone();
        health_listener.set_nonblocking(true).unwrap();
        let health_thread = std::thread::spawn(move || {
            while !done_flag.load(Ordering::Relaxed) {
                if let Ok((mut s, _)) = health_listener.accept() {
                    let mut buf = [0u8; 256];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                } else {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let config: PlatformConfig = serde_json::from_value(serde_json::json!({
            "service": { "user": "multiplet", "port": port },
            "controlRoot": control,
            "hostRoot": host,
            "release": { "restartSettleSecs": 1, "hostSocketWaitSecs": 0 }
        }))
        .unwrap();

        // A missing host socket fails after the settle window.
        let began = Instant::now();
        let missing_sock = start_and_check_services("start", &config, systemctl).unwrap_err();
        let elapsed = began.elapsed();
        assert!(missing_sock.to_string().starts_with("host socket "), "{missing_sock}");
        assert!(
            elapsed >= Duration::from_millis(900),
            "drained path must honor restart_settle_secs, elapsed={elapsed:?}"
        );

        // With the socket bound, all readiness checks pass after settling.
        let _sock = UnixListener::bind(host.join("control.sock")).unwrap();
        let began = Instant::now();
        start_and_check_services("start", &config, systemctl).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(900));

        health_done.store(true, Ordering::Relaxed);
        health_thread.join().unwrap();
    }
}

