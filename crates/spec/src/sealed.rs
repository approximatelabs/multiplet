//! Sealed values, as the node API carries them (node/api/SPEC.md "Secrets").
//!
//! A control plane seals a fleet's secret to the receiving node's X25519 public key, bound to
//! `<fleet>/<name>`; only that node opens it, and only for that fleet and name. The box is
//! `mps1 | ephemeral public key (32) | nonce (12) | AES-256-GCM ciphertext and tag`, its key
//! derived from the X25519 shared secret with HMAC-SHA256. Values at rest (`v1:` text) use the
//! same AES-GCM with the bound as associated data. Both sides call these functions; neither
//! has its own copy. Pure: keys come in as bytes, randomness through [`Entropy`].
use crate::{Error, Result};
use base64::{
    alphabet,
    engine::{general_purpose::STANDARD, DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    Engine,
};
use openssl::{
    derive::Deriver,
    hash::MessageDigest,
    pkey::{Id, PKey, Private},
    sign::Signer,
    symm::{decrypt_aead, encrypt_aead, Cipher},
};

/// The first bytes of every sealed box.
pub const BOX: &[u8] = b"mps1";

fn bad(s: &str) -> Error {
    Error::new("Unsealable", s)
}
fn crypto(e: openssl::error::ErrorStack) -> Error {
    Error::new("InvalidValue", e.to_string())
}

/// Standard or URL-safe base64, with or without padding.
pub fn b64decode(text: &str) -> Result<Vec<u8>> {
    const ANY: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let text: String = text
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    ANY.decode(text).map_err(|e| Error::new("Error", e.to_string()))
}

/// Where random bytes come from (the system, or a test's fixed bytes).
pub trait Entropy {
    fn bytes(&self, n: usize) -> Result<Vec<u8>>;
}
pub struct SystemEntropy;
impl Entropy for SystemEntropy {
    fn bytes(&self, n: usize) -> Result<Vec<u8>> {
        let mut v = vec![0; n];
        getrandom::getrandom(&mut v).map_err(|e| Error::new("IoError", e.to_string()))?;
        Ok(v)
    }
}

fn cipher(key: &[u8]) -> Result<Cipher> {
    match key.len() {
        16 => Ok(Cipher::aes_128_gcm()),
        24 => Ok(Cipher::aes_192_gcm()),
        32 => Ok(Cipher::aes_256_gcm()),
        _ => Err(Error::new("InvalidValue", "AESGCM key must be 128, 192, or 256 bits.")),
    }
}
/// AES-GCM over `value` with `bound` as associated data; the tag follows the ciphertext.
pub fn encrypt(key: &[u8], nonce: &[u8], value: &str, bound: &str) -> Result<Vec<u8>> {
    let mut tag = [0; 16];
    let mut ct = encrypt_aead(cipher(key)?, key, Some(nonce), bound.as_bytes(), value.as_bytes(), &mut tag)
        .map_err(crypto)?;
    ct.extend(tag);
    Ok(ct)
}
pub fn decrypt(key: &[u8], nonce: &[u8], ct: &[u8], bound: &str) -> Result<String> {
    let cipher = cipher(key)?;
    let invalid_tag = || Error::new("InvalidTag", "");
    if ct.len() < 16 || nonce.is_empty() {
        return Err(invalid_tag());
    }
    let (data, tag) = ct.split_at(ct.len() - 16);
    let bytes = decrypt_aead(cipher, key, Some(nonce), bound.as_bytes(), data, tag).map_err(|_| invalid_tag())?;
    String::from_utf8(bytes).map_err(|e| Error::new("InvalidValue", e.to_string()))
}

/// A new X25519 private key, raw (32 bytes).
pub fn new_private_key() -> Result<Vec<u8>> {
    PKey::generate_x25519().and_then(|k| k.raw_private_key()).map_err(crypto)
}
fn private_key(raw: &[u8]) -> Result<PKey<Private>> {
    PKey::private_key_from_raw_bytes(raw, Id::X25519)
        .map_err(|_| Error::new("InvalidValue", "An X25519 private key is 32 bytes long"))
}
/// The public key (standard base64) a control plane seals to, of a raw private key.
pub fn public_key(private: &[u8]) -> Result<String> {
    Ok(STANDARD.encode(private_key(private)?.raw_public_key().map_err(crypto)?))
}

fn box_key(private: &PKey<Private>, peer: &[u8], ephemeral: &[u8], recipient: &[u8], bound: &str) -> Result<Vec<u8>> {
    let public = PKey::public_key_from_raw_bytes(peer, Id::X25519).map_err(crypto)?;
    let mut d = Deriver::new(private).map_err(crypto)?;
    d.set_peer(&public).map_err(crypto)?;
    let shared = d.derive_to_vec().map_err(|_| Error::new("InvalidValue", "Error computing shared key."))?;
    let hmac = |key: &[u8], data: &[u8]| -> Result<Vec<u8>> {
        let k = PKey::hmac(key).map_err(crypto)?;
        let mut s = Signer::new(MessageDigest::sha256(), &k).map_err(crypto)?;
        s.sign_oneshot_to_vec(data).map_err(crypto)
    };
    let prk = hmac(&[ephemeral, recipient].concat(), &shared)?;
    hmac(&prk, &[b"multiplet secret ".as_slice(), bound.as_bytes(), &[1]].concat())
}
/// `value` sealed to the node whose public key is `recipient_b64`, bound to `bound`.
pub fn seal_box(recipient_b64: &str, value: &str, bound: &str) -> Result<Vec<u8>> {
    seal_box_with(recipient_b64, value, bound, &SystemEntropy)
}
pub fn seal_box_with(recipient_b64: &str, value: &str, bound: &str, entropy: &dyn Entropy) -> Result<Vec<u8>> {
    let invalid_key = |e: Error| bad("the node's secrets key is not an X25519 public key").during(e, true);
    let recipient = b64decode(recipient_b64).map_err(invalid_key)?;
    if recipient.len() != 32 {
        return Err(invalid_key(Error::new("InvalidValue", "An X25519 public key is 32 bytes long")));
    }
    let mine = PKey::private_key_from_raw_bytes(&entropy.bytes(32)?, Id::X25519).map_err(crypto)?;
    let ephemeral = mine.raw_public_key().map_err(crypto)?;
    let nonce = entropy.bytes(12)?;
    let key = box_key(&mine, &recipient, &ephemeral, &recipient, bound)?;
    Ok([BOX, &ephemeral, &nonce, &encrypt(&key, &nonce, value, bound)?].concat())
}
/// The value in a box sealed to the node with the raw private key `private`, bound to `bound`.
pub fn open_box(private: &[u8], data: &[u8], bound: &str) -> Result<String> {
    if !data.starts_with(BOX) || data.len() < 64 {
        return Err(bad("not a sealed value"));
    }
    let private = private_key(private)?;
    let peer = &data[4..36];
    let recipient = private.raw_public_key().map_err(crypto)?;
    box_key(&private, peer, peer, &recipient, bound)
        .and_then(|key| decrypt(&key, &data[36..48], &data[48..], bound))
        .map_err(|e| bad("the value was not sealed for this node, fleet and name").during(e, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl Entropy for Fixed {
        fn bytes(&self, n: usize) -> Result<Vec<u8>> {
            Ok((0..n as u8).map(|b| b.wrapping_mul(7).wrapping_add(1)).collect())
        }
    }

    #[test]
    fn a_box_opens_only_for_its_node_and_bound_and_its_bytes_do_not_change() {
        let node = [9u8; 32];
        let public = public_key(&node).unwrap();
        let sealed = seal_box_with(&public, "sk-secret", "fleet-a/key", &Fixed).unwrap();
        assert_eq!(&sealed[..4], BOX);
        assert_eq!(open_box(&node, &sealed, "fleet-a/key").unwrap(), "sk-secret");
        assert_eq!(open_box(&node, &sealed, "fleet-b/key").unwrap_err().kind, "Unsealable");
        assert!(open_box(&[8u8; 32], &sealed, "fleet-a/key").is_err());
        assert!(!sealed.windows(9).any(|part| part == b"sk-secret"));
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open_box(&node, &tampered, "fleet-a/key").is_err());
        // The format is the contract: a fixed key, entropy and value seal to these bytes.
        assert_eq!(STANDARD.encode(&sealed), GOLDEN);
    }
    const GOLDEN: &str = "bXBzMcj+yoG+GWzfLK3qvxPEkD12MtzklVqmi25dmt71TiYWAQgPFh0kKzI5QEdOXsWHXWl1CDFd6JGy03KuvCUV7/kgohld9Q==";
}
