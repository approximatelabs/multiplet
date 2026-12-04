//! The node's control database (`control.sqlite`): its schema, its connection and writer
//! lock, and what is stored in it.
//!
//! This crate is the owner of that database. The node's other crates reach what is stored
//! through the typed interface here; the SQL, the schema and the connection stay inside
//! (enforced by the config crate's owners test).
pub use hostbase::doc;
pub use hostbase::{Error, Result};

/// A function that takes SQL, or hands out a piece of SQL or the connection. It is this
/// crate's own, and public only to tests (the `testing` feature, which a crate turns on in
/// its dev-dependencies): nothing that ships can call it, so every statement on the
/// control database is written in this crate.
macro_rules! raw {
    ($(#[$meta:meta])* pub fn $name:ident $($rest:tt)*) => {
        #[cfg(feature = "testing")]
        $(#[$meta])*
        pub fn $name $($rest)*
        #[cfg(not(feature = "testing"))]
        $(#[$meta])*
        #[allow(dead_code)]
        pub(crate) fn $name $($rest)*
    };
}

pub mod builds;
pub mod erasure;
pub mod events;
pub mod fleets;
pub mod groupcommit;
pub mod hold;
pub mod identities;
pub mod indexes;
pub mod intents;
pub mod journal;
pub mod kept;
pub mod operations;
pub mod outbox;
pub mod phases;
pub mod providers;
pub mod public;
pub mod requests;
pub mod retired;
pub mod revisions;
pub mod settings;
pub mod sqlite_file;
pub mod views;
mod sql;
pub mod storage;
#[cfg(feature = "testing")]
pub mod testing;

/// Components without which a fleet does not run: a recovery breaker of these that opens
/// parks the whole fleet (`phases` reads them in SQL; `nodecore::recovery` acts on them).
pub const FLEET_WIDE: [RecoveryKind; 2] = [RecoveryKind::Runtime, RecoveryKind::Egress];

/// The component that a recovery gate holds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecoveryKind {
    Vm,
    Runtime,
    Egress,
    #[serde(untagged)]
    Other(String),
}
impl<'de> serde::Deserialize<'de> for RecoveryKind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(d)?;
        Ok(match text.as_str() {
            "vm" => Self::Vm,
            "runtime" => Self::Runtime,
            "egress" => Self::Egress,
            _ => Self::Other(text),
        })
    }
}


impl RecoveryKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Vm => "vm",
            Self::Runtime => "runtime",
            Self::Egress => "egress",
            Self::Other(name) => name,
        }
    }
}
