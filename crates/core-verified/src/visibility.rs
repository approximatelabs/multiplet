//! Information-flow policy separating tenant-visible (`Public`) text from
//! privileged operator diagnostics (`Operator`), proved with Verus.
//!
//! Runtime crates wrap strings in `kernel::visibility::{PublicText, OperatorText}` so the
//! Rust type system enforces the boundary at compile time (`OperatorText` cannot serialize
//! to tenant JSON or convert directly into `PublicText`; emitting `OperatorText` on a
//! privileged operator HTTP route requires an explicit `OperatorRouteCap` capability).
//!
//! This module proves the underlying security lattice, channel policy, and downgrade rules
//! with Verus:
//!
//! 1. **No raw operator leak (non-interference).** `Origin::OperatorRaw` can NEVER be
//!    emitted on `Channel::Tenant`.
//! 2. **Privileged operator channels.** `Origin::OperatorRaw` MAY be emitted on
//!    `Channel::OperatorApi` and `Channel::OperatorLog`.
//! 3. **Public emits everywhere.** Any `Level::Public` origin (`StaticLiteral` or
//!    `Scrubbed`) is permitted on every channel (`Tenant`, `OperatorApi`, `OperatorLog`).
//! 4. **Monotone taint propagation.** Combining (`flow_join`) any `Public` and `Operator`
//!    inputs yields `Operator`; `flow_join` is commutative, associative, and idempotent.
//! 5. **Scrub-gated downgrade.** Transitioning from `OperatorRaw` to `Public` is possible
//!    strictly via `downgrade(Origin::OperatorRaw, true)` (explicit sanitizer pass); without
//!    sanitization it remains `Operator`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

/// Security classification of a text value.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// Safe to serialize into tenant-facing API responses, run views, and events.
    Public,
    /// Privileged host/operator data (paths, errnos, internal addresses, raw logs).
    Operator,
}

/// Provenance of a text value before it reaches an external boundary.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    /// A compile-time static message audited for tenant visibility.
    StaticLiteral,
    /// Text produced by a registered redactor/sanitizer (e.g. `Failures::scrub`).
    Scrubbed,
    /// Raw host, OS, subprocess, or driver diagnostic text.
    OperatorRaw,
}

/// Output channel receiving text.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Channel {
    /// Tenant-facing HTTP API, run viewer, CLI output, or public fleet event.
    Tenant,
    /// Privileged operator-only HTTP API route (requires explicit `OperatorRouteCap`).
    OperatorApi,
    /// Local operator log stream (journald / stderr / internal record).
    OperatorLog,
}

/// Classify a text value by its provenance.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_classify(origin)))]
pub fn classify(origin: Origin) -> Level {
    match origin {
        Origin::StaticLiteral | Origin::Scrubbed => Level::Public,
        Origin::OperatorRaw => Level::Operator,
    }
}

/// Lattice join when concatenating or interpolating two classified texts.
/// Taint is sticky: combining anything with `Operator` yields `Operator`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_flow_join(a, b)))]
pub fn flow_join(a: Level, b: Level) -> Level {
    match (a, b) {
        (Level::Public, Level::Public) => Level::Public,
        _ => Level::Operator,
    }
}

/// Whether text with `origin` may be emitted onto `channel`.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_can_emit(origin, channel)))]
pub fn can_emit(origin: Origin, channel: Channel) -> bool {
    match channel {
        Channel::Tenant => matches!(classify(origin), Level::Public),
        Channel::OperatorApi | Channel::OperatorLog => true,
    }
}

/// Whether text with the given provenance may be emitted in a tenant-facing response.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_can_emit_to_tenant(origin)))]
pub fn can_emit_to_tenant(origin: Origin) -> bool {
    can_emit(origin, Channel::Tenant)
}

/// Apply a sanitizer gate: only when `sanitized` holds does `OperatorRaw` downgrade to
/// `Origin::Scrubbed`; otherwise its provenance is unchanged.
#[cfg_attr(verus_keep_ghost, verus_verify)]
#[cfg_attr(verus_keep_ghost, verus_spec(r => ensures r == spec_downgrade(origin, sanitized)))]
pub fn downgrade(origin: Origin, sanitized: bool) -> Origin {
    match origin {
        Origin::OperatorRaw if sanitized => Origin::Scrubbed,
        other => other,
    }
}

#[cfg(verus_keep_ghost)]
verus! {

pub open spec fn spec_classify(origin: Origin) -> Level {
    match origin {
        Origin::StaticLiteral | Origin::Scrubbed => Level::Public,
        Origin::OperatorRaw => Level::Operator,
    }
}

pub open spec fn spec_flow_join(a: Level, b: Level) -> Level {
    match (a, b) {
        (Level::Public, Level::Public) => Level::Public,
        _ => Level::Operator,
    }
}

pub open spec fn spec_can_emit(origin: Origin, channel: Channel) -> bool {
    match channel {
        Channel::Tenant => spec_classify(origin) == Level::Public,
        Channel::OperatorApi | Channel::OperatorLog => true,
    }
}

pub open spec fn spec_can_emit_to_tenant(origin: Origin) -> bool {
    spec_can_emit(origin, Channel::Tenant)
}

pub open spec fn spec_downgrade(origin: Origin, sanitized: bool) -> Origin {
    match origin {
        Origin::OperatorRaw => if sanitized { Origin::Scrubbed } else { Origin::OperatorRaw },
        other => other,
    }
}

/// Theorem 1: Raw operator data can never cross to a tenant response.
proof fn theorem_no_raw_operator_leak()
    ensures
        !spec_can_emit(Origin::OperatorRaw, Channel::Tenant),
        !spec_can_emit_to_tenant(Origin::OperatorRaw),
        spec_classify(Origin::OperatorRaw) == Level::Operator,
{}

/// Theorem 2: Privileged operator channels accept operator diagnostics.
proof fn theorem_operator_channels_accept_raw()
    ensures
        spec_can_emit(Origin::OperatorRaw, Channel::OperatorApi),
        spec_can_emit(Origin::OperatorRaw, Channel::OperatorLog),
{}

/// Theorem 3: Public origins are permitted on every channel.
proof fn theorem_public_emits_everywhere(origin: Origin, channel: Channel)
    requires
        spec_classify(origin) == Level::Public,
    ensures
        spec_can_emit(origin, channel),
{}

/// Theorem 4: Lattice join laws (commutativity, associativity, idempotence, operator absorption).
proof fn theorem_flow_join_lattice(a: Level, b: Level, c: Level)
    ensures
        spec_flow_join(a, b) == spec_flow_join(b, a),
        spec_flow_join(spec_flow_join(a, b), c) == spec_flow_join(a, spec_flow_join(b, c)),
        spec_flow_join(a, a) == a,
        spec_flow_join(a, Level::Operator) == Level::Operator,
        spec_flow_join(Level::Operator, a) == Level::Operator,
        spec_flow_join(a, Level::Public) == a,
{}

/// Theorem 5: Without explicit sanitization, downgrade never turns OperatorRaw into Public.
proof fn theorem_unsanitized_never_downgrades(origin: Origin)
    ensures
        origin == Origin::OperatorRaw ==> !spec_can_emit_to_tenant(spec_downgrade(origin, false)),
        spec_can_emit_to_tenant(spec_downgrade(origin, true)),
{}

/// Theorem 6: Scrubbing is idempotent and preserves already-public origins.
proof fn theorem_downgrade_idempotent(origin: Origin, sanitized: bool)
    ensures
        spec_downgrade(spec_downgrade(origin, sanitized), sanitized) == spec_downgrade(origin, sanitized),
        spec_classify(origin) == Level::Public ==> spec_downgrade(origin, sanitized) == origin,
{}

/// Theorem 7: Tenant emit predicate is exact with respect to classification.
proof fn theorem_emit_iff_public(origin: Origin)
    ensures
        spec_can_emit(origin, Channel::Tenant) <==> (spec_classify(origin) == Level::Public),
{}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_channel_and_lattice_laws_hold() {
        assert!(!can_emit(Origin::OperatorRaw, Channel::Tenant));
        assert!(can_emit(Origin::OperatorRaw, Channel::OperatorApi));
        assert!(can_emit(Origin::OperatorRaw, Channel::OperatorLog));
        for ch in [Channel::Tenant, Channel::OperatorApi, Channel::OperatorLog] {
            assert!(can_emit(Origin::StaticLiteral, ch));
            assert!(can_emit(Origin::Scrubbed, ch));
        }
        assert_eq!(flow_join(Level::Public, Level::Public), Level::Public);
        assert_eq!(flow_join(Level::Public, Level::Operator), Level::Operator);
        assert_eq!(flow_join(Level::Operator, Level::Public), Level::Operator);
        assert_eq!(flow_join(Level::Operator, Level::Operator), Level::Operator);
        assert_eq!(downgrade(Origin::OperatorRaw, false), Origin::OperatorRaw);
        assert_eq!(downgrade(Origin::OperatorRaw, true), Origin::Scrubbed);
        assert!(can_emit_to_tenant(downgrade(Origin::OperatorRaw, true)));
    }
}
