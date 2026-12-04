//! Start the fleet's egress proxy: the multiplet-egress program, entered into the
//! services cgroup through the launcher.

use driver::errors::Result;
use driver::seam::{Egress, ProxyStart};
use network::egress;
use std::path::{Path, PathBuf};

pub struct HostEgress {
    /// The cgroup launcher program the proxy is started through.
    pub launcher: PathBuf,
    pub program: PathBuf,
}

impl Egress for HostEgress {
    fn start_proxy(&self, start: &ProxyStart<'_>) -> Result<i64> {
        let options = egress::ProxyStart {
            capture_content: start.capture_content,
            log_path: start.log_path.into(),
            source_ip: start.source_ip,
            policy: Some(start.policy.as_os_str()),
            group: start.group.map(Path::as_os_str),
            skip_ca: start.skip_ca,
        };
        let pid = egress::start_native_proxy(
            &self.launcher,
            &self.program,
            start.confdir,
            "0.0.0.0",
            start.port,
            start.record_dir,
            start.fleet,
            &options,
        )?;
        Ok(pid)
    }
}
