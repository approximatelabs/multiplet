//! Tests of `images::grow` (`image.sizeMiB`: an image's root disk grown past the
//! golden size before setup runs).

mod common;

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;

use common::imagesys::*;
use multiplet_disk::images::Images;

const MIB: u64 = 1024 * 1024;

fn set_up() -> Option<(tempfile::TempDir, PathBuf, Images)> {
    if !(which("mkfs.ext4") && which("resize2fs")) {
        eprintln!("skipped: needs e2fsprogs");
        return None;
    }
    let temp = scratch();
    let image = temp.path().join("root.ext4");
    assert!(Command::new("mkfs.ext4").args(["-q", "-F"]).arg(&image).arg("64M").status().unwrap().success());
    let (images, _sys) = images_over(FakeSys::default());
    Some((temp, image, images))
}

#[test]
fn test_grow_extends_the_filesystem_sparsely() {
    let Some((_temp, image, images)) = set_up() else { return };
    images.grow(&image, 256).unwrap();
    let st = std::fs::metadata(&image).unwrap();
    assert_eq!(st.len(), 256 * MIB);
    assert!(st.blocks() * 512 < 64 * MIB);
    let out = String::from_utf8_lossy(&Command::new("dumpe2fs").arg("-h").arg(&image).output().unwrap().stdout).into_owned();
    let field = |name: &str| -> u64 {
        out.lines().filter_map(|line| line.split_once(':')).find(|(key, _)| *key == name).unwrap().1.trim().parse().unwrap()
    };
    assert_eq!(field("Block count") * field("Block size"), 256 * MIB);
}

#[test]
fn test_grow_to_the_same_size_is_a_no_op_and_a_smaller_size_is_refused() {
    let Some((_temp, image, images)) = set_up() else { return };
    images.grow(&image, 64).unwrap();
    assert_eq!(std::fs::metadata(&image).unwrap().len(), 64 * MIB);
    assert!(images.grow(&image, 32).unwrap_err().is_control());
}
