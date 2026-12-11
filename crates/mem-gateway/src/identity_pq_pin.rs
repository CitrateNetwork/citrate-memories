//! The identity authority's ML-DSA-65 token key, PINNED in this build (CONSUMER-VERIFIERS; owner
//! decisions 2026-12-08 round 6 item 1 and round 7 item 7).
//!
//! auth.citrate.ai signs every id_token twice (RS256 RSA-3072 + ML-DSA-65; citrate-identity
//! `docs/DUAL_SIGNED_TOKENS.md`). The gateway REQUIRES the ML-DSA-65 half (request header
//! `X-Citrate-PQ-Sig`, the detached `<protected>.<signature>`) and trusts only the key pinned here.
//!
//! Format (`citrate_pqc::jws`): `<kid>:<base64url ML-DSA-65 public key, 1952 bytes>`, optionally
//! `,<kid>:<key>` for one rotation successor. Filled at the soak key sitting (2026-12-15/16).
//! EMPTY means every identity token is refused (the gateway still starts; its OIDC routes answer
//! 401 and the startup log says why). No RSA-only fallback, no environment override.
//!
//! Pin location for the sitting: `citrate-memories crates/mem-gateway/src/identity_pq_pin.rs`
//! `IDENTITY_PQ_PIN`.

/// The pinned identity ML-DSA-65 key(s). Empty until the soak key sitting.
pub const IDENTITY_PQ_PIN: &str = "";
