//! Fleet networking, traffic isolation, and egress.

/// Convert command arguments to strings.
#[macro_export]
macro_rules! sv {
    ($($word:expr),* $(,)?) => {
        vec![$($word.to_string()),*]
    };
}

pub mod bandwidth;
pub mod deps;
pub mod effects;
pub mod egress;
pub mod error;
pub mod harness_egress;
pub mod ip;
pub mod mp_addon;
pub mod native_proxy;
mod proxy_http;
mod proxy_relay;
mod proxy_tls;
pub mod network;
mod files;
mod lenient;
pub mod policy;
pub mod record;
pub mod ports;
pub mod text;
pub mod wireguard;

pub use effects::RunOpts;
pub use error::{Error, Result};
