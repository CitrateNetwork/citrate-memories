//! L9-WP15 (owner PQ rule, AR-E15.7): an external key-encryption key (KEK) for the tenant keyring.
//!
//! Without a KEK every tenant key sits in clear in the `KEYS` column family next to the data it
//! protects, so a copy of the store directory reads by itself. With a KEK, each keyring entry
//! stores its tenant key wrapped (XChaCha20-Poly1305, a 256-bit key, a random 192-bit nonce) and
//! never in clear; the KEK lives outside the store (an owner-only file the host provides, for
//! example the OS-keyring key Core mints for the memory store). The keyring entry layout:
//!
//! ```text
//! {"gen": u32, "key": null, "wrapped": hex(nonce(24) || ct || tag(16))}
//! AAD = "citrate-memories keyring kek v1" || 0x00 || tenant || 0x00 || u32be(gen)
//! ```
//!
//! The AAD binds a wrapped key to its tenant and generation, so a wrapped key copied onto another
//! tenant or generation does not open. A store opened with a KEK re-wraps any entry still in clear
//! (an existing store upgrades on its first open with the KEK); a store whose entries are wrapped
//! refuses every tenant key when opened without its KEK (fail closed).
//!
//! Symmetric 256-bit wrapping is quantum-resistant for confidentiality; nothing classical wraps
//! the KEK here.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::StoreError;

/// The env var naming an owner-only file that holds the KEK (64 hex chars).
pub const KEK_FILE_ENV: &str = "CITRATE_MEM_KEK_FILE";
pub const KEK_LEN: usize = 32;
const NONCE_LEN: usize = 24;
const AAD_LABEL: &[u8] = b"citrate-memories keyring kek v1";
/// Largest KEK file read (64 hex chars plus whitespace).
const MAX_KEK_FILE: u64 = 4096;

fn aad(tenant: &str, gen: u32) -> Vec<u8> {
    let mut a = Vec::with_capacity(AAD_LABEL.len() + tenant.len() + 6);
    a.extend_from_slice(AAD_LABEL);
    a.push(0);
    a.extend_from_slice(tenant.as_bytes());
    a.push(0);
    a.extend_from_slice(&gen.to_be_bytes());
    a
}

/// Wrap a tenant key under the KEK, bound to (tenant, gen). Returns hex.
pub fn wrap(kek: &[u8; KEK_LEN], tenant: &str, gen: u32, key: &[u8]) -> Result<String, StoreError> {
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce).map_err(|e| StoreError::Crypto(format!("os rng: {e}")))?;
    let ct = XChaCha20Poly1305::new(kek.into())
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: key,
                aad: &aad(tenant, gen),
            },
        )
        .map_err(|_| StoreError::Crypto("keyring wrap failed".into()))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    Ok(hex::encode(out))
}

/// Unwrap a tenant key. Any mismatch (KEK, tenant, generation, a changed byte) is an error.
pub fn unwrap(
    kek: &[u8; KEK_LEN],
    tenant: &str,
    gen: u32,
    wrapped_hex: &str,
) -> Result<zeroize::Zeroizing<Vec<u8>>, StoreError> {
    let raw = hex::decode(wrapped_hex)
        .map_err(|e| StoreError::Crypto(format!("wrapped key hex: {e}")))?;
    if raw.len() < NONCE_LEN + 16 {
        return Err(StoreError::Crypto("wrapped key is too short".into()));
    }
    let (nonce, ct) = raw.split_at(NONCE_LEN);
    XChaCha20Poly1305::new(kek.into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: &aad(tenant, gen),
            },
        )
        .map(zeroize::Zeroizing::new)
        .map_err(|_| StoreError::Crypto("keyring entry does not open with this KEK".into()))
}

/// Read a KEK from an owner-only file of 64 hex chars. On Unix a file readable or writable by
/// group or others is refused, as the chain node does for its storage key file.
pub fn kek_from_file(
    path: &std::path::Path,
) -> Result<zeroize::Zeroizing<[u8; KEK_LEN]>, StoreError> {
    let meta = std::fs::metadata(path).map_err(|e| StoreError::Crypto(format!("KEK file: {e}")))?;
    if meta.len() > MAX_KEK_FILE {
        return Err(StoreError::Crypto("KEK file is too large".into()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(StoreError::Crypto(
                "KEK file must be owner-only (0600)".into(),
            ));
        }
    }
    let text = zeroize::Zeroizing::new(
        std::fs::read_to_string(path).map_err(|e| StoreError::Crypto(format!("KEK file: {e}")))?,
    );
    let bytes = zeroize::Zeroizing::new(
        hex::decode(text.trim()).map_err(|_| StoreError::Crypto("KEK file is not hex".into()))?,
    );
    let mut kek = zeroize::Zeroizing::new([0u8; KEK_LEN]);
    if bytes.len() != KEK_LEN {
        return Err(StoreError::Crypto("KEK must be 32 bytes".into()));
    }
    kek.copy_from_slice(&bytes);
    Ok(kek)
}

/// The KEK named by [`KEK_FILE_ENV`], or `None` when the variable is unset or empty.
pub fn kek_from_env() -> Result<Option<zeroize::Zeroizing<[u8; KEK_LEN]>>, StoreError> {
    match std::env::var_os(KEK_FILE_ENV) {
        Some(p) if !p.is_empty() => kek_from_file(std::path::Path::new(&p)).map(Some),
        _ => Ok(None),
    }
}

/// Derive a KEK from a host-held store key (the key Core keeps in the OS keyring and hands over as
/// `CITRATE_MEM_STORE_KEY_FILE`), domain-separated from every other use of that key. One-step KDF
/// of NIST SP 800-56C Rev. 2 (option 1, H = SHA-256): `SHA-256(u32be(1) || Z || FixedInfo)`, with
/// FixedInfo = [`DERIVE_LABEL`].
pub fn kek_from_store_key(store_key: &[u8]) -> zeroize::Zeroizing<[u8; KEK_LEN]> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(1u32.to_be_bytes());
    h.update(store_key);
    h.update(DERIVE_LABEL);
    let mut out = zeroize::Zeroizing::new([0u8; KEK_LEN]);
    out.copy_from_slice(&h.finalize());
    out
}

/// FixedInfo of [`kek_from_store_key`].
pub const DERIVE_LABEL: &[u8] = b"citrate-memories keyring kek v1 from store key";
