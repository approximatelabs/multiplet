//! NFS identities in the guest boot arguments.

use resources::vms::config::nfs_client_identity;

mod nfs_identity_tests {
    use super::*;

    use serde_json::{Value, json};
    use std::path::Path;

    fn config(uid: &str, id: &str, slot: usize, extra: &str) -> resources::vms::Result<resources::vms::FirecrackerConfig> {
        let vm = serde_json::from_value(json!({"id":id,"vcpu":1,"memoryMiB":256,"network":{"internet":false}})).unwrap();
        let address = serde_json::from_value(json!({"ip":format!("10.{slot}.2.21"),"gateway":format!("10.{slot}.2.1"),"mac":"02:00:00:00:00:01","tap":"t0"})).unwrap();
        let platform = resources::vms::Platform::parse(&json!({"kernel":"/k","extraBootArgs":extra})).unwrap();
        resources::vms::config::firecracker_config(uid, &vm, &address, &platform, Path::new("/same/image"), None, None, None, &[], &Default::default())
    }

    fn boot(uid: &str, id: &str, slot: usize) -> String {
        let config = config(uid,id,slot,"").unwrap();
        let ids: Vec<_> = config.boot_source.boot_args.split_whitespace()
            .filter_map(|arg| arg.strip_prefix("nfs.nfs4_unique_id=")).collect();
        assert_eq!(ids.len(),1);
        ids[0].into()
    }

    #[test]
    fn test_same_vm_name_and_image_in_different_fleets_do_not_collide() {
        assert_ne!(boot("fleet-a", "a-0269",148), boot("fleet-b", "a-0269",148));
    }

    #[test]
    fn test_identity_survives_address_reallocation_and_cold_resume() {
        assert_eq!(boot("fleet-a", "a-0269",148), boot("fleet-a","a-0269",128));
        assert_eq!(boot("fleet-a", "a-0269",148), boot("fleet-a", "a-0269",148));
    }

    /// Distinct VMs, and names that concatenate alike, get distinct identities.
    #[test]
    fn test_distinct_vms_and_ambiguous_concatenations_do_not_collide() {
        assert_ne!(boot("fleet-a", "a-0269",148), boot("fleet-a", "a-0270",148));
        assert_ne!(nfs_client_identity("ab", "c").unwrap(), nfs_client_identity("a", "bc").unwrap());
    }

    #[test]
    fn test_identifier_cannot_inject_kernel_arguments() {
        let identity = nfs_client_identity("fleet with space", "vm=bad").unwrap();
        assert!(identity.starts_with("mpt-") && identity.len() == 36 && identity[4..].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')), "{identity}");
        assert!(serde_json::from_value::<resources::vms::VmSpec>(json!({"id": Value::Null, "memoryMiB": 256})).is_err());
        for (uid, name) in [("", "vm"), ("fleet", "")] {
            assert!(nfs_client_identity(uid, name).unwrap_err().is_control());
        }
    }

    #[test]
    fn test_global_boot_option_cannot_reintroduce_a_shared_identity() {
        for arg in ["nfs.nfs4_unique_id=shared", "quiet nfs.nfs4-unique-id=shared", "nfs.nfs4_unique_id"] {
            let error = config("fleet-a","a-0269",148,arg).unwrap_err();
            assert!(error.is_control() && error.message.contains("NFS identity"));
        }
    }
}

mod nfs_identity_length_tests {
    use super::*;

    #[test]
    fn test_identity_fits_the_kernel_parameter_limit() {
        // Linux refuses string module parameters over 63 characters.
        assert!(nfs_client_identity(&"f".repeat(40), "agent-2047").unwrap().len() <= 63);
    }
}
