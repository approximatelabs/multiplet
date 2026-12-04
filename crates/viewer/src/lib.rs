//! Read-only live and saved run views shared by the node and control plane.
pub mod archive_analysis;
pub mod exposure;
pub mod outbox_read;
mod json;
pub mod viewer;

pub(crate) fn spec_error(e: multiplet_spec::Error) -> multiplet_kernel::Error {
    use multiplet_kernel::{Error, Kind};
    let kind = match e.kind {
        "NotReady" => Kind::Pending,
        "DataError" => Kind::Corrupt,
        "MissingKey" | "NotFound" => Kind::NotFound,
        "InvalidValue" | "InvalidType" => Kind::Invalid,
        "IoError" => Kind::Io,
        _ => Kind::Other,
    };
    Error::new(kind, e.to_string())
}
