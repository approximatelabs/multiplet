//! The execution permission a controller grants a host operation: the fleet, the
//! authority epoch and the revision it may act on. The controller freezes it into an
//! operation's context; the host checks it against the fleet's published authority.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::error::{Error, Result};

/// The version of the permission and of the authority snapshot it is taken from.
pub const VERSION: u64 = 1;

/// The scope and epoch a controller granted for host effects on one workspace. The
/// field order is the order operations freeze it in. A field left out reads as empty,
/// which `validate` refuses.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Permission {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub workspace: PathBuf,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub layout_digest: Option<String>,
}

impl Permission {
    /// The permission an operation carries: none for null.
    pub fn of(value: &serde_json::Value) -> Result<Option<Self>> {
        Option::<Self>::deserialize(value).map_err(|e| Error::control(format!("invalid execution permission: {e}")))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(Error::control("invalid execution permission version"));
        }
        for (key, n) in [("epoch", self.epoch), ("generation", self.generation)] {
            if n < 1 {
                return Err(Error::control(format!("invalid execution permission {key}")));
            }
        }
        if self.uid.is_empty() || self.workspace.as_os_str().is_empty() {
            return Err(Error::control("invalid execution permission scope"));
        }
        if self.layout_digest.as_ref().is_some_and(|d| d.len() != 64 || !d.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))) {
            return Err(Error::control("invalid execution dependency digest"));
        }
        Ok(())
    }
}
