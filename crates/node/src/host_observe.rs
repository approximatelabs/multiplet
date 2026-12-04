//! The host driver's fleet event ledger (kept by memreclaim), and the conversions the
//! harness adapter shares.

use driver::errors::{Error, Result};
use nodecore::memory_failures;
use std::path::Path;

pub(crate) use driver::runtime::harness_error;


/// The fleet event ledger, kept by memreclaim.
pub struct HostLedger;

impl memory_failures::Ledger for HostLedger {
    fn ledger_append(&self, work: &Path, entry: serde_json::Value) -> kernel::Result<()> {
        let serde_json::Value::Object(record) = entry else {
            return Err(kernel::Error::invalid("a ledger entry is a JSON object"));
        };
        driver::memreclaim::ledger_append(work, record).map_err(driver::driver::reclaim_error)?;
        Ok(())
    }
}

/// The node configuration from the JSON the seams take.
pub(crate) fn node_config_json(value: &serde_json::Value) -> Result<harness::doc::NodeConfig> {
    serde_json::from_value(value.clone()).map_err(|error| Error::value(error.to_string()))
}
