//! Address classification shared by the host and archive reader.
use crate::{errors::Result, doc::Value};
pub use kernel::exposure::{canonical, properties};

pub trait Guard: Send + Sync {
    fn check(&self, value: &Value, source: &Value) -> Result<()>;
}
