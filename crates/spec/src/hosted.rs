//! TypeScript client contract for external consumers, emitted as one TypeScript module
//! (`spec/generated/contract.ts`, printed by `export-spec typescript`).
//!
//! External consumers need a subset of product limits, pricing units, and phase tables at
//! build time. Every value is defined elsewhere in this package (the limits registry, the
//! grammar, the pricing unit, the phases); this module only exports the ones a client needs.
use crate::limit_registry::default;

/// Product constants exported to TypeScript clients: name, value, and description.
pub fn mirrored() -> Vec<(&'static str, u64, &'static str)> {
    vec![
        ("STANDARD_CPU", crate::units::STANDARD_VCPU as u64, "The pricing unit: one standard agent VM's CPUs (crates/spec/src/units.rs)."),
        ("STANDARD_MEMORY_MIB", crate::units::STANDARD_MEMORY_MIB as u64, "The pricing unit: one standard agent VM's memory."),
        ("DEFAULT_LIFETIME_S", crate::fleet::DEFAULT_LIFETIME_SECONDS as u64, "Default lifetime when a fleet omits one."),
        ("MAX_COUNT", *crate::fleet::MAX_COUNT as u64, "Maximum agents and VMs per fleet."),
        ("MAX_BUILD_SETUP_S", default("max_build_setup_s"), "The longest an image build's setup may run (limit max_build_setup_s)."),
        ("MAX_CONCURRENT_BUILDS", default("max_concurrent_builds"), "Image builds one organization may have in flight (limit max_concurrent_builds)."),
    ]
}

/// `spec/generated/contract.ts`: the phase table and the numbers above.
pub fn typescript() -> String {
    let mut text = [
        "// GENERATED from crates/spec (phases.rs, hosted.rs): do not edit.",
        "// Regenerate: cargo run --quiet --locked -p multiplet-spec --bin export-spec -- typescript > spec/generated/contract.ts",
        "// Copies elsewhere are byte for byte, checked against the product commit they pin.",
        "",
        "// The fleet states, phases, stop reasons and resume refusals (crates/spec/src/phases.rs).",
        "",
    ]
    .join("\n");
    text.push_str(&crate::phases::typescript());
    text.push_str("\n// Client contract constants exported for external API clients.\n");
    for (name, value, note) in mirrored() {
        text.push_str(&format!("/** {note} */\nexport const {name} = {value};\n"));
    }
    text
}
