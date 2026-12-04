use harness::{errors, host};
use hostbase::errors::{Error, KNOWN_CLASSES};
use kernel::Kind;

#[test]
fn host_refusals_and_kernel_recovery_guards_agree_for_every_class() {
    let extra = ["Busy", "NotAuthority", "ResumeNotAuthority", "VerificationPending", "CorruptLog", "Unknown"];
    for &class in KNOWN_CLASSES.iter().chain(&extra) {
        let error = Error::new(class, "probe");
        let kind = error.kind();
        assert_eq!(matches!(class, "Capacity" | "AwaitingReclaim"), kind == Kind::Capacity, "{class}");
        assert_eq!(class == "Unsupported", kind == Kind::Unsupported, "{class}");
        let expected_cause = if class == "NotResumable" { Some(errors::CAUSE_RUNTIME) }
            else if kind == Kind::Capacity { Some(errors::CAUSE_CAPACITY) }
            else if kind == Kind::Unsupported { Some(errors::CAUSE_UNSUPPORTED) } else { None };
        assert_eq!(host::core_error(error).cause.as_deref(), expected_cause, "{class}");
        let native = kernel::Error::new(kind, "");
        assert_eq!(native.is_os(), kind == Kind::Io, "{class}");
        assert_eq!(native.is_control(), matches!(kind, Kind::Control | Kind::Refused | Kind::Stale |
            Kind::Busy | Kind::Conflict | Kind::Unsupported | Kind::NotResumable | Kind::NotAuthority |
            Kind::Capacity | Kind::Unavailable | Kind::Pending | Kind::Preempted | Kind::ProviderFailure), "{class}");
    }
}
