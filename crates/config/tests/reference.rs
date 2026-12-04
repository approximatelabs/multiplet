//! `docs/config-reference.md` is generated from the table: this test writes it when it
//! differs and fails, so a stale reference never passes.
use multiplet_config::{Reload, Scope, KEYS};

fn reference() -> String {
    let mut out = String::from(
        "# Configuration reference\n\n\
         Generated from `crates/config/src/table.rs` by `cargo test -p multiplet-config`; do not edit.\n\n\
         Every tunable is a key of the node's configuration store. `multiplet config list` shows each key's \
         value; `multiplet config set KEY VALUE --dry-run` shows which fleets a change would make wait, stop \
         or be refused, and without `--dry-run` commits it as a new version. `multiplet config history` and \
         `multiplet config rollback VERSION` undo a change. A value in a node's platform.json under a key's \
         old name is imported into the store once (shown below as *imported from*); platform.json otherwise \
         holds only paths, names, capacity, models and addresses.\n\n\
         *Applies*: **live** at the next read in every service; **next start** for fleets and VMs started \
         afterwards; **restart** when the reading service restarts (`config list` marks it pending). \
         *Set by*: **node** (the operator), \
         **org** (an organization's limits on a control plane), **fixed** (no layer; documented only).\n",
    );
    let mut section = "";
    for k in KEYS {
        let this = k.name.split('.').next().unwrap();
        if this != section {
            section = this;
            out += &format!("\n## `{section}`\n");
        }
        let scope = match k.scope { Scope::Node => "node", Scope::Org => "org", Scope::Fixed => "fixed" };
        let reload = match k.reload { Reload::Live => "live", Reload::NextStart => "next start", Reload::Restart => "restart" };
        out += &format!(
            "\n### `{}`\n\n{}\n\n- When to change: {}\n- Type `{}`, default `{}`, range `{}` {}; set by {scope}; applies {reload}.\n",
            k.name, k.effect, k.when, k.type_name(), k.default(), k.range(), k.unit
        );
        for (path, factor) in k.legacy {
            let scale = if *factor == 1.0 { String::new() } else { format!(" (times {factor})") };
            out += &format!("- Imported from platform.json `{path}`{scale}.\n");
        }
    }
    out
}

#[test]
fn the_reference_is_generated_from_the_table() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/config-reference.md");
    let text = reference();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        std::fs::write(&path, &text).unwrap();
        panic!("{} was stale and has been regenerated; run the test again", path.display());
    }
}

#[test]
fn every_key_is_documented_and_its_default_valid() {
    let mut names = std::collections::HashSet::new();
    for k in KEYS {
        assert!(names.insert(k.name), "{} twice", k.name);
        assert!(k.effect.len() > 20 && k.when.len() > 5, "{} needs its effect and when to change it", k.name);
        assert!(k.range() != "-" || k.min().is_none(), "{}", k.name);
        k.validate(&k.default()).unwrap_or_else(|e| panic!("default of {e}"));
    }
}
