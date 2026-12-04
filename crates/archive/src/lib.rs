//! `multiplet_archive` (`crates/archive`): archive packing, reading, and restore logic,
//! shared by the CLI (downloads) and the node (dataset seeds, restores, run views).
pub mod cache;
pub mod calls;
pub mod layout;
#[cfg(feature = "pack")]
pub mod pack;
#[cfg(feature = "pack")]
mod previous;
pub mod reader;
pub mod replies;
pub mod restore;
pub mod runfolder;
#[cfg(feature = "pack")]
pub mod runpack;
pub mod seal;
#[cfg(feature = "pack")]
pub(crate) mod sparse;
pub mod store;


pub(crate) use multiplet_spec::json::{display as text, truthy, type_name};

#[cfg(feature = "pack")]
pub(crate) use multiplet_spec::json::get;
pub(crate) use multiplet_spec::json::{is_int, key};
