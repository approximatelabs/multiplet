//! UUIDv7 ids double as stable pagination cursors. The first sequence in a
//! millisecond leaves headroom. An exhausted sequence borrows the next millisecond.
use crate::errors::{Error, Result};
use std::sync::{LazyLock, Mutex};

pub trait Entropy {
    fn time(&self) -> Result<f64>;
    fn urandom(&self, buf: &mut [u8]) -> Result<()>;
}

pub struct System;

impl Entropy for System {
    fn time(&self) -> Result<f64> {
        Ok(multiplet_kernel::clock::wall_time())
    }
    fn urandom(&self, buf: &mut [u8]) -> Result<()> {
        getrandom::getrandom(buf).map_err(|e| Error::new("IoError", e.to_string()))
    }
}

#[derive(Default)]
pub struct Sequence {
    last: Mutex<(i64, u16)>,
}

impl Sequence {
    /// A new id at `now_ms` (the clock's time when None).
    pub fn uuid7(&self, now_ms: Option<i64>, source: &impl Entropy) -> Result<String> {
        let mut ms = match now_ms {
            Some(ms) => ms,
            None => (source.time()? * 1000.) as i64,
        };
        let seq;
        {
            let mut last = self.last.lock().unwrap();
            if ms <= last.0 {
                ms = last.0;
                if last.1 == 4095 {
                    ms += 1;
                    seq = 0
                } else {
                    seq = last.1 + 1
                }
            } else {
                let mut a = [0; 2];
                source.urandom(&mut a)?;
                seq = u16::from_be_bytes(a) & 0x3ff
            }
            *last = (ms, seq);
        }
        let mut tail = [0; 8];
        source.urandom(&mut tail)?;
        let stamp = (ms as u128) & 0xffff_ffff_ffff;
        let id = (stamp << 80) | (7 << 76) | ((seq as u128) << 64) | (2 << 62) | (u64::from_be_bytes(tail) as u128 & ((1 << 62) - 1));
        Ok(format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            id >> 96,
            (id >> 80) & 65535,
            (id >> 64) & 65535,
            (id >> 48) & 65535,
            id & 0xffff_ffff_ffff
        ))
    }
}

pub fn uuid7(now_ms: Option<i64>) -> Result<String> {
    static IDS: LazyLock<Sequence> = LazyLock::new(Sequence::default);
    IDS.uuid7(now_ms, &System)
}
