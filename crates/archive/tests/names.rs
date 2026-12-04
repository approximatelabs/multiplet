//! A run folder's file names in an archive: a checked-in version written by the packer
//! as it was before names were checked (`data/run-v1-names`) still restores and
//! compares, and the packer still writes what it wrote then.

use multiplet_archive::{reader::Archive, restore, runpack};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const FIXTURE: &str = "tests/data/run-v1-names";
const WORK: &str = "volumes/shared/vms/worker-0103/work";

/// Names the packer of the pinned version already wrote under their own name.
fn names() -> Vec<OsString> {
    [
        &b"print(\"a\", [1, 2])\nreturn {'b': (3,)}\n"[..],
        b"\n",
        b" leading and trailing space ",
        b"-rf",
        b"tab\there",
        b"\xff\xfe not utf-8",
        b"back\\slash",
        b"quote\"s and 'single'",
        &[b'n'; 255],
    ]
    .iter()
    .map(|name| OsString::from_vec(name.to_vec()))
    .collect()
}

/// The folder the fixture was packed from, with fixed times.
fn folder(root: &Path) {
    let work = root.join(WORK);
    fs::create_dir_all(root.join("agents")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(root.join("current.json"), br#"{"name":"names","phase":"stopped"}"#).unwrap();
    for (n, name) in names().iter().enumerate() {
        fs::write(work.join(name), format!("file {n}\n")).unwrap();
        fs::create_dir_all(work.join("dirs").join(name)).unwrap();
        fs::write(work.join("dirs").join(name).join(name), format!("nested {n}\n")).unwrap();
    }
    fs::create_dir_all(work.join("empty").join("\n")).unwrap();
    let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let times = fs::FileTimes::new().set_accessed(at).set_modified(at);
    let mut paths = Vec::new();
    multiplet_archive::runfolder::walk(root, &mut |p, e| panic!("{}: {e}", p.display()), &mut |dir, _, files| {
        paths.extend(files.iter().map(|f| dir.join(f)));
        paths.push(dir.to_owned());
        Ok(())
    })
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    for path in paths.iter().rev() {
        let mode = if path.is_dir() { 0o775 } else { 0o664 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        fs::File::open(path).unwrap().set_times(times).unwrap();
    }
}

fn pack(root: &Path, out: &Path) {
    runpack::pack(root, out, &runpack::Options::default(), &|| {}, |_, _, _, _, _| {
        Ok(runpack::Analysis { tokenizers: json!({}), models: json!({}) })
    })
    .unwrap();
}

/// What a version holds of the run folder: its entries outside the archive's own records.
fn run_entries(archive: &Path) -> Vec<Value> {
    let archive = Archive::open_local(archive).unwrap();
    archive.reader.entries("").map(Result::unwrap).filter(|e| !e["path"].as_str().unwrap().starts_with(".multiplet")).collect()
}

/// Files below `top`, by name relative to it, with their bytes.
fn listing(top: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    multiplet_archive::runfolder::walk(top, &mut |p, e| panic!("{}: {e}", p.display()), &mut |dir, _, files| {
        for file in files {
            let path = dir.join(file);
            found.push((path.strip_prefix(top).unwrap().to_owned(), fs::read(&path).unwrap()));
        }
        Ok(())
    })
    .unwrap();
    found.sort();
    found
}

/// Writes the fixture (run once, with the packer being pinned).
#[test]
#[ignore]
fn write_fixture() {
    let parent = tempfile::tempdir().unwrap();
    folder(&parent.path().join("run"));
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    assert!(!out.exists(), "{} exists", out.display());
    pack(&parent.path().join("run"), &out);
}

#[test]
fn the_packer_still_writes_the_pinned_entries() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("run");
    folder(&root);
    pack(&root, &parent.path().join("now"));
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    assert_eq!(run_entries(&parent.path().join("now")), run_entries(&fixture));
}

#[test]
fn a_pinned_version_gives_back_every_name_and_covers_what_it_gave() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    let archive = Archive::open_local(&fixture).unwrap();
    let parent = tempfile::tempdir().unwrap();
    let (source, restored) = (parent.path().join("source"), parent.path().join("restored"));
    folder(&source);
    fs::create_dir_all(&restored).unwrap();
    let entries = archive.reader.entries("").collect::<Result<Vec<_>, _>>().unwrap();
    restore::materialize(&restore::Direct, &archive.reader, &restored, &entries, &restore::Options::default()).unwrap();
    assert_eq!(listing(&restored.join(WORK)), listing(&source.join(WORK)));
    // A version holds no empty directory: the comparison names one it finds.
    fs::create_dir_all(restored.join(WORK).join("empty").join("\n")).unwrap();
    let (problems, empty, checked) =
        restore::covered(&archive.reader, &restored, &[PathBuf::from("volumes")], None).unwrap();
    assert_eq!(problems, Vec::<String>::new());
    assert_eq!(checked, 2 * names().len());
    assert_eq!(empty, [Path::new(WORK).join("empty").join("\n")]);
}

/// What a pack and a comparison do with what cannot be read (mode 000 as a non-root user).
#[test]
fn an_unreadable_directory_and_file_are_named_not_packed_and_never_covered() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 {
        return; // root reads mode 000
    }
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("run");
    let out = root.join("volumes/out/vms");
    fs::create_dir_all(root.join("agents")).unwrap();
    fs::create_dir_all(out.join("rep-0006")).unwrap();
    fs::write(out.join("rep-0006/hidden.txt"), b"inside").unwrap();
    fs::write(out.join("locked.txt"), b"locked").unwrap();
    fs::write(out.join("kept.txt"), b"kept").unwrap();
    fs::write(root.join("current.json"), br#"{"name":"unreadable"}"#).unwrap();
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    mode(&out.join("rep-0006"), 0o000);
    mode(&out.join("locked.txt"), 0o000);
    let archive_path = parent.path().join("archive");
    let packed = runpack::pack(&root, &archive_path, &runpack::Options::default(), &|| {}, |_, _, _, _, _| {
        Ok(runpack::Analysis { tokenizers: json!({}), models: json!({}) })
    });
    let result = packed.map(|r| r["unreadable"].clone());
    let covered = Archive::open_local(&archive_path)
        .map(|archive| restore::covered(&archive.reader, &root, &[PathBuf::from("volumes")], None).map(|c| c.0));
    mode(&out.join("rep-0006"), 0o755);
    mode(&out.join("locked.txt"), 0o644);
    let unreadable = result.unwrap();
    let paths: Vec<_> = unreadable.as_array().unwrap().iter().map(|u| u["path"].as_str().unwrap().to_owned()).collect();
    assert_eq!(paths, ["volumes/out/vms/locked.txt", "volumes/out/vms/rep-0006"]);
    let problems = covered.unwrap().unwrap();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().all(|p| restore::unreadable(p)), "{problems:?}");
}
