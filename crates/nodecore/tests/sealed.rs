use nodecore::{sealed, Result};

#[test]
fn key_publication_is_private_and_reuses_the_existing_key() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("keys/node");
    let data = b"secret".to_vec();
    assert_eq!(sealed::key_file(&key, || Ok(data.clone()))?, Some(data.clone()));
    assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(sealed::key_file(&key, || panic!("the key already exists"))?, Some(data));
    Ok(())
}
