//! Host preflight checks against the typed platform configuration before changing host state.
use super::config::{JailIdsConfig, PlatformConfig, Result};
use multiplet_disk::disk_quota;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    env, fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

const TOOLS: &[(&str, &[&str])] = &[
    ("iproute2", &["ip", "tc"]),
    ("iptables", &["iptables", "ip6tables"]),
    ("conntrack", &["conntrack"]),
    ("systemd", &["systemd-cat"]),
    ("openssh-client", &["ssh", "ssh-keygen"]),
    ("rsync", &["rsync"]),
    ("e2fsprogs", &["mkfs.ext4", "e2fsck", "resize2fs", "debugfs"]),
    ("numactl", &["numactl"]),
    ("xfsprogs", &["mkfs.xfs", "xfs_io", "xfs_quota"]),
    ("util-linux", &["nsenter", "losetup", "mount", "umount", "setpriv"]),
    ("libc-bin", &["ldd"]),
];

#[derive(Debug, Clone, Serialize)]
pub struct PreflightReport {
    pub warnings: Vec<String>,
}

fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn on_path(tool: &str) -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).any(|dir| {
        fs::metadata(dir.join(tool))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn children(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
}

fn wildcard_listeners(table: &str) -> BTreeSet<&str> {
    const TCP_LISTEN: &str = "0A";
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (addr, port) = fields.nth(1)?.split_once(':')?;
            let tcp_state = fields.nth(1)?;
            (port == "0801" && tcp_state == TCP_LISTEN && addr.bytes().all(|b| b == b'0'))
                .then(|| fields.nth(5))
                .flatten()
        })
        .collect()
}

fn nfs_problems(
    proc: &Path,
    lib: &Path,
    version: &str,
    kernel_enabled: bool,
    errors: &mut Vec<String>,
) {
    let upstream = version
        .split('-')
        .next()
        .unwrap_or("")
        .rsplit(':')
        .next()
        .unwrap_or("");
    let required = multiplet_disk::exports::nfs::VERSION;
    let install = "sudo apt-get install --no-install-recommends nfs-ganesha nfs-ganesha-vfs";
    if upstream != required && !upstream.starts_with(&format!("{required}.")) {
        errors.push(format!(
            "nfs-ganesha {}: each fleet needs NFS-Ganesha {required}: {install}",
            if version.is_empty() { "missing" } else { version }
        ));
    } else if !children(lib).any(|dir| dir.join("ganesha/libfsalvfs.so").is_file()) {
        errors.push(format!("nfs-ganesha has no VFS backend: {install}"));
    }
    let tables =
        ["net/tcp", "net/tcp6"].map(|p| fs::read_to_string(proc.join(p)).unwrap_or_default());
    let inodes: BTreeSet<_> = tables
        .iter()
        .flat_map(|table| wildcard_listeners(table))
        .collect();
    let sockets: BTreeSet<_> = inodes
        .iter()
        .map(|i| PathBuf::from(format!("socket:[{i}]")))
        .collect();
    let mut unowned = sockets.clone();
    if !unowned.is_empty() {
        for pid in children(proc)
            .filter(|p| p.file_name().unwrap().as_encoded_bytes().iter().all(u8::is_ascii_digit))
        {
            for fd in children(&pid.join("fd")) {
                if let Ok(link) = fd.read_link() {
                    unowned.remove(&link);
                }
            }
            if unowned.is_empty() {
                break;
            }
        }
    }
    if !unowned.is_empty() {
        errors.push("kernel NFS is listening on *:2049. Never stop it on a host that served clients this boot. Run sudo systemctl disable nfs-server.service (this does not stop it), then reboot".into());
    } else if kernel_enabled {
        errors.push(
            "nfs-server.service would take port 2049 at next boot: sudo systemctl disable nfs-server.service"
                .into(),
        );
    }
    if unowned.len() < sockets.len() {
        errors.push("a process is listening on *:2049: check the whole-host Ganesha and run sudo systemctl mask --now nfs-ganesha.service".into());
    }
}

fn loop_problem(control: &Path, help: &str) -> Option<String> {
    let issue = if !control.exists() {
        format!("{} is missing", control.display())
    } else {
        format!(
            "losetup has no {}",
            ["--direct-io", "--nooverlap"]
                .into_iter()
                .find(|flag| !help.contains(flag))?
        )
    };
    Some(format!(
        "{issue}: fleet NFS exports require loop devices with direct I/O; modprobe loop and install util-linux 2.30 or later"
    ))
}

fn existing(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    for parent in absolute.ancestors() {
        if parent.try_exists()? {
            return Ok(parent.canonicalize()?);
        }
    }
    Err(format!("no existing directory holds {}", path.display()).into())
}

fn check_storage(config: &PlatformConfig, errors: &mut Vec<String>) -> Result<()> {
    for (key, path, builder) in [
        ("firecracker", config.firecracker.as_deref(), "fetch"),
        ("jailer", config.jailer.as_deref(), "fetch"),
        ("kernel", config.kernel.as_deref(), "fetch"),
        ("goldenImage", config.golden_image.as_deref(), "build-golden"),
    ] {
        if !path.is_some_and(Path::is_file) {
            let shown = path.map(|p| p.display().to_string()).unwrap_or_default();
            errors.push(format!(
                "platform {key} {shown:?} is missing: build it with images/{builder}.sh"
            ));
        }
    }
    let control = existing(&config.control_root)?;
    let host = existing(&config.host_root)?;
    let device = control.metadata()?.dev();
    let mut dirs = vec![host];
    if let Some(golden) = config.golden_image.as_deref().and_then(Path::parent) {
        dirs.push(existing(golden)?);
    }
    for dir in dirs {
        if dir.metadata()?.dev() != device {
            errors.push(format!(
                "{} and {} are on different filesystems: controlRoot, hostRoot and goldenImage must share a reflink-capable filesystem",
                control.display(),
                dir.display()
            ));
            break;
        }
    }
    let scratch = tempfile::Builder::new()
        .prefix(".multiplet-preflight-")
        .tempdir_in(&control)?;
    let source = scratch.path().join("source");
    fs::File::create(&source)?.write_all(b"multiplet")?;
    if !Command::new("cp")
        .arg("--reflink=always")
        .arg(&source)
        .arg(scratch.path().join("copy"))
        .output()?
        .status
        .success()
    {
        errors.push(format!(
            "{} cannot make reflink copies: VM disks need XFS (mkfs.xfs -m reflink=1 and mount with prjquota)",
            control.display()
        ));
    }
    let table = Path::new(disk_quota::MOUNTINFO);
    if let Some(problem) = disk_quota::quota_problem(&control, table)? {
        errors.push(problem);
    }
    if disk_quota::mount_of(&control, table)?
        .vfs_options
        .contains("nodev")
    {
        errors.push(format!(
            "{} is mounted nodev: remove nodev so the jailer can create /dev/kvm and /dev/net/tun",
            control.display()
        ));
    }
    Ok(())
}

fn check_jail_ids(
    cfg: Option<&JailIdsConfig>,
    etc: &Path,
    errors: &mut Vec<String>,
) -> Result<()> {
    let base = cfg.and_then(|j| j.base).unwrap_or(resources::vms::jail::ID_BASE as u64);
    let count = cfg.and_then(|j| j.count).unwrap_or(resources::vms::jail::ID_COUNT as u64);
    let end = base.checked_add(count).ok_or("jail id range overflows")?;
    for file in ["passwd", "group", "subuid", "subgid"] {
        let path = etc.join(file);
        let contents = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for line in contents.lines() {
            let fields: Vec<_> = line.split(':').collect();
            if fields.len() < 3 {
                continue;
            }
            let spans = if file.starts_with("sub") {
                fields[1].parse::<u64>().ok().zip(fields[2].parse::<u64>().ok())
            } else {
                fields[2].parse::<u64>().ok().map(|v| (v, 1))
            };
            if let Some((start, size)) =
                spans.filter(|&(start, size)| start < end && base < start.saturating_add(size))
            {
                errors.push(format!(
                    "{}: {} ({start}+{size}) overlaps the jail id range [{base}, {end}): set platform jailIds to a free range",
                    path.display(),
                    fields[0]
                ));
            }
        }
    }
    Ok(())
}

pub fn check(path: &Path) -> Result<PreflightReport> {
    if !nix::unistd::Uid::effective().is_root() {
        return Err("host preflight requires root".into());
    }
    let (config, _, bytes) = PlatformConfig::load(path)?;
    let text = std::str::from_utf8(&bytes)?;
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    errors.extend(multiplet_config::from_platform(&serde_json::from_str(text)?).1);
    if let Some(user) = config.service.user.as_deref().filter(|s| !s.is_empty()) {
        if nix::unistd::User::from_name(user)?.is_none() {
            errors.push(format!(
                "the service user {user} does not exist: sudo useradd --system --create-home --shell /usr/sbin/nologin {user}"
            ));
        }
    }
    if fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_err() {
        errors.push(
            "/dev/kvm is inaccessible: enable hardware virtualization and load kvm_intel or kvm_amd"
                .into(),
        );
    }
    let controllers = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    let missing: Vec<_> = ["cpu", "cpuset", "memory", "pids"]
        .into_iter()
        .filter(|c| !controllers.split_whitespace().any(|s| s == *c))
        .collect();
    if !missing.is_empty() {
        errors.push(format!(
            "cgroup v2 lacks {}: boot with the unified hierarchy",
            missing.join(", ")
        ));
    }
    if let Some(version) = output("systemctl", &["--version"])
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u32>().ok())
        .filter(|v| *v < 254)
    {
        errors.push(format!(
            "systemd {version} lacks DelegateSubgroup=: upgrade to systemd 254 or later"
        ));
    }
    let mut needed = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for &(pkg, tools) in TOOLS {
        for tool in tools {
            if !on_path(tool) {
                missing.insert(*tool);
                needed.insert(pkg);
            }
        }
    }
    if !missing.is_empty() {
        errors.push(format!(
            "missing {}: sudo apt-get install {}",
            Vec::from_iter(missing).join(", "),
            Vec::from_iter(needed).join(" ")
        ));
    }
    let ganesha = output("dpkg-query", &["-W", "-f", "${Version}", "nfs-ganesha"]).unwrap_or_default();
    let kernel_enabled =
        output("systemctl", &["is-enabled", "nfs-server.service"]).as_deref() == Some("enabled");
    nfs_problems(
        Path::new("/proc"),
        Path::new("/usr/lib"),
        &ganesha,
        kernel_enabled,
        &mut errors,
    );
    let loop_help = output("losetup", &["--help"]).unwrap_or_default();
    if let Some(issue) = loop_problem(Path::new("/dev/loop-control"), &loop_help) {
        errors.push(issue);
    }
    if !on_path("nft") {
        warnings.push("no nft: per-VM peer policy requires sudo apt-get install nftables".into());
    }
    let absent: Vec<_> = ["sch_ingress", "cls_matchall", "act_mirred", "veth", "tun"]
        .into_iter()
        .filter(|m| !Path::new("/sys/module").join(m).exists() && output("modprobe", &["-n", m]).is_none())
        .collect();
    if !absent.is_empty() {
        errors.push(format!(
            "kernel modules {} unavailable: install linux-modules-extra for the running kernel",
            absent.join(", ")
        ));
    }
    if let Err(e) = check_storage(&config, &mut errors) {
        errors.push(format!("checking host storage: {e}"));
    }
    if let Err(e) = check_jail_ids(config.jail_ids.as_ref(), Path::new("/etc"), &mut errors) {
        errors.push(format!("checking jail ids: {e}"));
    }
    for warning in &warnings {
        eprintln!("preflight: warning: {warning}");
    }
    if !errors.is_empty() {
        for error in &errors {
            eprintln!("preflight: {error}");
        }
        return Err(format!(
            "preflight: {} problem(s) on this host; fix them and run again",
            errors.len()
        )
        .into());
    }
    eprintln!("preflight: ok");
    Ok(PreflightReport { warnings })
}

#[cfg(test)]
#[path = "../../../tests/support/host_preflight.rs"]
mod tests;
