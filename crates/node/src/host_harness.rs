//! Native Affordance lifecycle: the driver's harness calls on the harness crate.

use crate::host_observe::{harness_error, node_config_json};
use driver::errors::Result;
use serde_json::Value;
use driver::seam::{Event, Harness, StageFn};
use harness::harness as lifecycle;
use std::path::Path;

pub use harness::host::Programs as HarnessPrograms;

pub struct HostHarness {
    host: harness::host::Host,
}

impl HostHarness {
    pub fn new(programs: HarnessPrograms) -> Self {
        Self { host: harness::host::Host::node(programs) }
    }
}

impl Harness for HostHarness {
    fn message(&self, work: &Path, operation: &str, targets: &[String], payload: &serde_json::Value) -> Result<()> {
        lifecycle::message(work, operation, targets, payload).map_err(harness_error)
    }

    fn start(
        &self, uid: &str, work: &Path, spec: &harness::doc::Fleet, addresses: &network::network::AddressMap, config_json: &serde_json::Value, abandon: Option<&Event>, stage: StageFn<'_>,
        selected_config: Option<&Value>, permission: Option<&kernel::permission::Permission>,
    ) -> Result<()> {
        let abandon_check = || abandon.is_some_and(Event::is_set);
        let notify = |name: &str| stage(name).map_err(harness::host::core_error);
        let selected = selected_config.map(node_config_json).transpose()?;
        let permission = permission.map(serde_json::to_value).transpose().map_err(|e| driver::errors::Error::value(e.to_string()))?;
        lifecycle::start(
            &self.host, uid, work, spec, &driver::driver::untyped(addresses)?, &node_config_json(config_json)?, true,
            selected.as_ref(), permission.as_ref(), abandon.map(|_| &abandon_check as &dyn Fn() -> bool), Some(&notify),
        ).map(drop).map_err(harness_error)
    }

    fn cache_admit(&self, uid: &str, work: &Path, spec: &harness::doc::Fleet, config_json: &serde_json::Value) -> Result<Vec<std::path::PathBuf>> {
        lifecycle::cache_admit(uid, work, spec, &node_config_json(config_json)?).map_err(harness_error)
    }

    fn record_memory(&self, work: &Path, group: &Path) -> Result<()> {
        lifecycle::record_memory(work, &driver::system::lexical(group)).map(drop).map_err(harness_error)
    }

    fn pause(&self, work: &Path, request_id: Option<&str>) -> Result<()> {
        lifecycle::pause(&self.host, work, request_id).map(drop).map_err(harness_error)
    }
    fn configuration_preflight(&self, spec: &harness::doc::Fleet, config_json: &serde_json::Value, work: &Path) -> Result<()> {
        lifecycle::configuration_preflight(spec, &node_config_json(config_json)?, Some(work)).map_err(harness_error)
    }

    fn settle_burst(&self, uid: &str, work: &Path, config_json: &serde_json::Value) -> Result<()> {
        lifecycle::settle_burst(&self.host, uid, work, &node_config_json(config_json)?).map(drop).map_err(harness_error)
    }
}

