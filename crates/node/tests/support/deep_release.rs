use super::{make, receipt, run};
use serde_json::json;
use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

fn held_file(root: &Path) -> fs::File {
    let mut dir = fs::File::open(root).unwrap();
    let handle = |dir: &fs::File| PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let name = "d".repeat(200);
    for _ in 0..24 {
        let next = handle(&dir).join(&name);
        fs::create_dir(&next).unwrap();
        dir = fs::File::open(next).unwrap();
    }
    fs::File::create(handle(&dir).join("snapshot")).unwrap()
}

#[test]
fn an_open_file_beyond_the_proc_link_limit_protects_only_its_release() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("node");
    make(&root, "current", 1);
    make(&root, "unused", 2);
    let pinned = make(&root, "pinned", 3);
    receipt(run(&root, &["activate", "current"]));
    let outside = temp.path().join("workload");
    fs::create_dir(&outside).unwrap();
    let _workload = held_file(&outside);
    let file = held_file(&pinned);
    let gc = ["gc", "--keep", "0"];
    let result = receipt(run(&root, &gc));
    assert_eq!(result["removed"], json!(["unused"]));
    assert!(result["kept"]["pinned"]
        .as_str()
        .unwrap()
        .contains(&std::process::id().to_string()));
    drop(file);
    assert_eq!(receipt(run(&root, &gc))["removed"], json!(["pinned"]));
    assert!(outside.is_dir());
}
