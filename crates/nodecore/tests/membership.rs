use nodecore::{
    authority::{self, Host, Scope, UsageView},
    control::{Permission, Snapshot},
    Result,
};
use serde_json::json;
use std::path::Path;

struct Published(Option<Snapshot>);
impl Host for Published {
    fn read_snapshot(&self, _: &Path) -> Result<Option<Snapshot>> {
        Ok(self.0.clone())
    }
    fn meter_view(&self, _: &Path, _: bool) -> Result<Option<UsageView>> {
        Ok(None)
    }
    fn request_pause(&self, _: &Path) -> Result<()> {
        unreachable!()
    }
}

fn base_snapshot(work: &Path) -> Snapshot {
    std::fs::create_dir_all(work).unwrap();
    serde_json::from_value(json!({"version":1,"mode":"managed","uid":"fleet-1","workspace":work,"generation":1,"epoch":2,
        "sequence":3,"requested":"running","effective":"running","constraints":[],"layout_digest":"a".repeat(64),
        "vms":["vm-0"],"bindings":{"agent-0":"vm-0"},"budget":{}}))
    .unwrap()
}

#[test]
fn test_gate_enforces_snapshot_permission_vm_and_agent_membership() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    let snap = base_snapshot(&work);
    let perm = snap.permission();
    let check = |scope: Scope, permission: Option<&Permission>| {
        authority::_check(&Published(Some(snap.clone())), &work, "start", permission, &scope)
    };
    let at = |vm: &str, agent: Option<&str>| Scope { vm: Some(vm.into()), agent: agent.map(Into::into), ..Scope::default() };

    // Without a snapshot: new work is refused, orphan cleanup is allowed.
    assert!(authority::_check(&Published(None), &work, "start", None, &Scope::default()).is_err());
    assert!(authority::_check(&Published(None), &work, "retire", None, &Scope::default()).is_ok());

    // Invalid permission is refused for non-cleanup work.
    let invalid = Permission::of(&json!({})).unwrap().unwrap();
    assert!(check(Scope::default(), Some(&invalid)).is_err());

    // Member VM is allowed; unknown VM is refused.
    assert!(check(at("vm-0", None), Some(&perm)).is_ok());
    assert!(check(at("vm-other", None), Some(&perm)).is_err());

    // Bound agent on its assigned VM is allowed; unbound agent or wrong VM binding is refused.
    assert!(check(at("vm-0", Some("agent-0")), Some(&perm)).is_ok());
    assert!(check(at("vm-other", Some("agent-0")), Some(&perm)).is_err());
    assert!(check(at("vm-0", Some("agent-other")), Some(&perm)).is_err());
}

/// A VM-scoped constraint blocks that VM only; a runtime one blocks the harness.
#[test]
fn test_scoped_constraints_block_their_target() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("projects/f");
    let mut snap = base_snapshot(&work);
    snap.vms.push("vm-1".into());
    snap.constraints = serde_json::from_value(json!([
        {"key":"recovery:vm:vm-1","owner":"recovery","cause":"recovery_exhausted","scope":"vm:vm-1","latched":true,"clear_authority":"recovery"},
        {"key":"recovery:runtime","owner":"recovery","cause":"recovery_exhausted","scope":"runtime","latched":true}
    ]))
    .unwrap();
    let perm = snap.permission();
    let host = Published(Some(snap));
    let at = |vm: &str| Scope { vm: Some(vm.into()), ..Scope::default() };
    assert!(authority::_check(&host, &work, "start", Some(&perm), &at("vm-0")).is_ok());
    let refused = authority::_check(&host, &work, "start", Some(&perm), &at("vm-1")).unwrap_err();
    assert_eq!(refused.class, "GateRefused");
    assert_eq!(refused.attrs.get("cause").unwrap(), "control_policy");
    assert_eq!(authority::_check(&host, &work, "harness", Some(&perm), &Scope::default()).unwrap_err().class, "GateRefused");
    assert!(authority::_check(&host, &work, "stop", Some(&perm), &at("vm-1")).is_ok());
}
