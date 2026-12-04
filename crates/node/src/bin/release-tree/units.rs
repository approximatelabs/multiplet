//! Render and atomically install node systemd units, slice weights, workspace mounts, and needrestart policy.
use super::{
    config::{write_atomic, PlatformConfig, ReleaseTunables, Result},
    inventory::SERVICES,
};
use multiplet_disk::disk_quota;
use network::egress::PROXY_USER;
use nix::unistd::{Uid, User};
use serde_json::Value;
use std::{
    env, fs, io,
    os::unix::fs::{chown, symlink, DirBuilderExt, FileTypeExt, MetadataExt},
    os::unix::net::UnixStream,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

pub const SYSTEMD_DIR: &str = "/etc/systemd/system";
pub const NEEDRESTART_POLICY: &str = "/etc/needrestart/conf.d/99-multiplet-critical-services.conf";
pub const SLICE_UNIT: &str = "multiplet.slice";
const SLICES: [&str; 2] = ["system.slice", "user.slice"];
const CPU_DROP_IN: &str = "50-multiplet.conf";
const GANESHA: [&str; 2] = ["nfs-ganesha.service", "nfs-ganesha-lock.service"];
const HELP: &str = "Install the node's systemd services.\nUsage: release-tree install-services [--platform PATH] [--user NAME] [--port N] [--restart-policy-only | --initialize]";

/// Quote a single argument for systemd `ExecStart=` / path directives per `systemd.syntax(7)`.
pub fn systemd_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

pub struct RenderedUnits {
    /// Ordered in `SERVICES` startup dependency order: `(unit_name, unit_body)`.
    pub entries: Vec<(&'static str, String)>,
}

pub struct SlicePolicy {
    pub slice_body: String,
    pub cpu_weights: [Option<u64>; 2],
}

pub struct InstallServicesOpts {
    pub platform: PathBuf,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub policy_only: bool,
    pub initialize: bool,
}

impl InstallServicesOpts {
    pub fn parse(args: &[String]) -> Result<Option<Self>> {
        let mut opts = Self {
            platform: PathBuf::from("/data/multiplet/platform.json"),
            user: None,
            port: None,
            policy_only: false,
            initialize: false,
        };
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let mut val = || {
                inline
                    .or_else(|| it.next().map(String::as_str))
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
            match flag {
                "--help" | "-h" if inline.is_none() => {
                    println!("{HELP}");
                    return Ok(None);
                }
                "--platform" => opts.platform = PathBuf::from(val()?),
                "--user" => opts.user = Some(val()?.to_owned()),
                "--port" => opts.port = Some(val()?.parse::<u16>()?),
                "--initialize" if inline.is_none() => opts.initialize = true,
                "--restart-policy-only" if inline.is_none() => opts.policy_only = true,
                _ => return Err(format!("unknown option {arg}\n{HELP}").into()),
            }
        }
        if opts.initialize && opts.policy_only {
            return Err("--initialize requires a full service installation".into());
        }
        Ok(Some(opts))
    }
}

/// Saved copies of installed systemd/needrestart files for rollback recovery.
pub struct UnitSnapshot {
    files: Vec<(PathBuf, UnitFile)>,
}

enum UnitFile {
    Missing,
    Regular(Vec<u8>, u32),
    Symlink(PathBuf),
}

impl UnitFile {
    fn read(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() => Ok(Self::Symlink(fs::read_link(path)?)),
            Ok(meta) if meta.is_file() => Ok(Self::Regular(fs::read(path)?, meta.mode() & 0o777)),
            Ok(_) => Err(format!("{} is neither a unit file nor a symlink", path.display()).into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(e) => Err(e.into()),
        }
    }

    fn restore(&self, path: &Path) -> Result<()> {
        match self {
            Self::Missing => remove_unit_file(path),
            Self::Regular(bytes, mode) => write_atomic(path, bytes, *mode),
            Self::Symlink(target) => {
                let scratch = tempfile::tempdir_in(path.parent().unwrap())?;
                let link = scratch.path().join("link");
                symlink(target, &link)?;
                fs::rename(link, path)?;
                Ok(())
            }
        }
    }
}

fn remove_unit_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

impl UnitSnapshot {
    pub fn restore(&self, systemctl: &Path) -> Result<()> {
        let mut errors = Vec::new();
        for (path, file) in &self.files {
            if let Err(e) = file.restore(path) {
                errors.push(format!("{}: {e}", path.display()));
            }
        }
        if let Err(e) = reload_units(systemctl) {
            errors.push(format!("daemon-reload: {e}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; ").into())
        }
    }
}

pub fn run_checked(cmd: &mut Command) -> Result<()> {
    use io::Write;
    let output = cmd.output()?;
    let mut err = io::stderr().lock();
    err.write_all(&output.stdout)?;
    err.write_all(&output.stderr)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("{cmd:?} exited with {}", output.status).into())
    }
}

pub fn stable_app(app: &Path) -> PathBuf {
    if app
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "releases")
    {
        app.parent().unwrap().parent().unwrap().join("app")
    } else {
        app.to_owned()
    }
}

fn resolve_owner(config: &PlatformConfig, explicit: Option<&str>) -> Result<String> {
    if let Some(user) = explicit
        .filter(|s| !s.is_empty())
        .or_else(|| config.service.user.as_deref().filter(|s| !s.is_empty()))
    {
        return Ok(user.to_owned());
    }
    match fs::metadata(&config.control_root) {
        Ok(meta) => {
            return Ok(User::from_uid(Uid::from_raw(meta.uid()))?
                .ok_or_else(|| format!("unknown state owner {}", meta.uid()))?
                .name);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    env::var("SUDO_USER")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "set service.user in the platform config (or pass --user)".into())
}

pub fn resolve_settings(
    config: &PlatformConfig,
    explicit_user: Option<&str>,
    explicit_port: Option<u16>,
) -> Result<(String, u16)> {
    if config.service.bind.is_some() {
        return Err("service.bind is gone: the node serves no inbound port (it dials in to its control plane: multiplet node join). Remove service.bind from the platform config.".into());
    }
    let user = resolve_owner(config, explicit_user)?;
    let port = explicit_port
        .filter(|&p| p != 0)
        .or(config.service.port)
        .unwrap_or(config.release.default_console_port);
    Ok((user, port))
}

fn parse_cpu_weights(
    overrides: Option<&Value>,
    tunables: &ReleaseTunables,
) -> Result<[Option<u64>; 2]> {
    let mut values = [Some(tunables.default_system_cpu_weight), None];
    let Some(overrides) = overrides else {
        return Ok(values);
    };
    let choices = overrides
        .as_object()
        .filter(|o| o.keys().all(|k| SLICES.contains(&k.as_str())))
        .ok_or(
            "hostCpuWeights maps ['system.slice', 'user.slice'] to a CPUWeight (1..10000) or null",
        )?;
    for (slot, name) in values.iter_mut().zip(SLICES) {
        if let Some(weight) = choices.get(name) {
            *slot = match weight {
                Value::Null => None,
                v => Some(
                    v.as_u64()
                        .filter(|n| (1..=10000).contains(n))
                        .ok_or_else(|| {
                            format!(
                                "hostCpuWeights.{name} must be a CPUWeight 1..10000 or null, not {v}"
                            )
                        })?,
                ),
            };
        }
    }
    Ok(values)
}

pub fn render_slice(config: &PlatformConfig, raw: &Value) -> Result<SlicePolicy> {
    let cpu_weights = parse_cpu_weights(config.host_cpu_weights.as_ref(), &config.release)?;
    // The host reserve is a store key: the node's store with what this file would still
    // import (the store wins), not this process's defaults. Read only: the renderer is root.
    let effective = multiplet_config::store::Store::of_node(&config.control_root).effective(raw)?;
    let memory_max = multiplet_config::with(effective, || {
        resources::vms::cgroups::budget_mib(&resources::vms::Platform::parse(raw)?)
    })?
    .map(|n| format!("{n}M"));
    let limit = memory_max
        .as_ref()
        .map(|limit| format!("MemoryMax={limit}\n"))
        .unwrap_or_default();
    let slice_body = format!(include_str!("../service-units/multiplet.slice.in"), limit = limit);
    Ok(SlicePolicy {
        slice_body,
        cpu_weights,
    })
}

pub fn render_units(
    config: &PlatformConfig,
    raw: &Value,
    app: &Path,
    platform: &Path,
    user: &str,
    port: u16,
    link_key: &Path,
    access_file: &Path,
) -> Result<RenderedUnits> {
    let app_str = app.to_string_lossy();
    let state_str = config.control_root.to_string_lossy();
    let platform_str = platform.to_string_lossy();
    let projects = config.control_root.join("projects");
    let projects_str = projects.to_string_lossy();
    let socket = config.host_root.join("control.sock");
    let socket_str = socket.to_string_lossy();

    let q_app = systemd_quote(&app_str);
    let q_state = systemd_quote(&state_str);
    let q_platform = systemd_quote(&platform_str);
    let q_projects = systemd_quote(&projects_str);

    let host_command = format!(
        "{} {} {}",
        systemd_quote(&format!("{app_str}/bin/multiplet-host")),
        q_platform,
        systemd_quote(&socket_str)
    );
    let reclaim_command = format!(
        "{} {}",
        systemd_quote(&format!("{app_str}/bin/memreclaim")),
        q_platform
    );
    let console_command = format!(
        "{} --state {} serve 127.0.0.1 {port}",
        systemd_quote(&format!("{app_str}/bin/multiplet-node")),
        q_state
    );

    let affinity = if config
        .resource_contract
        .as_ref()
        .is_some_and(|v| !v.is_null() && v != &serde_json::json!({}))
    {
        let profile = resources::model::Profile::from_config(raw)?;
        format!(
            "AllowedCPUs={}\n",
            profile
                .control_cpus
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        String::new()
    };

    let mut credential = String::new();
    for (name, path) in [
        (nodecore::dialin::CREDENTIAL, link_key),
        (nodecore::dialin::ACCESS_CREDENTIAL, access_file),
    ] {
        if path.exists() {
            credential.push_str(&format!("LoadCredential={name}:{}\n", path.display()));
        }
    }

    let mut protect_home = "yes";
    for path in [app, &config.control_root, platform] {
        let resolved = driver::system::resolve(path)?;
        if ["/home", "/root", "/run/user"]
            .iter()
            .any(|home| resolved.starts_with(home))
        {
            protect_home = "read-only";
        }
    }

    // Rendered in SERVICES startup dependency order!
    // WorkingDirectory= is never unquoted by systemd, so pass raw `app_str`.
    // RequiresMountsFor=, ReadWritePaths=, and ExecStart= unquote per systemd.syntax(7).
    let entries = vec![
        (
            "multiplet-host",
            format!(
                include_str!("../service-units/multiplet-host.service.in"),
                app = q_app,
                workdir = app_str,
                platform = q_platform,
                projects = q_projects,
                host_command = host_command
            ),
        ),
        (
            "multiplet-memreclaim",
            format!(
                include_str!("../service-units/multiplet-memreclaim.service.in"),
                affinity = affinity,
                reclaim_workdir = app_str,
                reclaim_command = reclaim_command
            ),
        ),
        (
            "multiplet-console",
            format!(
                include_str!("../service-units/multiplet-console.service.in"),
                workdir = app_str,
                user = user,
                state = q_state,
                projects = q_projects,
                affinity = affinity,
                credential = credential,
                console_command = console_command,
                protect_home = protect_home
            ),
        ),
    ];
    Ok(RenderedUnits { entries })
}

/// Check whether the currently installed systemd units, slice, and needrestart policy
/// already match what `target` would write for this node.
pub fn installed_matches_target(
    target: &Path,
    platform: &Path,
    config: &PlatformConfig,
    raw: &Value,
    systemd_dir: &Path,
    policy_path: &Path,
) -> Result<bool> {
    let stable = stable_app(target);
    let (user, port) = resolve_settings(config, None, None)?;
    let rendered = render_units(
        config,
        raw,
        &stable,
        platform,
        &user,
        port,
        Path::new(nodecore::dialin::DEFAULT_KEY),
        Path::new(nodecore::dialin::ACCESS_FILE),
    )?;
    let slice = render_slice(config, raw)?;
    let expected_policy = fs::read(target.join("ops/needrestart.conf"))?;
    if fs::read(policy_path).ok().as_deref() != Some(expected_policy.as_slice()) {
        return Ok(false);
    }
    if fs::read_to_string(systemd_dir.join(SLICE_UNIT)).ok().as_deref()
        != Some(slice.slice_body.as_str())
    {
        return Ok(false);
    }
    for (name, body) in &rendered.entries {
        let on_disk = fs::read_to_string(systemd_dir.join(format!("{name}.service"))).ok();
        if on_disk.as_deref() != Some(body.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn operator_weight(slice: &str, systemd: &Path, controls: &[&Path]) -> Result<Option<PathBuf>> {
    for &root in controls.iter().chain(std::iter::once(&systemd)) {
        let entries = match fs::read_dir(root.join(format!("{slice}.d"))) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let mut files = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "conf")
                && !(root == systemd && path.file_name().is_some_and(|x| x == CPU_DROP_IN))
            {
                files.push(path);
            }
        }
        files.sort();
        for path in files {
            if fs::read_to_string(&path)?
                .lines()
                .any(|l| l.split('=').next().unwrap_or("").trim() == "CPUWeight")
            {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

pub fn install_cpu_weights(
    weights: [Option<u64>; 2],
    systemd: &Path,
    controls: &[&Path],
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    for (name, weight) in SLICES.into_iter().zip(weights) {
        let operator = operator_weight(name, systemd, controls)?;
        let directory = systemd.join(format!("{name}.d"));
        let ours = directory.join(CPU_DROP_IN);
        if matches!(fs::symlink_metadata(&ours), Ok(m) if m.is_symlink()) {
            notes.push(format!("{name}: left to the operator's {}", ours.display()));
            continue;
        }
        if let Some(weight) = weight {
            if name == "user.slice" && weight < 100 {
                notes.push(format!(
                    "{name}: not lowered to CPUWeight={weight} (the installer never lowers user sessions)"
                ));
            } else if let Some(path) = operator {
                notes.push(format!("{name}: left to the operator's {}", path.display()));
            } else {
                write_atomic(&ours, format!("[Slice]\nCPUWeight={weight}\n").as_bytes(), 0o644)?;
                notes.push(format!("{name}: CPUWeight={weight}"));
                continue;
            }
        }
        remove_unit_file(&ours)?;
    }
    Ok(notes)
}

fn mount_problem(projects: &Path, mountinfo: &Path) -> Result<Option<String>> {
    let mount = disk_quota::mount_of(projects, mountinfo)?;
    if mount.mount != fs::canonicalize(projects)? {
        return Ok(Some(format!(
            "{} is not a mount of its own (it is on {})",
            projects.display(),
            mount.mount.display()
        )));
    }
    let missing: Vec<_> = ["nodev", "nosuid"]
        .into_iter()
        .filter(|flag| !mount.vfs_options.contains(*flag))
        .collect();
    Ok((!missing.is_empty()).then(|| {
        format!(
            "{} is mounted without {}",
            projects.display(),
            missing.join(",")
        )
    }))
}

pub fn render_projects_mount(projects: &Path) -> String {
    format!(
        include_str!("../service-units/projects.mount.in"),
        projects = projects.display()
    )
}

fn projects_mount_unit(projects: &Path) -> Result<String> {
    let escaped = Command::new("systemd-escape")
        .args(["--path", "--suffix=mount"])
        .arg(projects)
        .output()?;
    if !escaped.status.success() {
        return Err(String::from_utf8_lossy(&escaped.stderr).trim().to_owned().into());
    }
    Ok(std::str::from_utf8(&escaped.stdout)?.trim().to_owned())
}

fn ensure_projects_dir(projects: &Path, user: &str) -> Result<()> {
    if !projects.is_dir() {
        let owner = User::from_name(user)?.ok_or_else(|| format!("unknown service user {user}"))?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(projects)?;
        chown(projects, Some(owner.uid.as_raw()), Some(owner.gid.as_raw()))?;
    }
    Ok(())
}

fn start_projects_mount(
    projects: &Path,
    name: &str,
    systemctl: &Path,
    mountinfo: &Path,
) -> Result<()> {
    run_checked(Command::new(systemctl).args(["start", name]))?;
    if mount_problem(projects, mountinfo)?.is_some() {
        run_checked(
            Command::new("mount")
                .args(["-o", "remount,bind,nosuid,nodev"])
                .arg(projects),
        )?;
    }
    if let Some(reason) = mount_problem(projects, mountinfo)? {
        return Err(format!("the fleet workspaces' mount {name}: {reason}").into());
    }
    Ok(())
}

fn ensure_proxy_account(exists: bool, mut run: impl FnMut(&mut Command) -> Result<()>) -> Result<()> {
    if !exists {
        run(Command::new("useradd").args([
            "--system",
            "--user-group",
            "--no-create-home",
            "--home-dir",
            "/nonexistent",
            "--shell",
            "/usr/sbin/nologin",
            PROXY_USER,
        ]))?;
        eprintln!("egress proxy account: created {PROXY_USER}");
    }
    Ok(())
}

pub fn prepare_proxy_account() -> Result<()> {
    ensure_proxy_account(User::from_name(PROXY_USER)?.is_some(), run_checked)
}

pub fn wait_socket(socket: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(socket) {
            Ok(_) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                if fs::metadata(socket).is_ok_and(|m| !m.file_type().is_socket()) {
                    return Err(format!("{} is not a host socket", socket.display()).into());
                }
            }
            Err(e) => return Err(e.into()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "host socket {} did not become ready within {timeout:?}",
                socket.display()
            )
            .into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn initialize_controller(
    app: &Path,
    platform: &Path,
    config: &PlatformConfig,
    user: &str,
    systemctl: &Path,
    mut run: impl FnMut(&mut Command) -> Result<()>,
) -> Result<()> {
    let socket = config.host_root.join("control.sock");
    run(Command::new(systemctl).args(["start", "multiplet-host"]))?;
    wait_socket(&socket, Duration::from_secs(config.release.host_socket_wait_secs))?;
    run(Command::new("sudo")
        .args(["-n", "-u", user, "--"])
        .arg(app.join("bin/multiplet-node"))
        .arg("--state")
        .arg(&config.control_root)
        .args(["init", "--platform"])
        .arg(platform)
        .arg("--if-needed"))?;
    Ok(())
}

pub fn reload_units(systemctl: &Path) -> Result<()> {
    run_checked(
        Command::new(systemctl)
            .arg("daemon-reload")
            .process_group(0),
    )
}

pub struct UnitPaths<'a> {
    pub(super) systemd: &'a Path,
    pub(super) policy: &'a Path,
    pub(super) system_control: &'a Path,
    pub(super) runtime_control: &'a Path,
}

impl<'a> UnitPaths<'a> {
    pub fn system(policy: &'a Path) -> Self {
        Self {
            systemd: Path::new(SYSTEMD_DIR),
            policy,
            system_control: Path::new("/etc/systemd/system.control"),
            runtime_control: Path::new("/run/systemd/system.control"),
        }
    }

    fn runtime_memory_max(&self) -> PathBuf {
        self.runtime_control
            .join("multiplet.slice.d/50-MemoryMax.conf")
    }

    fn clear_duplicate_memory_max(&self) -> Result<()> {
        // Older installers copied the slice limit into a higher-priority runtime
        // drop-in. Retire that duplicate so the new slice file controls the limit.
        let path = self.runtime_memory_max();
        let UnitFile::Regular(drop_in, _) = UnitFile::read(&path)? else {
            return Ok(());
        };
        let UnitFile::Regular(slice, _) = UnitFile::read(&self.systemd.join(SLICE_UNIT))? else {
            return Ok(());
        };
        let old_limit = std::str::from_utf8(&slice)?
            .lines()
            .find_map(|line| line.strip_prefix("MemoryMax="))
            .and_then(|value| value.strip_suffix('M'))
            .and_then(|value| value.parse::<u64>().ok())
            .and_then(|mib| mib.checked_mul(1024 * 1024));
        if let Some(bytes) = old_limit {
            let setting = format!("MemoryMax={bytes}");
            if std::str::from_utf8(&drop_in)?
                .lines()
                .any(|line| line == setting)
            {
                remove_unit_file(&path)?;
            }
        }
        Ok(())
    }
}

pub struct ServiceUnits {
    user: String,
    port: u16,
    rendered: RenderedUnits,
    slice: SlicePolicy,
    policy: Vec<u8>,
    projects: PathBuf,
    mount_unit: String,
}

impl ServiceUnits {
    pub fn render(
        release: &Path,
        platform: &Path,
        config: &PlatformConfig,
        raw: &Value,
        (user, port): (String, u16),
    ) -> Result<Self> {
        let rendered = render_units(
            config,
            raw,
            &stable_app(release),
            platform,
            &user,
            port,
            Path::new(nodecore::dialin::DEFAULT_KEY),
            Path::new(nodecore::dialin::ACCESS_FILE),
        )?;
        let projects = config.control_root.join("projects");
        let mount_unit = projects_mount_unit(&projects)?;
        Ok(Self {
            user,
            port,
            rendered,
            slice: render_slice(config, raw)?,
            policy: fs::read(release.join("ops/needrestart.conf"))?,
            projects,
            mount_unit,
        })
    }

    pub fn snapshot(&self, paths: &UnitPaths<'_>) -> Result<UnitSnapshot> {
        let systemd = paths.systemd;
        let mut files = vec![
            paths.policy.to_path_buf(),
            systemd.join(SLICE_UNIT),
            paths.runtime_memory_max(),
            systemd.join(&self.mount_unit),
            systemd.join("local-fs.target.wants").join(&self.mount_unit),
        ];
        for slice in SLICES {
            files.push(systemd.join(format!("{slice}.d")).join(CPU_DROP_IN));
        }
        for name in GANESHA {
            files.push(systemd.join(name));
        }
        for unit in SERVICES.iter().map(|s| s.unit) {
            let name = format!("{unit}.service");
            files.push(systemd.join(&name));
            files.push(systemd.join("multi-user.target.wants").join(name));
        }
        let files = files
            .into_iter()
            .map(|path| {
                let file = UnitFile::read(&path)?;
                Ok((path, file))
            })
            .collect::<Result<_>>()?;
        Ok(UnitSnapshot { files })
    }

    pub fn stage(&self, paths: &UnitPaths<'_>, systemctl: &Path) -> Result<()> {
        ensure_projects_dir(&self.projects, &self.user)?;
        paths.clear_duplicate_memory_max()?;
        let systemd = paths.systemd;
        write_atomic(paths.policy, &self.policy, 0o644)?;
        eprintln!(
            "installing {} units in {SLICE_UNIT}: user={} console=127.0.0.1:{}",
            self.rendered.entries.len(),
            self.user,
            self.port
        );
        write_atomic(
            &systemd.join(SLICE_UNIT),
            self.slice.slice_body.as_bytes(),
            0o644,
        )?;
        for (name, body) in &self.rendered.entries {
            write_atomic(
                &systemd.join(format!("{name}.service")),
                body.as_bytes(),
                0o644,
            )?;
        }
        let controls = [paths.system_control, paths.runtime_control];
        for note in install_cpu_weights(self.slice.cpu_weights, systemd, &controls)? {
            eprintln!("host CPU weight: {note}");
        }
        write_atomic(
            &systemd.join(&self.mount_unit),
            render_projects_mount(&self.projects).as_bytes(),
            0o644,
        )?;
        let _ = Command::new(systemctl)
            .args(["--no-reload", "mask"])
            .args(GANESHA)
            .output();
        run_checked(
            Command::new(systemctl)
                .args(["--no-reload", "enable", &self.mount_unit])
                .args(SERVICES.iter().map(|svc| svc.unit)),
        )
    }

    pub fn start_dependencies(&self, paths: &UnitPaths<'_>, systemctl: &Path) -> Result<()> {
        self.start_dependencies_with(paths, systemctl, Path::new(disk_quota::MOUNTINFO))
    }

    pub fn start_dependencies_with(
        &self,
        paths: &UnitPaths<'_>,
        systemctl: &Path,
        mountinfo: &Path,
    ) -> Result<()> {
        let masked: Vec<_> = GANESHA
            .into_iter()
            .filter(|name| {
                fs::read_link(paths.systemd.join(name))
                    .is_ok_and(|target| target == Path::new("/dev/null"))
            })
            .collect();
        if !masked.is_empty() {
            let _ = Command::new(systemctl).arg("stop").args(masked).output();
        }
        start_projects_mount(&self.projects, &self.mount_unit, systemctl, mountinfo)?;
        eprintln!("fleet workspaces: {} (nosuid,nodev)", self.mount_unit);
        Ok(())
    }
}

pub fn stop_services(systemctl: &Path) -> Result<()> {
    run_checked(
        Command::new(systemctl)
            .arg("stop")
            .args(SERVICES.iter().rev().map(|s| s.unit))
            .process_group(0),
    )
}

pub fn start_services(systemctl: &Path) -> Result<()> {
    run_checked(
        Command::new(systemctl)
            .arg("start")
            .args(SERVICES.iter().map(|s| s.unit)),
    )
}

pub fn install_services(app: &Path, opts: InstallServicesOpts, policy_path: &Path) -> Result<()> {
    if opts.policy_only {
        let policy = fs::read(app.join("ops/needrestart.conf"))?;
        write_atomic(policy_path, &policy, 0o644)?;
        println!("{}", policy_path.display());
        return Ok(());
    }
    let (config, raw, _) = PlatformConfig::load(&opts.platform)?;
    let bootstrap_owner = if opts.initialize
        && config.service.user.as_deref().unwrap_or("").is_empty()
        && !config.control_root.join("control.sqlite").try_exists()?
    {
        env::var("SUDO_USER").ok()
    } else {
        None
    };
    let settings = resolve_settings(
        &config,
        opts.user.as_deref().or(bootstrap_owner.as_deref()),
        opts.port,
    )?;
    let stable = stable_app(app);
    let units = ServiceUnits::render(app, &opts.platform, &config, &raw, settings)?;
    let user = &units.user;

    if opts.initialize {
        if config.control_root.try_exists()? {
            if !config.control_root.is_dir() {
                return Err(format!("{} is not a directory", config.control_root.display()).into());
            }
            let owner =
                User::from_name(user)?.ok_or_else(|| format!("unknown service user {user}"))?;
            chown(&config.control_root, Some(owner.uid.as_raw()), None)?;
        } else {
            run_checked(
                Command::new("install")
                    .args(["-d", "-o", user, "--"])
                    .arg(&config.control_root),
            )?;
        }
    }

    let systemctl = Path::new("systemctl");
    let paths = UnitPaths::system(policy_path);
    prepare_proxy_account()?;
    units.stage(&paths, systemctl)?;
    reload_units(systemctl)?;
    stop_services(systemctl)?;
    units.start_dependencies(&paths, systemctl)?;
    if opts.initialize {
        initialize_controller(
            &stable,
            &opts.platform,
            &config,
            user,
            systemctl,
            run_checked,
        )?;
    }
    start_services(systemctl)?;

    if opts.initialize {
        for svc in SERVICES {
            run_checked(Command::new(systemctl).args(["is-active", svc.unit]))?;
        }
        let program = stable.join("bin/multiplet-node");
        eprintln!(
            "Installed. To open admission: {} --state {} hold off",
            program.display(),
            config.control_root.display()
        );
        eprintln!(
            "Join with a control-plane token on stdin: sudo {} --state {} join https://CONTROL -",
            program.display(),
            config.control_root.display()
        );
        eprintln!(
            "Then reload the service key: sudo {}/bin/release-tree install-services --platform {}",
            stable.display(),
            opts.platform.display()
        );
        eprintln!(
            "Local operator CLI: multiplet node --url http://127.0.0.1:{} --token-file {}/admin.token",
            units.port,
            config.control_root.display()
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/support/service_installer.rs"]
mod tests;
