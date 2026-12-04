//! Fixtures the VM tests share: typed documents from JSON and temp directories.

#![allow(dead_code)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use resources::vms::model::{PidIdentity, Platform, VmSpec};
use resources::vms::Error;

/// A VM document for a test. A fixture may omit `id` and `memoryMiB`; the test
/// still supplies every field it asserts on.
pub fn vm_of(value: Value) -> VmSpec {
    let mut value = value;
    let obj = value.as_object_mut().expect("vm fixture must be an object");
    obj.entry("id".to_string()).or_insert(json!("vm"));
    obj.entry("memoryMiB".to_string()).or_insert(json!(512));
    serde_json::from_value(value).unwrap_or_else(|error| panic!("vm fixture: {error}"))
}

/// An address for a test. Missing fields are the usual 10.1.0.2 guest.
pub fn address_of(value: Value) -> resources::vms::Address {
    let mut value = if value.is_null() { json!({}) } else { value };
    let obj = value.as_object_mut().expect("address fixture must be an object");
    obj.entry("ip".to_string()).or_insert(json!("10.1.0.2"));
    obj.entry("gateway".to_string()).or_insert(json!("10.1.0.1"));
    obj.entry("mac".to_string()).or_insert(json!("06:00:00:00:00:01"));
    obj.entry("tap".to_string()).or_insert(json!("tap0"));
    serde_json::from_value(value).unwrap_or_else(|error| panic!("address fixture: {error}"))
}

pub fn platform_of(value: &Value) -> Platform {
    Platform::parse(value).unwrap_or_else(|error| panic!("platform fixture: {error}"))
}

pub fn pid_of(value: &Value) -> PidIdentity {
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("pid fixture: {error}"))
}

/// Recovery class the driver and the reclaimer branch on.
pub fn class_of(error: &Error) -> &str {
    resources::vms::recovery_class(error)
}

pub fn norm_text(text: &str, tmp: &Path) -> String {
    text.replace(&*tmp.to_string_lossy(), "$T")
}

/// A temporary directory for one test (small files only; removed when dropped).
pub fn tempdir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("vms-test-").tempdir().unwrap()
}

/// The temporary directory with its symlinks resolved.
pub fn resolved(dir: &tempfile::TempDir) -> PathBuf {
    std::fs::canonicalize(dir.path()).unwrap()
}
