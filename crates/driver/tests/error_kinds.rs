//! Equivalence for the driver's error-kind decisions across all known error classes.
use driver::{dispatch::failure_code, errors::{Error, KNOWN_CLASSES}, hostops::FailureCode};
use kernel::Kind;

#[test]
fn driver_kind_decisions_agree_with_the_class_table() {
    let extra = ["ResumeNotAuthority", "NotAuthority", "VerificationPending", "Busy", "CorruptLog", "Unknown"];
    for &class in KNOWN_CLASSES.iter().chain(&extra) {
        let error = if class == driver::errors::os_class(libc::EISDIR) {
            Error::os(libc::EISDIR, None)
        } else {
            Error::new(class, "")
        };
        let kind = error.kind();
        assert_eq!(class == "IsDirectory", error.errno == Some(libc::EISDIR), "{class}");
        assert_eq!(matches!(class, "Capacity" | "AwaitingReclaim"), kind == Kind::Capacity, "{class}");
        assert_eq!(class == "GateRefused", kind == Kind::Refused, "{class}");
        assert_eq!(
            matches!(class, "Unavailable" | "FleetFailures" | "HostTimeout" | "WritePending" | "HostReadError"),
            kind == Kind::Unavailable,
            "{class}"
        );

        let code = if error.is_transient_fault() { FailureCode::Unavailable }
            else if kind == Kind::Refused { FailureCode::GateRefused }
            else if error.is_preempted() { FailureCode::StopPreempted }
            else if kind == Kind::NotResumable { FailureCode::NotResumable }
            else if kind == Kind::Capacity { FailureCode::Capacity }
            else { FailureCode::ProviderFailure };
        assert_eq!(failure_code(&error), code, "{class}");
    }
}
