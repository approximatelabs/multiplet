//! The node's control database as the controller uses it: one transaction of the store,
//! or its writer lock, with the controller's own error carried through.
/// A row of the event log (the store's).
pub use ::store::events::Event;

/// A row of the operation queue (the store's).
pub use ::store::operations::Operation as OperationRow;


/// One transaction on the node's control database: committed when `body` succeeds,
/// rolled back when it fails (its error is returned as it was).
pub fn connect<T>(store: &nodecore::storage::Store, body: impl FnOnce(&nodecore::storage::Database) -> crate::Result<T>) -> crate::Result<T> {
    carried(|failure| store.connect(|db| body(db).map_err(|e| { *failure = Some(e); driver::errors::Error::new("ControllerError", "rolled back") })))
}

/// Hold the store's writer flock for `body`.
pub fn locked<T>(store: &nodecore::storage::Store, body: impl FnOnce() -> crate::Result<T>) -> crate::Result<T> {
    carried(|failure| store.locked(|| body().map_err(|e| { *failure = Some(e); driver::errors::Error::new("ControllerError", "released") })))
}

/// Run a nodecore call whose body fails with a controller error: that error, as it was.
fn carried<T>(run: impl FnOnce(&mut Option<crate::Error>) -> Result<T, driver::errors::Error>) -> crate::Result<T> {
    let mut failure = None;
    let out = run(&mut failure);
    match failure {
        Some(e) => Err(e),
        None => out.map_err(crate::Error::from),
    }
}
