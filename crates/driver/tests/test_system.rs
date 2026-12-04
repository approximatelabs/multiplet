use driver::{doc, system};
use std::{fs, path::Path};

#[test]
fn atomic_json_replaces_complete_records_and_keeps_the_old_record_on_error() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("record.json");
    system::atomic_json(&target, &serde_json::json!({"count": 1})).unwrap();
    let replacement = serde_json::json!({"count": 2, "name": "é"});
    system::atomic_json(&target, &replacement).unwrap();
    assert_eq!(
        doc::loads(&fs::read_to_string(&target).unwrap()).unwrap(),
        replacement
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn confined_writes_refuse_directory_symlinks_and_replace_file_symlinks() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("fleet");
    let outside = directory.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    let secret = outside.join("secret");
    fs::write(&secret, b"outside").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    std::os::unix::fs::symlink(&secret, root.join("result")).unwrap();
    let write =
        |path: &str| system::write_beneath(&root, Path::new(path), b"inside", true, None, 0o600);
    assert!(write("link/secret").is_err());
    assert!(write("../outside/secret").is_err());
    write("result").unwrap();
    assert_eq!(fs::read(root.join("result")).unwrap(), b"inside");
    assert_eq!(fs::read(secret).unwrap(), b"outside");
}

#[test]
fn lock_prevents_a_second_writer_until_release() {
    let directory = tempfile::tempdir().unwrap();
    let lock = directory.path().join("writer");
    let held = system::locked(&lock).unwrap();
    assert!(!system::try_flock(&lock).unwrap());
    drop(held);
    assert!(system::try_flock(&lock).unwrap());
}

/// The host's `alive`, on real processes: no identity, an exited pid, a live pid with
/// another start time or boot, and the live incarnation itself (with and without its boot).
#[test]
fn alive_answers_only_for_the_recorded_incarnation() {
    use driver::seam::Os as _;
    use kernel::process::Identity;
    let alive = |identity: Option<&Identity>| driver::driver::RealOs::default().alive(identity);
    let mut gone = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let exited = Identity::of(gone.id() as i64).unwrap();
    gone.kill().unwrap();
    gone.wait().unwrap();
    let mut sleeper = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let live = Identity::of(sleeper.id() as i64).unwrap();
    let answers = [
        alive(None),
        alive(Some(&exited)),
        alive(Some(&Identity { start_ticks: "1".into(), ..live.clone() })),
        alive(Some(&Identity { start_ticks: String::new(), ..live.clone() })),
        alive(Some(&Identity { boot_id: Some("another-boot".into()), ..live.clone() })),
        alive(Some(&Identity { boot_id: None, ..live.clone() })),
        alive(Some(&live)),
    ];
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    assert_eq!(answers, [false, false, false, false, false, true, true]);
}
