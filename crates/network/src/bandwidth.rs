//! Per-VM bandwidth caps. A token bucket shapes downloads on the tap's root
//! qdisc, and a policer drops uploads beyond the cap on the tap's ingress.

use crate::error::{Error, Result};

pub const MTU: u64 = 1500;
pub const KERNEL_HZ: u64 = 100;
// Virtio-net can hand the tap TSO/GSO frames of up to 64 KiB.
pub const GSO_BYTES: u64 = 65536;

#[derive(Debug, PartialEq)]
pub struct TbfParams {
    pub rate_bps: u64,
    pub burst_bytes: u64,
    pub limit_bytes: u64,
}

fn rate(mbps: f64, label: &str) -> Result<f64> {
    if !mbps.is_finite() || mbps <= 0.0 {
        return Err(Error::control(format!("{label} must be a positive number")));
    }
    Ok(mbps * 1_000_000.0)
}

fn rounded(amount: f64) -> Result<u64> {
    let amount = amount.round_ties_even();
    if !(0.0..u64::MAX as f64).contains(&amount) {
        return Err(Error::Value("bandwidth limit is out of range".into()));
    }
    Ok(amount as u64)
}

pub fn tbf_params(mbps: f64) -> Result<TbfParams> {
    let rate = rate(mbps, "bandwidthMbps")?;
    let bytes = rate / 8.0;
    let burst = (bytes / KERNEL_HZ as f64).max(2.0 * MTU as f64);
    Ok(TbfParams {
        rate_bps: rounded(rate)?,
        burst_bytes: rounded(burst)?,
        limit_bytes: rounded(bytes * multiplet_config::get().network.bandwidth_queue_s + burst)?,
    })
}

pub fn apply_command(tap: &str, mbps: f64) -> Result<Vec<String>> {
    let p = tbf_params(mbps)?;
    Ok(crate::sv![
        "tc",
        "qdisc",
        "replace",
        "dev",
        tap,
        "root",
        "tbf",
        "rate",
        format!("{}bit", p.rate_bps),
        "burst",
        p.burst_bytes,
        "latency",
        format!("{}ms", (multiplet_config::get().network.bandwidth_queue_s * 1000.0).round())
    ])
}

#[derive(Debug, PartialEq)]
pub struct PoliceParams {
    pub rate_bps: u64,
    pub burst_bytes: u64,
    pub mtu: u64,
}

pub fn police_params(mbps: f64) -> Result<PoliceParams> {
    let rate = rate(mbps, "uploadMbps")?;
    Ok(PoliceParams {
        rate_bps: rounded(rate)?,
        burst_bytes: rounded(rate / 8.0 * multiplet_config::get().network.bandwidth_queue_s)?.max(2 * GSO_BYTES),
        mtu: 2 * GSO_BYTES,
    })
}

pub fn clear_ingress_command(tap: &str) -> Vec<String> {
    crate::sv!["tc", "qdisc", "del", "dev", tap, "ingress"]
}

pub fn ingress_batch(tap: &str, mbps: f64) -> Result<String> {
    let p = police_params(mbps)?;
    Ok(format!(
        "qdisc add dev {tap} ingress\n\
         filter add dev {tap} parent ffff: pref 10 protocol all matchall \
         action police rate {}bit burst {} mtu {} \
         conform-exceed drop/ok\n",
        p.rate_bps, p.burst_bytes, p.mtu
    ))
}
