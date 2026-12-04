use hostbase::doc::{Value, DocExt};

#[test]
fn signed_counts_accept_both_bounds_and_refuse_overflow() {
    for bound in [i64::MIN, i64::MAX] {
        assert_eq!(Value::from(bound).to_int().unwrap(), bound);
        assert_eq!(Value::from(bound.to_string()).to_int().unwrap(), bound);
    }
    for text in ["9223372036854775808", "-9223372036854775809", "1e200"] {
        let count: Value = serde_json::from_str(text).unwrap();
        assert_eq!(count.to_int().unwrap_err().class, "Overflow");
    }
    assert_eq!(Value::from(" -1_2 ").to_int().unwrap(), -12);
    assert_eq!(Value::from(-3.75).to_int().unwrap(), -3);
}
