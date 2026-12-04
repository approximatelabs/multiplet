//! Firecracker configuration for one guest: boot arguments, drives, network, balloon.

use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::OnceLock;

use crate::vms::errors::{Error, Result};
use crate::vms::model::{Address, Balloon, BootSource, Drive, FirecrackerConfig, MachineConfig, NetIf, Platform, VmSpec, Volume, Vsock};
use crate::vms::peers::{self, burst_of, memory_limit_of, vcpu_of, GUEST_BOOT_PATH, REQUIRED_GUEST_FEATURE};

pub const GUEST_INIT: &str = GUEST_BOOT_PATH;
pub const READINESS_MODES: [&str; 2] = ["auto", "ssh"];

/// `mpt-` plus 32 hex chars of sha256(JSON `[fleet_uid, vm_id]`). The compact
/// encoding is what the node already boots; the guest kernel rejects a longer
/// parameter and would fall back to a hostname shared across fleets.
pub fn nfs_client_identity(fleet_uid: &str, vm_id: &str) -> Result<String> {
    if fleet_uid.is_empty() || vm_id.is_empty() {
        return Err(Error::control("NFS identity requires a fleet UID and VM ID"));
    }
    let raw = serde_json::to_string(&(fleet_uid, vm_id))?;
    let digest = Sha256::digest(raw.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("mpt-{}", &hex[..32]))
}

fn override_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"(?:^|[\s\x1c-\x1f])nfs\.nfs4[_-]unique[_-]id(?:=|[\s\x1c-\x1f]|$)").unwrap())
}

fn path_text(path: &Path) -> String {
    multiplet_kernel::fs::path_text(&multiplet_kernel::fs::normalize(path))
}

#[allow(clippy::too_many_arguments)]
pub fn firecracker_config(
    fleet_uid: &str,
    vm: &VmSpec,
    address: &Address,
    config: &Platform,
    disk: &Path,
    balloon_mib: Option<i64>,
    upper: Option<&Path>,
    registry: Option<&str>,
    volumes: &[Volume],
    features: &BTreeSet<String>,
) -> Result<FirecrackerConfig> {
    let identity = nfs_client_identity(fleet_uid, &vm.id)?;
    let extra = config.extra_boot_args.as_deref().unwrap_or("").trim();
    if override_pattern().is_match(extra) {
        return Err(Error::control("extraBootArgs must not override the per-VM NFS identity"));
    }
    let net = vm.network.as_ref().ok_or_else(|| Error::invalid(format!("VM {} has no network", vm.id)))?;
    let burst = burst_of(vm);
    let server = peers::nfs_address(peers::slot_of(address)?);
    let mut boot = format!(
        "console=ttyS0 reboot=k panic=1 pci=off nomodule {} root=/dev/vda rootfstype=ext4 net.ifnames=0 biosdevname=0 ipa={} gateway={} vmid={} mem_mib={} cpus={} internet={} capture={}",
        if upper.is_some() { "ro" } else { "rw" },
        address.ip,
        address.gateway,
        vm.id,
        memory_limit_of(vm),
        vcpu_of(vm),
        if net.internet { "true" } else { "false" },
        net.capture,
    );
    boot.push_str(&format!(" nfs.nfs4_unique_id={identity}"));
    if net.internet && net.capture == "proxy" {
        boot.push_str(&format!(" proxy_port={}", peers::proxy_port(peers::slot_of(address)?)?));
    }
    if burst > 0 {
        boot.push_str(&format!(" mem_guarantee_mib={}", vm.memory_mib));
    }
    if let Some(registry) = registry.filter(|r| !r.is_empty()) {
        boot.push_str(&format!(" registry={server}:{registry}"));
    }
    boot.push_str(&mount_arguments(&server, &vm.id, volumes, features)?);
    if upper.is_some() {
        boot.push_str(&format!(" init={GUEST_INIT} overlay_root=vdb"));
    }
    if !extra.is_empty() {
        boot.push(' ');
        boot.push_str(extra);
    }
    let kernel = config.kernel.clone().filter(|k| !k.is_empty()).ok_or_else(|| Error::invalid("platform kernel is missing"))?;
    let mut drives = vec![Drive {
        drive_id: "rootfs".into(),
        path_on_host: path_text(disk),
        is_root_device: true,
        is_read_only: false,
        cache_type: "Writeback".into(),
        discard: false,
    }];
    if let Some(upper) = upper {
        drives = vec![
            Drive {
                drive_id: "rootfs".into(),
                path_on_host: path_text(disk),
                is_root_device: true,
                is_read_only: true,
                cache_type: "Unsafe".into(),
                discard: false,
            },
            Drive {
                drive_id: "upper".into(),
                path_on_host: path_text(upper),
                is_root_device: false,
                is_read_only: false,
                cache_type: "Writeback".into(),
                discard: true,
            },
        ];
    }
    let balloon = (burst > 0).then(|| {
        let settings = &multiplet_config::get().reclaim;
        let initial = balloon_mib.unwrap_or(0);
        Balloon {
            amount_mib: initial.clamp(0, burst),
            deflate_on_oom: false,
            stats_polling_interval_s: settings.stats_interval_s as i64,
            free_page_reporting: settings.free_page_reporting,
        }
    });
    let sleep_enabled = vm.sleep.is_some();
    Ok(FirecrackerConfig {
        boot_source: BootSource { kernel_image_path: kernel, boot_args: boot },
        machine_config: MachineConfig {
            vcpu_count: vcpu_of(vm),
            mem_size_mib: memory_limit_of(vm),
            smt: false,
            track_dirty_pages: sleep_enabled,
        },
        drives,
        network_interfaces: vec![NetIf { iface_id: "eth0".into(), guest_mac: address.mac.clone(), host_dev_name: address.tap.clone() }],
        balloon,
        vsock: sleep_enabled.then(|| Vsock { guest_cid: 3, uds_path: format!("/{}", crate::vms::jail::VSOCK) }),
    })
}

pub fn readiness_mode(config: &Platform) -> Result<String> {
    let mode = config.readiness.as_deref().unwrap_or("auto");
    if READINESS_MODES.contains(&mode) {
        Ok(mode.to_owned())
    } else {
        Err(Error::control(format!("readiness must be one of auto, ssh, not {mode}")))
    }
}

pub fn mount_arguments(server: &str, vm_id: &str, volumes: &[Volume], features: &BTreeSet<String>) -> Result<String> {
    if volumes.is_empty() {
        return Ok(String::new());
    }
    if !features.contains(REQUIRED_GUEST_FEATURE) {
        return Err(Error::control(format!(
            "VM {vm_id}: its disk's agent-boot cannot mount volumes (guest feature {REQUIRED_GUEST_FEATURE}); the node renews it at the fleet's start from stopped"
        )));
    }
    let mut out = format!(" nfs={server}");
    for volume in volumes {
        let access = match (volume.read_only, volume.scope.as_str()) {
            (true, "fleet") => "ro",
            (false, "fleet") => "rw",
            (false, "vm") => "vm",
            _ => {
                return Err(Error::control(format!(
                    "volume {} access ({}, {}) is not a fleet read-only, fleet read-write, or per-VM mount",
                    volume.name, volume.read_only, volume.scope
                )))
            }
        };
        out.push_str(&format!(" volume={}:{}:{access}", volume.name, volume.mount));
    }
    Ok(out)
}
