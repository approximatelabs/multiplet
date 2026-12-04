//! Raw Ed25519 seeds and public keys. Private keys use PKCS#8 PEM.
use kernel::{Error, Result};
use multiplet_spec::sealed::{b64decode, Entropy, SystemEntropy};
use base64::{engine::general_purpose::STANDARD, Engine};
use openssl::{
    pkey::{Id, PKey, Private},
    sign::{Signer, Verifier},
};
const PKCS8_PREFIX: &[u8] = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";
fn seed_key(seed: &[u8]) -> Result<PKey<Private>> {
    if seed.len() != 32 {
        return Err(Error::invalid("an Ed25519 private key seed is 32 bytes"));
    }
    PKey::private_key_from_raw_bytes(seed, Id::ED25519).map_err(|e| Error::invalid(e.to_string()))
}
pub fn public_from_seed(seed: &[u8]) -> Result<Vec<u8>> {
    seed_key(seed)?
        .raw_public_key()
        .map_err(|e| Error::invalid(e.to_string()))
}
pub fn sign(seed: &[u8], message: &[u8]) -> Result<Vec<u8>> {
    let key = seed_key(seed)?;
    Signer::new_without_digest(&key)
        .and_then(|mut s| s.sign_oneshot_to_vec(message))
        .map_err(|e| Error::invalid(e.to_string()))
}
pub fn verifier(public: &[u8]) -> Result<impl Fn(&[u8], &[u8]) -> bool> {
    let key = PKey::public_key_from_raw_bytes(public, Id::ED25519)
        .map_err(|_| Error::invalid("An Ed25519 public key is 32 bytes long"))?;
    Ok(move |message: &[u8], signature: &[u8]| {
        Verifier::new_without_digest(&key)
            .and_then(|mut v| v.verify_oneshot(signature, message))
            .unwrap_or(false)
    })
}
pub fn verify(public: &[u8], message: &[u8], signature: &[u8]) -> bool {
    verifier(public).is_ok_and(|check| check(message, signature))
}
pub fn generate_seed() -> Result<Vec<u8>> {
    SystemEntropy.bytes(32).map_err(|e| Error::other(e.message))
}
fn pem(label: &str, der: Vec<u8>) -> String {
    let body = STANDARD.encode(der);
    let lines = body
        .as_bytes()
        .chunks(64)
        .map(|s| std::str::from_utf8(s).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    format!("-----BEGIN {label}-----\n{lines}\n-----END {label}-----\n")
}
pub fn private_pem(seed: &[u8]) -> String {
    pem("PRIVATE KEY", [PKCS8_PREFIX, seed].concat())
}
pub fn load_private(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    if text.starts_with("-----BEGIN") {
        let b64: String = text
            .lines()
            .filter(|s| !s.is_empty() && !s.starts_with("-----"))
            .collect();
        let der = b64decode(&b64).map_err(|e| Error::invalid(e.message))?;
        if der.len() != PKCS8_PREFIX.len() + 32 || !der.starts_with(PKCS8_PREFIX) {
            return Err(Error::invalid("not an Ed25519 private key"));
        }
        return Ok(der[PKCS8_PREFIX.len()..].into());
    }
    let raw = b64decode(text).map_err(|e| Error::invalid(e.message))?;
    if raw.len() != 32 {
        return Err(Error::invalid(
            "expected PEM or base64url of a raw 32-byte private key",
        ));
    }
    Ok(raw)
}
