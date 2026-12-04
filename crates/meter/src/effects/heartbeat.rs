//! The host agent's own L2 effects: `boot` at start and `heartbeat` while anything runs.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::log::{self as effects_log, EffectsLog};
use super::schema::Effect;
use super::{capture, fleets};
use crate::errors::Result;

pub struct Recorder {
    pub root: PathBuf,
    pub log: Arc<EffectsLog>,
}

impl Recorder {
    pub fn new(control_root: &Path, durable: bool) -> Self {
        let root = multiplet_kernel::fs::normalize(control_root);
        let log = EffectsLog::for_path(&capture::log_path(&root), durable);
        Recorder { root, log }
    }

    /// Record this boot in the node's log (a no-op if it already has).
    pub fn boot(&self) -> Result<num_bigint::BigInt> {
        fleets::ensure_split(&self.root)?;
        self.log.append(&[])
    }

    /// Append a heartbeat to the log of each fleet with an incarnation open in this boot:
    /// its last instant if the node stops. Returns whether it did. The fold is the
    /// process's cached one (`execution_meter::projection`), so a restart folds only the
    /// logs after their saved folds.
    pub fn beat(&mut self) -> Result<bool> {
        let p = crate::execution_meter::projection(&self.root)?.snapshot();
        let boot = effects_log::boot_id(Some(&self.log.path))?;
        let open: BTreeSet<_> = p.fleets.values().filter(|f| boot == p.boot && f.boot == boot && f.open())
            .map(|f| fleets::of_key(&f.fleet))
            .collect();
        for fleet in &open {
            let log = fleets::log_for(&self.root, *fleet)?;
            match EffectsLog::for_path(&log, self.log.durable).append(&[Effect::Heartbeat]) {
                // A fleet erased since the fold was read: nothing of it to beat.
                Err(error) if fleet.is_some() && multiplet_kernel::fleet_fence::refused(&error) => continue,
                result => drop(result?),
            }
            if let Some(fleet) = fleet {
                fleets::moved(&self.root, fleet);
            }
        }
        Ok(!open.is_empty())
    }
}
