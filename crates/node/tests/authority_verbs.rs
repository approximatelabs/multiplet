use std::collections::{BTreeMap, BTreeSet};

#[test]
fn test_every_controller_verb_is_classified() {
    use nodecore::lifecycle_authority as authority;

    let classes: BTreeMap<_, _> = authority::VERBS.iter().copied().collect();
    for verb in controller::READ_ONLY {
        assert_eq!(
            classes.get(verb),
            Some(&authority::Class::Read),
            "read-only verb {verb} must be classified as READ"
        );
    }

    let source = include_str!("../../controller/src/controller/upkeep.rs");
    let table = source
        .split_once("pub fn verbs(")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    let arms = regex::Regex::new(r#"(?m)^\s*"([^"]+)"\s*=>"#).unwrap();
    let mut verbs = BTreeSet::new();
    for m in arms.captures_iter(table) {
        let name = m.get(1).unwrap().as_str();
        assert!(controller::verbs(name).is_some(), "missing verb {name}");
        verbs.insert(name);
    }
    assert_eq!(
        classes.keys().copied().collect::<BTreeSet<_>>(),
        verbs,
        "authority::VERBS must match controller::verbs()"
    );
}
