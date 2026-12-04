pub use hostbase::errors::{Error, TRANSIENT_ERRNOS};

pub fn not_resumable(message: &str, reason: &str) -> Error {
    let mut e = Error::with_args("NotResumable", vec![message.into()]);
    e.attrs.set("reason", reason.into());
    e
}
pub fn gate_refused(message: &str, cause: &str) -> Error {
    let mut e = Error::new("GateRefused", message);
    e.attrs.set("cause", cause.into());
    e
}
