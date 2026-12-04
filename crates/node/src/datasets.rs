//! The node's side of the dataset cache: the host's export images, which
//! nodecore::datasets calls back.
use std::path::Path;

/// ``backend.datasets(action, digest)`` over a node's root: a dataset version's export
/// image made, sealed or released by the host driver.
pub fn images(root: &Path) -> std::sync::Arc<nodecore::datasets::ImageFn> {
    let root = root.to_path_buf();
    std::sync::Arc::new(move |action: nodecore::datasets::ImageAction, digest: &str| {
        let env = crate::env::NodeEnv::open(&root).map_err(crate::env::to_driver)?;
        env.with_command(|backend| backend.datasets(action.operation(), digest).map_err(controller::Error::from))
            .map(drop)
            .map_err(crate::env::to_driver)
    })
}

