//! Typed platform configuration, release tunables, default sizing, and atomic file writes.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{fchown, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;

#[derive(Debug)]
pub struct ReleaseError(pub String);

pub type Result<T> = std::result::Result<T, ReleaseError>;

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReleaseError {}

impl From<String> for ReleaseError {
    fn from(s: String) -> Self {
        Self(s)
    }
}
impl From<&str> for ReleaseError {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}
impl From<io::Error> for ReleaseError {
    fn from(e: io::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<serde_json::Error> for ReleaseError {
    fn from(e: serde_json::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<std::num::ParseIntError> for ReleaseError {
    fn from(e: std::num::ParseIntError) -> Self {
        Self(e.to_string())
    }
}
impl From<std::str::Utf8Error> for ReleaseError {
    fn from(e: std::str::Utf8Error) -> Self {
        Self(e.to_string())
    }
}
impl From<std::string::FromUtf8Error> for ReleaseError {
    fn from(e: std::string::FromUtf8Error) -> Self {
        Self(e.to_string())
    }
}
impl From<nix::errno::Errno> for ReleaseError {
    fn from(e: nix::errno::Errno) -> Self {
        Self(e.to_string())
    }
}
impl From<resources::Error> for ReleaseError {
    fn from(e: resources::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<resources::vms::Error> for ReleaseError {
    fn from(e: resources::vms::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<multiplet_disk::Error> for ReleaseError {
    fn from(e: multiplet_disk::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<multiplet_spec::Error> for ReleaseError {
    fn from(e: multiplet_spec::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<driver::errors::Error> for ReleaseError {
    fn from(e: driver::errors::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<tempfile::PersistError> for ReleaseError {
    fn from(e: tempfile::PersistError) -> Self {
        Self(e.to_string())
    }
}
impl From<std::time::SystemTimeError> for ReleaseError {
    fn from(e: std::time::SystemTimeError) -> Self {
        Self(e.to_string())
    }
}
impl From<std::path::StripPrefixError> for ReleaseError {
    fn from(e: std::path::StripPrefixError) -> Self {
        Self(e.to_string())
    }
}

/// A validated immutable release directory name (single path component, no leading dot).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReleaseName(String);

impl ReleaseName {
    pub fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty()
            || raw.starts_with('.')
            || Path::new(raw).file_name() != Some(raw.as_ref())
        {
            return Err(format!("invalid release name {raw:?}").into());
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ReleaseName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Release/installer tunables read from `platform.json`'s optional `"release"` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReleaseTunables {
    /// Number of newest releases retained by GC as rollback targets.
    pub keep_releases: usize,
    /// Seconds before an unused partial staging directory is reclaimed by GC.
    pub partial_ttl_secs: u64,
    /// Seconds to wait for multiplet-host's Unix socket during first-install initialization.
    pub host_socket_wait_secs: u64,
    /// Seconds to wait after restarting services before verifying they remain active.
    pub restart_settle_secs: u64,
    /// Default local console HTTP port when `service.port` is unset.
    pub default_console_port: u16,
    /// Default `CPUWeight` applied to `system.slice` when `hostCpuWeights` is unset.
    pub default_system_cpu_weight: u64,
}

impl Default for ReleaseTunables {
    fn default() -> Self {
        Self {
            keep_releases: 3,
            partial_ttl_secs: 3600,
            host_socket_wait_secs: 60,
            restart_settle_secs: 2,
            default_console_port: 8118,
            default_system_cpu_weight: 1000,
        }
    }
}

/// Host sizing defaults for generating an initial `platform.json`.
pub struct DefaultSizing {
    pub min_host_cpus: u64,
    pub min_host_memory_mib: u64,
    pub min_reserve_cpus: u64,
    pub max_reserve_cpus: u64,
    pub min_reserve_memory_mib: u64,
    pub max_reserve_memory_mib: u64,
    pub min_fleet_cpus: u64,
    pub min_fleet_memory_mib: u64,
    pub mib_per_vm_slot: u64,
    pub max_vm_slots: u64,
}

pub const DEFAULT_SIZING: DefaultSizing = DefaultSizing {
    min_host_cpus: 4,
    min_host_memory_mib: 7168,
    min_reserve_cpus: 2,
    max_reserve_cpus: 16,
    min_reserve_memory_mib: 4096,
    max_reserve_memory_mib: 65536,
    min_fleet_cpus: 2,
    min_fleet_memory_mib: 2048,
    mib_per_vm_slot: 512,
    max_vm_slots: 4096,
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceConfig {
    pub user: Option<String>,
    #[serde(default, deserialize_with = "deserialize_port")]
    pub port: Option<u16>,
    pub bind: Option<Value>,
}

fn deserialize_port<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u16>, D::Error> {
    let val: Option<Value> = Option::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("service.port must be a TCP port 1..=65535")),
        Some(Value::String(s)) => s
            .parse::<u16>()
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(_) => Err(serde::de::Error::custom("service.port must be an integer")),
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JailIdsConfig {
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    pub base: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u64")]
    pub count: Option<u64>,
}

fn deserialize_opt_u64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    let val: Option<Value> = Option::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected nonnegative integer")),
        Some(Value::String(s)) => s
            .parse::<u64>()
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(_) => Err(serde::de::Error::custom("expected nonnegative integer")),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformConfig {
    #[serde(default)]
    pub service: ServiceConfig,
    pub control_root: PathBuf,
    pub host_root: PathBuf,
    #[serde(default)]
    pub golden_image: Option<PathBuf>,
    #[serde(default)]
    pub kernel: Option<PathBuf>,
    #[serde(default)]
    pub firecracker: Option<PathBuf>,
    #[serde(default)]
    pub jailer: Option<PathBuf>,
    #[serde(default)]
    pub harness_binary: Option<PathBuf>,
    #[serde(default)]
    pub reserve_host_cpus: u64,
    #[serde(default)]
    pub inference_cpus: Vec<u64>,
    #[serde(default)]
    pub jail_ids: Option<JailIdsConfig>,
    #[serde(default)]
    pub resource_contract: Option<Value>,
    #[serde(default)]
    pub host_cpu_weights: Option<Value>,
    #[serde(default)]
    pub release: ReleaseTunables,
}

impl PlatformConfig {
    pub fn load(path: &Path) -> Result<(Self, Value, Vec<u8>)> {
        let bytes = fs::read(path)
            .map_err(|e| format!("cannot read {}: {e}; write platform.json first", path.display()))?;
        let raw: Value = serde_json::from_slice(&bytes)?;
        if !raw.is_object() {
            return Err("platform.json must contain an object".into());
        }
        let parsed: Self = serde_json::from_slice(&bytes)
            .map_err(|e| format!("invalid {}: {e}", path.display()))?;
        Ok((parsed, raw, bytes))
    }

    pub fn load_tunables_from_root(root: &Path) -> ReleaseTunables {
        let path = root.join("platform.json");
        fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|v| v.get("release").cloned())
            .and_then(|v| serde_json::from_value::<ReleaseTunables>(v).ok())
            .unwrap_or_default()
    }
}

/// Atomically write `content` to `path` via a temp file in the same directory.
/// Preserves existing file permissions if `path` exists; otherwise applies `default_mode`.
pub fn write_atomic(path: &Path, content: &[u8], default_mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let mode = match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_symlink() => meta.permissions().mode() & 0o777,
        Ok(_) => default_mode,
        Err(e) if e.kind() == io::ErrorKind::NotFound => default_mode,
        Err(e) => return Err(e.into()),
    };
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(content)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// Replace `platform.json` atomically while preserving ownership/mode and verifying expected SHA-256.
pub fn replace_platform(path: &Path, expected_sha: &str, bytes: &[u8]) -> Result<()> {
    let directory = path.parent().ok_or("missing platform directory")?;
    let parent = File::open(directory)?;
    parent.lock()?;
    let meta = fs::metadata(path)?;
    let mut temp = NamedTempFile::new_in(directory)?;
    temp.write_all(bytes)?;
    fchown(temp.as_file(), Some(meta.uid()), Some(meta.gid()))?;
    temp.as_file().set_permissions(meta.permissions())?;
    temp.as_file().sync_all()?;
    if format!("{:x}", Sha256::digest(fs::read(path)?)) != expected_sha {
        return Err(
            "platform.json changed during deployment; retry with the current configuration".into(),
        );
    }
    temp.persist(path)?;
    parent.sync_all()?;
    Ok(())
}

/// Populate `resourceContract` and clamp `capacity.cpu` on first install if not already set.
pub fn ensure_resource_contract(parsed: &PlatformConfig, raw: &mut Value) -> Result<bool> {
    use resources::placement::{default_contract, EFFECTIVE_CPUS, NODE_ROOT};
    if parsed.resource_contract.as_ref().is_some_and(|v| !v.is_null() && v != &json!({})) {
        return Ok(false);
    }
    let contract = default_contract(
        Path::new(NODE_ROOT),
        Path::new(EFFECTIVE_CPUS),
        parsed.reserve_host_cpus,
        &parsed.inference_cpus,
    )?;
    let workers = contract["workerCpus"]
        .as_array()
        .ok_or("missing worker CPU pool")?
        .len();
    let capacity = &mut raw["capacity"]["cpu"];
    if capacity.is_null()
        || capacity.as_f64().ok_or("capacity.cpu must be a number")? > workers as f64
    {
        *capacity = json!(workers);
    }
    eprintln!(
        "resourceContract: control {}, {} harness and {workers} worker CPUs; capacity.cpu {capacity}",
        contract["controlCpus"],
        contract["harnessCpus"]
            .as_array()
            .ok_or("missing harness CPU pool")?
            .len()
    );
    raw["resourceContract"] = contract;
    Ok(true)
}

fn quarter_reserve(n: u64, min: u64, max: u64) -> u64 {
    // Round half to even to keep host sizing consistent.
    let value = (n + 1 + ((n / 4) % 2)) / 4;
    value.clamp(min, max)
}

pub fn default_platform_cmd(args: &[String]) -> Result<Value> {
    let mut root = PathBuf::from("/data/multiplet");
    let mut user = "multiplet".to_owned();
    let mut reserve_cpus: Option<u64> = None;
    let mut reserve_memory: Option<u64> = None;
    let mut endpoints: Vec<String> = Vec::new();
    let mut print_only = false;
    let mut force = false;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--root" => {
                let v = it.next().ok_or("--root requires a value")?;
                let trimmed = v.trim_end_matches('/');
                root = PathBuf::from(if trimmed.is_empty() { "/" } else { trimmed });
            }
            "--user" => user = it.next().ok_or("--user requires a value")?.clone(),
            "--reserve-cpus" => {
                reserve_cpus = Some(it.next().ok_or("--reserve-cpus requires a value")?.parse()?)
            }
            "--reserve-memory-mib" => {
                reserve_memory = Some(
                    it.next()
                        .ok_or("--reserve-memory-mib requires a value")?
                        .parse()?,
                )
            }
            "--allow-endpoint" => {
                endpoints.push(it.next().ok_or("--allow-endpoint requires a value")?.clone())
            }
            "--print" => print_only = true,
            "--force" => force = true,
            _ => return Err(format!("unknown default-platform option {arg}").into()),
        }
    }

    let cpus = Command::new("nproc")
        .arg("--all")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .ok_or("cannot determine CPU count")?;
    let meminfo = fs::read_to_string("/proc/meminfo")?;
    let memory = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kb| kb / 1024)
        .ok_or("cannot read MemTotal from /proc/meminfo")?;

    let s = &DEFAULT_SIZING;
    if cpus < s.min_host_cpus || memory < s.min_host_memory_mib {
        return Err(format!(
            "a node needs at least {} CPUs and 8 GiB of memory; this machine has {cpus} CPUs and {memory} MiB",
            s.min_host_cpus
        )
        .into());
    }
    let res_cpus =
        reserve_cpus.unwrap_or_else(|| quarter_reserve(cpus, s.min_reserve_cpus, s.max_reserve_cpus));
    let res_mem = reserve_memory
        .unwrap_or_else(|| quarter_reserve(memory, s.min_reserve_memory_mib, s.max_reserve_memory_mib));
    if cpus.saturating_sub(res_cpus) < s.min_fleet_cpus {
        return Err(format!(
            "--reserve-cpus must leave at least {} of the machine's {cpus} CPUs for fleets",
            s.min_fleet_cpus
        )
        .into());
    }
    let fleet_memory = memory
        .checked_sub(res_mem)
        .filter(|&m| m >= s.min_fleet_memory_mib)
        .ok_or_else(|| {
            format!(
                "--reserve-memory-mib must leave at least {} MiB of the machine's {memory} for fleets",
                s.min_fleet_memory_mib
            )
        })?;
    let vms = (fleet_memory / s.mib_per_vm_slot).min(s.max_vm_slots);
    let root_str = root.to_string_lossy();
    let tunables = ReleaseTunables::default();
    let mut doc = json!({
        "service": { "user": user, "port": tunables.default_console_port },
        "controlRoot": format!("{root_str}/control"),
        "hostRoot": format!("{root_str}/host"),
        "goldenImage": format!("{root_str}/platform/golden.ext4"),
        "kernel": format!("{root_str}/platform/vmlinux"),
        "firecracker": format!("{root_str}/platform/firecracker"),
        "jailer": format!("{root_str}/platform/jailer"),
        "guestBoot": format!("{root_str}/app/platform/guest/agent-boot"),
        "harnessBinary": format!("{root_str}/platform/agents"),
        "appView": format!("{root_str}/app/runtime/views/multiplet/session.tsx"),
        "capacity": { "memoryMiB": fleet_memory, "vms": vms },
        "hostReserveMiB": res_mem,
        "reserveHostCpus": res_cpus,
        "models": {}
    });
    if !endpoints.is_empty() {
        doc["modelEndpoints"] = json!({ "allow": endpoints });
    }
    if print_only {
        return Ok(doc);
    }

    let target = root.join("platform.json");
    if !force && target.symlink_metadata().is_ok() {
        eprintln!(
            "default-platform: {} exists; left as it is (--force replaces it)",
            target.display()
        );
        return Ok(json!({"path": target, "created": false}));
    }
    fs::create_dir_all(&root)?;
    let mut bytes = serde_json::to_vec_pretty(&doc)?;
    bytes.push(b'\n');
    let mut tmp = NamedTempFile::new_in(&root)?;
    tmp.write_all(&bytes)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))?;
    tmp.as_file().sync_all()?;
    if force {
        tmp.persist(&target)?;
    } else if let Err(e) = fs::hard_link(tmp.path(), &target) {
        if target.symlink_metadata().is_ok() {
            eprintln!(
                "default-platform: {} exists; left as it is (--force replaces it)",
                target.display()
            );
            return Ok(json!({"path": target, "created": false}));
        }
        return Err(format!("cannot write {}: {e}", target.display()).into());
    }
    eprintln!(
        "default-platform: wrote {}: fleets may reserve {fleet_memory} MiB and {vms} VMs; {res_cpus} CPUs and {res_mem} MiB are kept for the host",
        target.display()
    );
    Ok(json!({"path": target, "created": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_platform_edits_preserve_access_and_reject_a_stale_snapshot() {
        let old = b"{\"existing\":true}\r\n";
        let digest = format!("{:x}", Sha256::digest(old));
        let changes = [br#"{"which":1}"#.as_slice(), br#"{"which":2}"#.as_slice()];
        let root = tempfile::tempdir().unwrap();
        let platform = root.path().join("test platform.json");
        fs::write(&platform, old).unwrap();
        fs::set_permissions(&platform, fs::Permissions::from_mode(0o640)).unwrap();
        let before = platform.metadata().unwrap();

        let results: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = changes
                .iter()
                .map(|bytes| s.spawn(|| replace_platform(&platform, &digest, bytes)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        let winner = usize::from(results[1].is_ok());
        assert_eq!(fs::read(&platform).unwrap(), changes[winner]);
        assert!(results[1 - winner]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("changed during deployment"));
        let after = platform.metadata().unwrap();
        assert_eq!(
            (before.uid(), before.gid(), before.mode()),
            (after.uid(), after.gid(), after.mode())
        );
        assert_eq!(root.path().read_dir().unwrap().count(), 1);
    }
}
