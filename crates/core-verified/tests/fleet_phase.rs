use core_verified::fleet_phase::*;

#[test]
fn phase_words_round_trip() {
    for p in Phase::ALL {
        assert_eq!(Phase::parse(p.as_str()), Some(p));
    }
    assert_eq!(Phase::parse("paused"), None);
}

#[test]
fn unknown_records_are_errors() {
    let head = Head { effective: Effective::Running, cleanup_pending: false };
    let record = Record { head: Some(head), observed: Observed::Stopped, job: None, prepared: true };
    assert_eq!(phase(Record { head: None, ..record }), Err(PhaseError::NoHead));
    assert_eq!(phase(Record { head: Some(Head { effective: Effective::Unknown, ..head }), ..record }), Err(PhaseError::Unknown));
    assert_eq!(phase(Record { job: Some(Job::Unknown), ..record }), Err(PhaseError::Unknown));
    assert_eq!(phase(record), Ok(Phase::Queued));
}
