//! The fleet document as the controller reads it, from the spec crate directly.
//! `object_keys`, `ident` and `normalize` report a document the grammar refuses as a
//! ControlError; the readers report the spec crate's own class.

use crate::{Error, Result, Value};

fn spec_error(e: multiplet_spec::errors::Error) -> Error {
    Error::from(driver::memreclaim::errors::Error::class(e.kind, driver::memreclaim::errors::kind_of(e.kind), e.message))
}

fn refused(e: multiplet_spec::errors::Error) -> Error {
    if e.kind == "SpecError" {
        Error::from(driver::memreclaim::errors::Error::class("ControlError", driver::memreclaim::errors::kind_of("ControlError"), e.message))
    } else {
        spec_error(e)
    }
}

pub fn object_keys(value: &Value, allowed: &[&str], required: &[&str], label: &str) -> Result<()> {
    multiplet_spec::fleet::object_keys(value, allowed, required, label).map_err(refused)
}

pub fn ident<'a>(value: &'a Value, label: Option<&str>) -> Result<&'a str> {
    multiplet_spec::fleet::ident(value, label.unwrap_or("id")).map_err(refused)
}

pub fn normalize(doc: &Value, bounds: bool) -> Result<Value> {
    multiplet_spec::fleet::normalize(doc, bounds).map_err(refused)
}
