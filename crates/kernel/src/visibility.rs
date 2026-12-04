//! Typed information-flow boundary separating tenant-visible text (`PublicText`) from
//! privileged operator diagnostics (`OperatorText`).
//!
//! Backed by the Verus-proved security lattice and channel policy in
//! `core_verified::visibility`:
//! - `PublicText` implements `serde::Serialize` and can ONLY be constructed from an
//!   audited compile-time static literal (`PublicText::static_msg`) or via an explicit
//!   sanitizer witness (`PublicText::from_scrubbed`). It deliberately does NOT implement
//!   `From<String>` or `From<OperatorText>`.
//! - `OperatorText` carries raw host paths, errnos, command output, and internal addresses.
//!   It deliberately does NOT implement `serde::Serialize` or `Into<PublicText>`, so the
//!   compiler rejects any accidental serialization into a tenant API response.
//! - Privileged operator HTTP endpoints may serialize `OperatorText` ONLY by minting an
//!   explicit [`OperatorRouteCap`] and calling [`OperatorText::for_operator_api`], keeping
//!   every operator-visible wire emission greppable and auditable.

use core_verified::visibility::{
    can_emit, can_emit_to_tenant, classify, downgrade, flow_join, Channel, Level, Origin,
};
use serde::Serialize;
use std::fmt;
use std::ops::Deref;

/// Witness proving that a string has passed through an audited redaction/scrubbing
/// boundary (e.g. `nodecore::failures::Failures::scrub` or an exposure guard).
///
/// Constructible only via [`ScrubWitness::audited`], keeping every downgrade point
/// searchable and auditable across the workspace.
#[derive(Clone, Copy, Debug)]
pub struct ScrubWitness {
    origin: Origin,
}

impl ScrubWitness {
    /// Mint a witness at a verified sanitization boundary after redacting operator details.
    #[inline]
    pub fn audited() -> Self {
        let origin = downgrade(Origin::OperatorRaw, true);
        debug_assert!(can_emit_to_tenant(origin));
        Self { origin }
    }

    #[inline]
    pub fn origin(self) -> Origin {
        self.origin
    }
}

/// Capability token proving the current code path is a privileged operator-only HTTP route
/// (e.g. `/health`, `/admin/*`, operator diagnostics), never a tenant endpoint.
#[derive(Clone, Copy, Debug)]
pub struct OperatorRouteCap {
    _private: (),
}

impl OperatorRouteCap {
    /// Mint a capability inside an authenticated operator-only HTTP handler.
    #[inline]
    pub fn privileged_operator_route() -> Self {
        debug_assert!(can_emit(Origin::OperatorRaw, Channel::OperatorApi));
        Self { _private: () }
    }
}

/// Text cleared for tenant-facing API responses, run views, and public events.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PublicText {
    text: String,
    origin: Origin,
}

impl PublicText {
    /// Construct from a compile-time static public message.
    #[inline]
    pub fn static_msg(msg: &'static str) -> Self {
        debug_assert!(can_emit(Origin::StaticLiteral, Channel::Tenant));
        Self {
            text: msg.to_owned(),
            origin: Origin::StaticLiteral,
        }
    }

    /// Construct from text produced by an audited sanitizer holding a [`ScrubWitness`].
    #[inline]
    pub fn from_scrubbed(text: impl Into<String>, witness: ScrubWitness) -> Self {
        debug_assert!(can_emit(witness.origin(), Channel::Tenant));
        Self {
            text: text.into(),
            origin: witness.origin(),
        }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    #[inline]
    pub fn into_string(self) -> String {
        self.text
    }

    #[inline]
    pub fn level(&self) -> Level {
        classify(self.origin)
    }

    /// Combine two public texts; both inputs are `Public`, so the join remains `Public`.
    pub fn join(&self, sep: &str, other: &PublicText) -> PublicText {
        debug_assert_eq!(flow_join(self.level(), other.level()), Level::Public);
        PublicText {
            text: format!("{}{sep}{}", self.text, other.text),
            origin: Origin::Scrubbed,
        }
    }
}

impl Deref for PublicText {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for PublicText {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl From<PublicText> for String {
    #[inline]
    fn from(p: PublicText) -> String {
        p.text
    }
}

impl fmt::Display for PublicText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Serialize for PublicText {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl PartialEq<str> for PublicText {
    fn eq(&self, other: &str) -> bool {
        self.text == other
    }
}

impl PartialEq<&str> for PublicText {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl PartialEq<String> for PublicText {
    fn eq(&self, other: &String) -> bool {
        &self.text == other
    }
}

/// Serializable view of [`OperatorText`] authorized strictly for a privileged operator HTTP route.
#[derive(Clone, Copy, Debug)]
pub struct OperatorApiText<'a> {
    text: &'a str,
}

impl Serialize for OperatorApiText<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.text)
    }
}

/// Privileged operator diagnostic text (host paths, errnos, internal addresses, raw logs).
///
/// Intentionally does NOT implement `serde::Serialize` or `Into<PublicText>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorText {
    text: String,
}

impl OperatorText {
    #[inline]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    /// Access the raw operator text for operator logs or input to a redactor/sanitizer.
    #[inline]
    pub fn as_operator_str(&self) -> &str {
        debug_assert!(can_emit(Origin::OperatorRaw, Channel::OperatorLog));
        &self.text
    }

    /// Authorize serialization of this operator text on a privileged operator-only HTTP route.
    #[inline]
    pub fn for_operator_api(&self, _cap: OperatorRouteCap) -> OperatorApiText<'_> {
        debug_assert!(can_emit(Origin::OperatorRaw, Channel::OperatorApi));
        OperatorApiText { text: &self.text }
    }

    #[inline]
    pub fn level(&self) -> Level {
        classify(Origin::OperatorRaw)
    }

    /// Join with any public text: taint is sticky, so the result stays `OperatorText`.
    pub fn with_context(&self, prefix: &PublicText) -> OperatorText {
        debug_assert_eq!(flow_join(prefix.level(), self.level()), Level::Operator);
        OperatorText::new(format!("{}: {}", prefix.as_str(), self.text))
    }

    /// Pass raw operator text through a sanitizer function to obtain a `PublicText`.
    pub fn sanitize_with(&self, scrub: impl FnOnce(&str) -> String) -> PublicText {
        PublicText::from_scrubbed(scrub(&self.text), ScrubWitness::audited())
    }
}

impl fmt::Display for OperatorText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_text_serializes_as_plain_json_string() {
        let msg = PublicText::static_msg("the run cannot be opened on this node");
        assert_eq!(msg.level(), Level::Public);
        assert_eq!(serde_json::to_string(&msg).unwrap(), "\"the run cannot be opened on this node\"");
    }

    #[test]
    fn operator_text_serializes_only_with_operator_route_cap_or_after_scrubbing() {
        let raw = OperatorText::new("failed to open /data/multiplet/work/secret.key: EACCES");
        assert_eq!(raw.level(), Level::Operator);
        let ctx = raw.with_context(&PublicText::static_msg("open failed"));
        assert_eq!(ctx.level(), Level::Operator);

        let cap = OperatorRouteCap::privileged_operator_route();
        assert_eq!(
            serde_json::to_string(&raw.for_operator_api(cap)).unwrap(),
            "\"failed to open /data/multiplet/work/secret.key: EACCES\""
        );

        let scrubbed = raw.sanitize_with(|s| {
            if s.contains("/data/") {
                "storage error".to_owned()
            } else {
                s.to_owned()
            }
        });
        assert_eq!(scrubbed, "storage error");
        assert_eq!(scrubbed.level(), Level::Public);
    }
}
