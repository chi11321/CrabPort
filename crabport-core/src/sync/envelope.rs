//! End-to-end encrypted, compressed sync snapshot envelope.
//!
//! Wire format (`CPS1`):
//! ```text
//! [magic: 4B = b"CPS1"]
//! [salt:  16B random]
//! [nonce: 12B random]
//! [ciphertext + 16B GCM tag: variable]
//! ```
//!
//! Key derivation: `PBKDF2-HMAC-SHA256(passphrase, salt, 200_000) -> 32B AES-256 key`.
//! Plaintext inside AES-256-GCM (with AAD = `b"CPS1"`) is raw-DEFLATE compressed JSON,
//! so S3 only ever stores opaque ciphertext and wrong passphrases fail AEAD
//! authentication cleanly without touching local state.

use std::io::{Read, Write};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;

use super::SyncError;

const MAGIC: &[u8; 4] = b"CPS1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = 4 + SALT_LEN + NONCE_LEN;
const PBKDF2_ITERS: u32 = 200_000;

fn derive_key(passphrase: &str, salt: &[u8; SALT_LEN]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, PBKDF2_ITERS, &mut key);
    key
}

/// Compress and end-to-end encrypt `plaintext` using `passphrase`.
pub fn seal(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::Config("sync passphrase is required".into()));
    }

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(plaintext)
        .map_err(|e| SyncError::Crypto(format!("compress failed: {e}")))?;
    let compressed = encoder
        .finish()
        .map_err(|e| SyncError::Crypto(format!("compress finish failed: {e}")))?;

    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut salt).map_err(|e| SyncError::Crypto(format!("rng failed: {e}")))?;
    getrandom::fill(&mut nonce_bytes)
        .map_err(|e| SyncError::Crypto(format!("rng failed: {e}")))?;

    let key = derive_key(passphrase, &salt);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| SyncError::Crypto("AES key init failed".into()))?;
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: &compressed,
                aad: MAGIC,
            },
        )
        .map_err(|e| SyncError::Crypto(format!("encrypt failed: {e}")))?;

    let mut out = Vec::with_capacity(HEADER_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Verify, decrypt, and decompress a `CPS1` envelope with `passphrase`.
pub fn open(blob: &[u8], passphrase: &str) -> Result<Vec<u8>, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::Config("sync passphrase is required".into()));
    }
    if blob.len() < HEADER_LEN + 16 {
        return Err(SyncError::Format("remote snapshot is truncated".into()));
    }
    if &blob[..4] != MAGIC {
        return Err(SyncError::Format(
            "remote object is not a valid CrabPort sync snapshot".into(),
        ));
    }

    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&blob[4..4 + SALT_LEN]);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&blob[4 + SALT_LEN..HEADER_LEN]);
    let ciphertext = &blob[HEADER_LEN..];

    let key = derive_key(passphrase, &salt);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| SyncError::Crypto("AES key init failed".into()))?;
    let nonce = Nonce::from(nonce_bytes);

    let compressed = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: ciphertext,
                aad: MAGIC,
            },
        )
        .map_err(|_| SyncError::WrongPassphrase)?;

    let mut decoder = DeflateDecoder::new(compressed.as_slice());
    let mut plaintext = Vec::new();
    decoder
        .read_to_end(&mut plaintext)
        .map_err(|e| SyncError::Format(format!("decompress failed: {e}")))?;
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open_roundtrip_and_rejects_wrong_passphrase() {
        let data = b"{\"version\":1,\"hosts\":[{\"name\":\"prod\"}]}";
        let sealed = seal(data, "super-secret-pass").expect("seal");
        assert!(sealed.starts_with(MAGIC));

        let opened = open(&sealed, "super-secret-pass").expect("open");
        assert_eq!(opened, data);

        let err = open(&sealed, "wrong-pass").unwrap_err();
        assert!(matches!(err, SyncError::WrongPassphrase));

        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(matches!(
            open(&tampered, "super-secret-pass"),
            Err(SyncError::WrongPassphrase)
        ));
    }
}
