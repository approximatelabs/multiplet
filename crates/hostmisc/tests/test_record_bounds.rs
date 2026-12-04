//! Each node record a fleet's agents can grow is bounded where it is written, well above
//! what busy fleets write.

use hostmisc::log_bounds;

#[test]
fn test_normal_fleets_stay_inside_the_bounds() {
    // The busiest connection log on a node: 84 MB; the largest command output: 1.3 MB,
    // and 99.9 % of 54,000 under 57 KB (log_bounds).
    assert!(log_bounds::LOG_SEGMENT_BYTES > 84_000_000);
    assert!(log_bounds::EXECUTION_TAIL_BYTES > 57_000);
    assert!(log_bounds::LOG_SEGMENTS_KEPT >= 2);
    assert!(log_bounds::CONTENT_BUDGET_BYTES >= 1 << 30);
}
