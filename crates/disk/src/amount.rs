//! Byte, inode and time amounts retain the numeric kind of their JSON record.

use std::cmp::Ordering;
use std::fmt;

use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::FromPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::Number;

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Amount(Number);

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Default for Amount {
    fn default() -> Self {
        amount(0)
    }
}

pub fn amount(integer: impl fmt::Display) -> Amount {
    Amount(Number::from_string_unchecked(integer.to_string()))
}

impl Amount {
    pub fn from_float(value: f64) -> Result<Self> {
        Number::from_f64(value).map(Self).ok_or_else(|| Error::Invalid("Quota calculation overflowed".into()))
    }

    pub fn as_float(&self) -> Result<f64> {
        self.0.as_f64().ok_or_else(|| Error::Invalid("Quota amount exceeds the floating point range".into()))
    }

    fn float(&self) -> Option<f64> {
        self.0.is_f64().then(|| self.0.as_f64()).flatten()
    }

    pub fn integer(&self) -> Result<BigInt> {
        match self.float() {
            Some(value) => Ok(BigInt::from_f64(value).expect("JSON floats are finite")),
            None => self.0.as_str().parse().map_err(|_| Error::Invalid(format!("Invalid quota amount {self}"))),
        }
    }

    pub fn cmp_int(&self, other: &BigInt) -> Result<Ordering> {
        let whole = self.integer()?;
        Ok(whole.cmp(other).then_with(|| {
            self.float().map_or(Ordering::Equal, |f| f.fract().partial_cmp(&0.0).unwrap())
        }))
    }

    pub fn compare(&self, other: &Self) -> Result<Ordering> {
        match (self.float(), other.float()) {
            (Some(a), Some(b)) => Ok(a.partial_cmp(&b).unwrap()),
            (None, Some(_)) => Ok(other.cmp_int(&self.integer()?)?.reverse()),
            _ => self.cmp_int(&other.integer()?),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Operation { Add, Subtract, Multiply, FloorDivide }

pub fn arithmetic(a: &Amount, op: Operation, b: &Amount) -> Result<Amount> {
    use Operation::*;

    if a.float().is_some() || b.float().is_some() {
        let (a, b) = (a.as_float()?, b.as_float()?);
        return Amount::from_float(match op {
            Add => a + b,
            Subtract => a - b,
            Multiply => a * b,
            FloorDivide => (a / b).floor(),
        });
    }
    let (a, b) = (a.integer()?, b.integer()?);
    Ok(amount(match op {
        Add => a + b,
        Subtract => a - b,
        Multiply => a * b,
        FloorDivide => a.div_floor(&b),
    }))
}

// Keep the first operand's numeric kind when the amounts compare equal.
pub fn extremum(a: Amount, b: Amount, maximum: bool) -> Result<Amount> {
    let order = b.compare(&a)?;
    Ok(if if maximum { order.is_gt() } else { order.is_lt() } { b } else { a })
}
