//! Single canonical inventory of node systemd services, packaged binaries, and unit-policy inputs.
use super::config::Result;
use std::{
    fs::File,
    io::Read,
    path::Path,
    process::Command,
};

pub struct ServiceSpec {
    pub unit: &'static str,
    pub binary: &'static str,
    pub kill_mode_process: bool,
}

/// All node systemd services in startup dependency order.
/// Shutdown uses the reverse order.
pub const SERVICES: &[ServiceSpec] = &[
    ServiceSpec {
        unit: "multiplet-host",
        binary: "multiplet-host",
        kill_mode_process: true,
    },
    ServiceSpec {
        unit: "multiplet-memreclaim",
        binary: "memreclaim",
        kill_mode_process: true,
    },
    ServiceSpec {
        unit: "multiplet-console",
        binary: "multiplet-node",
        kill_mode_process: false,
    },
];

pub struct CrateBinaries {
    pub crate_dir: &'static str,
    pub package: &'static str,
    pub binaries: &'static [&'static str],
}

/// Every executable packaged into `<release>/bin/`.
pub const PACKAGED_BINARIES: &[CrateBinaries] = &[
    CrateBinaries {
        crate_dir: "node",
        package: "multiplet-node",
        binaries: &[
            "multiplet-node",
            "multiplet-host",
            "release-tree",
        ],
    },
    CrateBinaries {
        crate_dir: "nodecore",
        package: "multiplet-nodecore",
        binaries: &["vm_exec", "image_validation_worker", "indexes"],
    },
    CrateBinaries {
        crate_dir: "hostmisc",
        package: "multiplet-hostmisc",
        binaries: &["launcher", "archive_job", "connection_log"],
    },
    CrateBinaries {
        crate_dir: "disk",
        package: "multiplet-disk",
        binaries: &["multiplet-nfs-sealed"],
    },
    CrateBinaries {
        crate_dir: "harness",
        package: "multiplet-harness",
        binaries: &["outbox_post"],
    },
    CrateBinaries {
        crate_dir: "resources",
        package: "multiplet-resources",
        binaries: &["resource-io"],
    },
    CrateBinaries {
        crate_dir: "network",
        package: "multiplet-network",
        binaries: &["multiplet-egress"],
    },
    CrateBinaries {
        crate_dir: "driver",
        package: "multiplet-driver",
        binaries: &["memreclaim"],
    },
    CrateBinaries {
        crate_dir: "cli",
        package: "multiplet-cli",
        binaries: &["multiplet"],
    },
];

/// Git tree paths whose changes affect rendered systemd units, slices, mounts, or needrestart policy.
pub const UNIT_POLICY_INPUTS: &[&str] = &[
    "crates/node/src/bin/release-tree/units.rs",
    "crates/node/src/bin/release-tree/config.rs",
    "crates/node/src/bin/release-tree/inventory.rs",
    "crates/node/src/bin/service-units",
    "crates/resources/src/vms/cgroups.rs",
    "crates/nodecore/src/dialin.rs",
    "node/ops/needrestart.conf",
];

fn verify_elf(path: &Path) -> Result<()> {
    let mut magic = [0u8; 4];
    let meta = path
        .symlink_metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || File::open(path)?.read_exact(&mut magic).is_err() || magic != *b"\x7fELF" {
        return Err(format!("{} is not a native executable", path.display()).into());
    }
    Ok(())
}

/// Verify ELF magic for every required binary and check `bin/native.sha256`.
pub fn verify_release_binaries(release: &Path) -> Result<()> {
    for group in PACKAGED_BINARIES {
        for &name in group.binaries {
            verify_elf(&release.join("bin").join(name))?;
        }
    }
    let status = Command::new("sha256sum")
        .current_dir(release)
        .args(["--status", "-c", "bin/native.sha256"])
        .status()?;
    if !status.success() {
        return Err(format!(
            "release binaries failed checksum verification in {}",
            release.display()
        )
        .into());
    }
    Ok(())
}
