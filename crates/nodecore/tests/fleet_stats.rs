use nodecore::fleet_stats::{canonical, STATE_CATEGORIES};

#[test]
fn raw_harness_states_map_onto_the_dashboard_categories() {
    for (raw, category) in [
        ("generate", "in_model"),
        ("queued_for_model", "queued_for_admission"),
        ("Shell", "tool"),
        ("running-tool", "tool"),
        (" wait ", "wait"),
        ("folding", "folding"),
        ("failed", "failed"),
        ("not resumable", "failed"),
        ("teleporting", "other"),
        ("", "other"),
    ] {
        assert_eq!(canonical(raw), category, "{raw}");
        assert!(STATE_CATEGORIES.contains(&category));
    }
}
