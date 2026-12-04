//! Harness errors on the host protocol.

use crate::errors::Error;
/// A harness error under the class the host protocol reports it as.
pub fn harness_error(e: harness::errors::Error) -> Error {
    let mut out = Error::from_rendered(harness::errors::public_class(&e), e.message);
    out.errno = e.errno;
    if let Some(cause) = e.cause {
        out.attrs.set("reason", cause.into());
    }
    out
}
