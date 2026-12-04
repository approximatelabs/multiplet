//! Token-bucket (tc tbf) config math wired from spec bandwidthMbps.

use network::bandwidth;

// ---- TBF parameters

#[test]
fn test_rate_is_megabits_per_second_in_bits() {
    assert_eq!(bandwidth::tbf_params(100.0).unwrap().rate_bps, 100_000_000);
    assert_eq!(bandwidth::tbf_params(2.5).unwrap().rate_bps, 2_500_000);
}

#[test]
fn test_burst_covers_one_kernel_tick_for_large_caps() {
    let p = bandwidth::tbf_params(100.0).unwrap();
    // 100 Mbit/s = 12.5 MB/s; one 100Hz tick accrues 125000 bytes.
    assert_eq!(p.burst_bytes, 125_000);
}

#[test]
fn test_burst_floors_at_two_mtus_for_tiny_caps() {
    // 0.1 Mbit/s would give a sub-MTU bucket; the floor keeps a frame passable.
    let p = bandwidth::tbf_params(0.1).unwrap();
    assert_eq!(p.burst_bytes, 2 * bandwidth::MTU);
}

#[test]
fn test_limit_accounts_for_latency_queue_plus_burst() {
    let p = bandwidth::tbf_params(80.0).unwrap();
    let rate_bytes = 80_000_000.0 / 8.0;
    let expected = (rate_bytes * 0.05 + p.burst_bytes as f64).round_ties_even() as u64;
    assert_eq!(p.limit_bytes, expected);
}

#[test]
fn test_nonpositive_or_nonfinite_rate_is_rejected() {
    for bad in [0.0, -5.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(bandwidth::tbf_params(bad).unwrap_err().underlying(), ::network::Error::Control(_) | ::network::Error::ControlWithCause(..) | ::network::Error::Capacity(_) | ::network::Error::CapacityWithCause(..)), "{bad}");
    }
}

// ---- Commands

#[test]
fn test_apply_command_shapes_the_named_tap() {
    let argv = bandwidth::apply_command("mtabc0001", 50.0).unwrap();
    assert_eq!(argv[..6], ["tc", "qdisc", "replace", "dev", "mtabc0001", "root"]);
    assert!(argv.contains(&"tbf".to_string()));
    assert!(argv.contains(&"50000000bit".to_string()));
    // rate/burst/latency must all be present for a valid tbf qdisc.
    for flag in ["rate", "burst", "latency"] {
        assert!(argv.contains(&flag.to_string()));
    }
}
