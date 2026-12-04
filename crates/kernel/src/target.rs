//! Backend-neutral execution target contract types.
//!
//! Describes *what kind of runtime* executes a fleet (bare-metal Firecracker host,
//! cloud sandbox provider, Kubernetes cluster, or custom target) and which optional
//! capabilities that target advertises, without importing Firecracker or Linux host crates.

use serde::{Deserialize, Serialize};
use std::fmt;

/// The execution backend class hosting a fleet.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    /// Local Linux host running Firecracker microVMs.
    FirecrackerHost,
    /// Hosted remote sandbox provider (e.g. Modal / E2B / Fly / cloud sandbox API).
    Sandbox,
    /// Kubernetes pod/Kata/gVisor runtime.
    Kubernetes,
    /// Extension point for out-of-tree backends.
    Custom(String),
}

impl TargetKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::FirecrackerHost => "firecracker-host",
            Self::Sandbox => "sandbox",
            Self::Kubernetes => "kubernetes",
            Self::Custom(name) => name.as_str(),
        }
    }
}

impl fmt::Display for TargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How outbound internet egress is provided for agents running on a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EgressMode {
    /// Local host WireGuard tunnel pool (bare-metal Firecracker hosts).
    WireGuard,
    /// Native outbound internet egress managed by the cloud sandbox / Kubernetes provider.
    ProviderNative,
    /// No outbound internet egress available on this target.
    Disabled,
}

/// Capabilities advertised by an [`ExecutionTarget`] independent of host implementation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCapabilities {
    pub kind: TargetKind,
    pub capabilities: Vec<String>,
    pub egress: EgressMode,
    pub supports_burst_memory: bool,
    pub supports_live_volume_mount: bool,
    pub supports_snapshots: bool,
}

impl TargetCapabilities {
    pub fn firecracker(capabilities: Vec<String>) -> Self {
        Self {
            kind: TargetKind::FirecrackerHost,
            capabilities,
            egress: EgressMode::WireGuard,
            supports_burst_memory: true,
            supports_live_volume_mount: true,
            supports_snapshots: true,
        }
    }

    pub fn sandbox(capabilities: Vec<String>) -> Self {
        Self {
            kind: TargetKind::Sandbox,
            capabilities,
            egress: EgressMode::ProviderNative,
            supports_burst_memory: false,
            supports_live_volume_mount: false,
            supports_snapshots: false,
        }
    }

    pub fn kubernetes(capabilities: Vec<String>) -> Self {
        Self {
            kind: TargetKind::Kubernetes,
            capabilities,
            egress: EgressMode::ProviderNative,
            supports_burst_memory: false,
            supports_live_volume_mount: false,
            supports_snapshots: false,
        }
    }
}
