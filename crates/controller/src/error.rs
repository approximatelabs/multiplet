//! Structured errors from controller calls (carrying typed attributes across writer locks
//! and transaction closures).
use crate::{
    errkind::{ErrorKind, Error as MemError},
    Value,
};
use serde_json::Map;

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub class: String,
    pub text: String,
    pub kind: ErrorKind,
    pub attrs: Map<String, Value>,
    pub cause: Option<Box<Error>>,
    pub errno: Option<i32>,
    pub args_repr: Option<String>,
    pub status: Option<i64>,
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<MemError> for Error {
    fn from(e: MemError) -> Self {
        Self {
            class: e.class,
            text: e.text,
            kind: e.kind,
            attrs: Map::new(),
            cause: None,
            errno: e.errno,
            args_repr: e.args_repr,
            status: e.status,
        }
    }
}
/// The typed core error, through the driver error until this type goes.
impl From<kernel::Error> for Error {
    fn from(e: kernel::Error) -> Self {
        driver::errors::Error::from(e).into()
    }
}
impl From<driver::errors::Error> for Error {
    fn from(e: driver::errors::Error) -> Self {
        let attrs = e.attrs.clone();
        let mut out: Self = MemError::from(e).into();
        for (name, value) in attrs.iter() {
            out.attrs.insert(name.to_string(), value.clone());
        }
        out
    }
}
impl Error {
    pub fn class(class: &str, kind: ErrorKind, text: impl Into<String>) -> Self {
        MemError::class(class, kind, text).into()
    }
    pub fn control(text: impl Into<String>) -> Self {
        MemError::control(text).into()
    }
    pub fn other(class: &str, text: impl Into<String>) -> Self {
        MemError::other(class, text).into()
    }
    pub fn type_error(text: impl Into<String>) -> Self {
        MemError::type_error(text).into()
    }
    pub fn attribute(typ: &str, attr: &str) -> Self {
        MemError::attribute(typ, attr).into()
    }
    pub fn unavailable(text: impl Into<String>) -> Self {
        MemError::unavailable(text).into()
    }
    pub fn value(text: impl Into<String>) -> Self {
        MemError::value(text).into()
    }
    pub fn index(text: impl Into<String>) -> Self {
        MemError::index(text).into()
    }
    pub fn os_text(class: &str, text: impl Into<String>) -> Self {
        MemError::os_text(class, text).into()
    }
    pub fn with_attr(mut self, name: &str, value: Value) -> Self {
        self.attrs.insert(name.into(), value);
        self
    }
    pub fn from_cause(mut self, cause: Error) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }
    pub fn is_os(&self) -> bool {
        self.kind == ErrorKind::Os
    }
    pub fn is_control(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Control | ErrorKind::Deferred | ErrorKind::BurstHeld
        )
    }
    pub fn is_value(&self) -> bool {
        self.kind == ErrorKind::Value
    }
    pub fn kernel_kind(&self) -> kernel::Kind {
        driver::errors::kind_of_class(&self.class)
    }
    pub fn is_pending(&self) -> bool {
        self.kernel_kind() == kernel::Kind::Pending
    }
    pub fn is_unavailable(&self) -> bool {
        self.kernel_kind() == kernel::Kind::Unavailable
    }
    pub fn is_capacity(&self) -> bool {
        self.kernel_kind() == kernel::Kind::Capacity
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}({})", self.class, driver::doc::repr_str(&self.text))
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

// bridge: remove when the controller is typed (crate::Error becomes kernel::Error).
impl From<Error> for kernel::Error {
    fn from(e: Error) -> Self {
        let mut out = driver::errors::Error::new(&e.class, e.text.clone());
        out.errno = e.errno;
        for (name, value) in e.attrs.iter() {
            out.attrs.set(name, value.clone());
        }
        kernel::Error::from(out)
    }
}
