use super::export_error;
use multiplet_disk::exports::errors::{Error as Export, Fault};
use hostbase::errors::{Error as Host, KNOWN_CLASSES};
use multiplet_kernel::{Error, Kind};

#[test]
fn archive_and_retention_recover_from_the_same_failures_for_every_class() {
    let empty = String::new;
    let mut exports = vec![Export::Control(empty()), Export::Capacity(empty()), Export::Unavailable(empty()),
        Export::Invalid(empty()), Export::Argument(empty()), Export::Exit(empty()),
        Export::Timeout { message: empty(), stdout: None, stderr: None }];
    for fault in [Fault::MissingAttribute, Fault::WouldBlock, Fault::MissingFile, Fault::MissingIndex,
        Fault::InvalidJson, Fault::MissingField, Fault::Overflow, Fault::Runtime, Fault::SameFile,
        Fault::SpecialFile, Fault::Process, Fault::CommandFailed, Fault::Utf8, Fault::Encoding, Fault::InvalidProject] {
        exports.push(Export::Fault(fault, empty()));
    }
    for n in 0..=255 {
        exports.push(Export::Os { errno: n, message: empty(), filename: None, destination: None });
    }
    for &class in KNOWN_CLASSES.iter().chain(&["Unknown", "ProcessExit", "error"]) {
        let kernel = Error::from(Host::new(class, ""));
        assert_eq!(kernel.is_os(), kernel.kind == Kind::Io, "{class}");
        for error in exports.iter().filter(|error| error.class() == class) {
            let before = error.is_control() || error.is_os();
            let after = export_error(error.clone()).kind;
            assert_eq!(before, matches!(after, Kind::Control | Kind::Capacity | Kind::Unavailable | Kind::Io), "{class}");
        }
    }
}
