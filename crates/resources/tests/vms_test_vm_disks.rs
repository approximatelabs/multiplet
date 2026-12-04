//! Guest disk preparation arithmetic. Copies, publication and slot bounds run on
//! real VMs in the acceptance runs.

use resources::vms::disks;

#[test]
fn test_clone_timeout_grows_with_image_size() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    std::fs::File::create(&image).unwrap().set_len(16 * 1024 * 1024 * 1024).unwrap(); // sparse
    assert_eq!(disks::clone_timeout(&image).unwrap(), (120 + 15 * 16) as f64);
}
