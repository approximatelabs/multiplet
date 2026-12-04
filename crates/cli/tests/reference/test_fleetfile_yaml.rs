use super::*;
fn parse(text: &str) -> Result<Value> {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("fleet.yaml");
    fs::write(&p, text).unwrap();
    fleetfile::parse(&p)
}
#[test]
fn test_an_alias_bomb_is_refused_quickly() {
    let mut text=String::from("apiVersion: fleet/v1\nkind: Fleet\nspec:\n  command: work\n  agents: [{count: 1}]\n  apps:\n    judge:\n      config:\n        a0: &a0 [\"lol lol lol lol lol lol lol lol lol lol lol lol\"]\n");
    for n in 1..10 {
        text += &format!(
            "        a{n}: &a{n} [{}]\n",
            vec![format!("*a{}", n - 1); 9].join(", ")
        )
    }
    assert!(text.len() < 1200);
    let start = std::time::Instant::now();
    let e = parse(&text).unwrap_err();
    assert_eq!(e.class, "ClientError");
    assert!(start.elapsed().as_secs_f32() < 2.);
    assert!(e.message.contains("with its aliases written out the fleet file is more than 33,554,432 bytes (limit max_spec_bytes)"));
    assert_eq!(e.code, 2)
}
#[test]
fn test_an_alias_inside_the_node_it_names_is_refused() {
    assert!(
        parse("apiVersion: fleet/v1\nkind: Fleet\nspec: &s {command: work, again: *s}\n")
            .unwrap_err()
            .message
            .contains("a YAML alias refers to a node that contains it")
    )
}
#[test]
fn test_the_fleet_files_that_repeat_a_block_with_aliases_still_read() {
    for name in [
        "05-rival-teams-subnets.yaml",
        "13-judge-grader.yaml",
        "17-messaging-within-teams.yaml",
    ] {
        let text = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../node/tests/fleet_v1")
                .join(name),
        )
        .unwrap();
        let doc = parse(&text).unwrap();
        assert_eq!(doc["apiVersion"], "fleet/v1");
        if name.starts_with("17-") {
            for g in doc["spec"]["agents"].as_array().unwrap().iter().take(4) {
                assert_eq!(g["vm"], json!({"cpuQuota": 0.5, "memoryMiB": 2048}))
            }
        }
    }
}
