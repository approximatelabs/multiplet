//! Lenient readers for persisted state (`#[serde(deserialize_with = ...)]`): a file
//! written by an older version, by hand, or by a JSON writer that keeps whole numbers
//! as floats still reads. An integer field takes a whole finite float (`512.0`); a
//! field with a default takes an explicit null as that default. Anything else is
//! still refused, so the caller can say what it could not read.

use serde::de::{Deserialize, Deserializer, Error};
use serde_json::Value;

/// A signed integer, including a finite whole float in range.
pub fn whole(number: &serde_json::Number) -> Option<i64> {
    number.as_i64().or_else(|| {
        let f = number.as_f64()?;
        (f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64).then_some(f as i64)
    })
}

/// An integer, also written as a whole float.
pub fn int<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    integer(Value::deserialize(d)?)
}

fn integer<E: Error>(value: Value) -> Result<i64, E> {
    value.as_number().and_then(whole).ok_or_else(|| E::custom(format!("expected an integer, found {value}")))
}

/// An integer, also written as a whole float; null is 0.
pub fn int_or_zero<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    Ok(opt_int(d)?.unwrap_or_default())
}

/// An optional integer, also written as a whole float; null is None.
pub fn opt_int<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Option::<Value>::deserialize(d)?.map(integer).transpose()
}

/// Any value with a default; null is the default.
pub fn or_default<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[derive(Deserialize, Debug, PartialEq, Default)]
    #[serde(default)]
    struct S {
        #[serde(deserialize_with = "super::int_or_zero")]
        n: i64,
        #[serde(deserialize_with = "super::opt_int")]
        o: Option<i64>,
        #[serde(deserialize_with = "super::or_default")]
        f: f64,
        #[serde(deserialize_with = "super::or_default")]
        b: bool,
    }

    #[derive(Deserialize, Debug)]
    struct R {
        #[serde(deserialize_with = "super::int")]
        target: i64,
    }

    #[test]
    fn whole_floats_and_nulls_read() {
        let s: S = serde_json::from_str(r#"{"n": 512.0, "o": 7.0, "f": null, "b": null}"#).unwrap();
        assert_eq!(s, S { n: 512, o: Some(7), f: 0.0, b: false });
        let s: S = serde_json::from_str(r#"{"n": null, "o": null}"#).unwrap();
        assert_eq!(s, S::default());
        assert_eq!(serde_json::from_str::<R>(r#"{"target": 512.0}"#).unwrap().target, 512);
        assert_eq!(serde_json::from_str::<R>(r#"{"target": -3}"#).unwrap().target, -3);
    }

    #[test]
    fn fractions_and_other_types_are_refused() {
        assert!(serde_json::from_str::<R>(r#"{"target": 512.5}"#).is_err());
        assert!(serde_json::from_str::<R>(r#"{"target": "512"}"#).is_err());
        assert!(serde_json::from_str::<R>(r#"{"target": null}"#).is_err());
        assert!(serde_json::from_str::<R>(r#"{"target": 1e300}"#).is_err());
        assert!(serde_json::from_str::<S>(r#"{"n": 1.5}"#).is_err());
    }

    #[test]
    fn whole_reads_a_whole_float_and_nothing_else() {
        use serde_json::json;
        assert_eq!(json!(1000).as_number().and_then(super::whole), Some(1000));
        assert_eq!(json!(1000.0).as_number().and_then(super::whole), Some(1000));
        assert_eq!(json!(-2.0).as_number().and_then(super::whole), Some(-2));
        for refused in [json!(1000.5), json!("1000"), json!(null), json!(true), json!(1e300)] {
            assert_eq!(refused.as_number().and_then(super::whole), None, "{refused}");
        }
    }
}
