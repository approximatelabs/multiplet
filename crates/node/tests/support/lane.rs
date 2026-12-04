//! A DELETE of a fleet answers before the erasure (VerificationPending); the node's
//! lifecycle lane erases. `after_lane` turns the lane once, as the service does after the
//! request woke it, then asks again.
use std::path::Path;

/// One full turn of the lane of the node at `root` (its controller as the service opens
/// it), then `ask()`.
pub fn after_lane<T>(root: &Path, ask: impl FnOnce() -> T) -> T {
    let c = node::env::controller(node::env::NodeEnv::open(root).unwrap());
    c.lane(nodecore::wake::Woken { fleets: Default::default(), all: true }, &mut 0.0).unwrap();
    ask()
}
