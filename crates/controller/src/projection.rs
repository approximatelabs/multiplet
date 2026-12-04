//! The fleets' folders (crate::orchestration::projections): each fleet's journal and inputs
//! projected into its workspace from the store.
use crate::{Controller, Error, Result};
use crate::orchestration::projections::WorkspaceProjection;

impl<E> Controller<E> {
    fn with_projection<T>(&self, body: impl FnOnce(&WorkspaceProjection) -> Result<T>) -> Result<T> {
        let views = self.views()?;
        body(&WorkspaceProjection { views: &views })
    }
    /// Project each of the fleets `pending` into its folder: the failures by name.
    pub fn project(&self, pending: &[String]) -> Result<Vec<(String, Error)>> {
        self.with_projection(|p| Ok(p.sync(pending)?.into_iter().map(|(name, e)| (name, Error::from(e))).collect()))
    }
    /// Project the fleet `name` into its folder: what was projected.
    pub fn project_one(&self, name: &str) -> Result<nodecore::project::Projection> {
        self.with_projection(|p| Ok(p.sync_one(name)?))
    }
    /// The folders left outstanding, within the pass's budget; `fault` is told of each
    /// fleet whose folder cannot be projected (a pass faults the fleet).
    pub fn backfill_projections(&self, mut fault: impl FnMut(&str, &Error) -> Result<()>) -> Result<()> {
        self.with_projection(|p| {
            Ok(p.backfill(&kernel::clock::monotonic, |name, e| fault(name, &Error::from(e.clone())).map_err(kernel::Error::from))?)
        })
    }
}
