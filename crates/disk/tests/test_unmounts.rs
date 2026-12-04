//! Tests of image unmount handling: an image build's leftover loop mount is
//! unmounted (never lazily: a busy one fails), and a refused unmount never masks
//! the build's own error.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use common::imagesys::*;
use multiplet_disk::errors::Error;
use serde_json::json;

#[test]
fn test_an_image_builds_leftover_loop_mount_is_unmounted_never_lazily() {
    let mount = Path::new("/w/images/x/mount");
    let (images, sys) = images_over(FakeSys::default());
    images.unmount(mount).unwrap(); // nothing mounted: nothing to do
    assert!(sys.calls.lock().unwrap().is_empty());
    sys.mounted.lock().unwrap().insert(mount.to_path_buf());
    set(&sys.unmount, Box::new(|path: &Path| {
        Err(Error::control(format!("umount failed (32): umount: {}: target is busy.", path.display())))
    }));
    let error = images.unmount(mount).unwrap_err();
    assert!(error.is_control() && error.to_string().contains("busy"), "{error:?}");
    assert_eq!(*sys.calls.lock().unwrap(), vec!["unmount /w/images/x/mount"]);
}

#[test]
fn test_an_image_build_never_stacks_a_loop_mount_and_a_refused_unmount_never_masks_its_error() {
    let temp = scratch();
    let base = temp.path();
    let golden = base.join("golden.ext4");
    std::fs::write(&golden, b"x").unwrap();
    let config = json!({"goldenImage": golden, "guestBoot": base.join("no-such-agent-boot"), "guestWatch": golden});
    let refused = Arc::new(Mutex::new(0));
    let (images, sys) = images_over(FakeSys::default());
    let count = refused.clone();
    set(&sys.unmount, Box::new(move |_: &Path| {
        *count.lock().unwrap() += 1;
        Err(Error::unavailable("an unmount is stuck in the kernel"))
    }));
    // the build's own failure, not the refused unmount
    let error = images.base_copy(&base.join("w"), "x", &config, None).unwrap_err();
    assert_eq!(error.errno(), Some(libc::ENOENT), "{error:?}");
    let mount = base.join("w/images/x/mount");
    assert_eq!(*sys.calls.lock().unwrap(), vec![format!("mount {}", mount.display()), format!("unmount {}", mount.display())]);
    assert_eq!(*refused.lock().unwrap(), 1);
    std::fs::remove_file(base.join("w/images/x/prepared.ext4")).unwrap();
    // still mounted: refused before any copy or mount
    assert!(images.base_copy(&base.join("w"), "x", &config, None).unwrap_err().is_unavailable());
    assert_eq!(sys.calls.lock().unwrap().len(), 3);
    assert_eq!(*refused.lock().unwrap(), 2);
    assert!(!base.join("w/images/x/prepared.ext4").exists());
}
