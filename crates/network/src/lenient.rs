//! Whole numbers and nulls in records this node already has on disk.

use serde::Deserialize;
use serde::de::Deserializer;

/// A whole number that fits in `u32`. Null is absent.
pub fn opt_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    match kernel::lenient::opt_int(deserializer)? {
        None => Ok(None),
        Some(number) => u32::try_from(number).map(Some).map_err(|_| {
            serde::de::Error::custom(format!("integer out of range: {number}"))
        }),
    }
}

#[derive(Deserialize)]
struct Whole(#[serde(deserialize_with = "kernel::lenient::int")] i64);

/// A list of whole numbers. Null is an empty list.
pub fn i64_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<i64>, D::Error> {
    Ok(Option::<Vec<Whole>>::deserialize(deserializer)?.unwrap_or_default().into_iter().map(|n| n.0).collect())
}
