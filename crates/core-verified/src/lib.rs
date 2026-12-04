//! Pure, dependency-free state machines of Multiplet's core, proved with Verus.
//!
//! Each module holds the executable functions the product calls and, under
//! `cfg(verus_keep_ghost)` (set only when Verus checks the crate), their specifications
//! and proofs. Every executable function carries `ensures r == spec_…(…)`, so the code
//! that runs is the code the theorems are about. `verify.sh` runs the proofs;
//! `cargo test` runs them too when Verus is installed and skips them, saying so, when not.

pub mod fleet_phase;
pub mod visibility;
