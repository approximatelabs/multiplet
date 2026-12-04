//! Canonical JSON for receipts, fingerprints and persisted records.

/// Compact JSON with every object's keys sorted.
pub fn canonical_text(value: &impl serde::Serialize) -> crate::Result<String> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(serde_json::to_string(&value)?)
}

/// Round a finite float to `digits` decimal places.
pub fn round_decimals(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{:.*}", digits, x).parse().unwrap_or(x)
}
