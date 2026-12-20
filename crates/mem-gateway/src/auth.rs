//! Authentication + authorization for the gateway.
//!
//! Two trust roots:
//!   * **OIDC** (production): the webapp BFF forwards the user's id_token; we
//!     independently verify it (iss + aud + exp, RS256) against the authority's
//!     JWKS. This is the only way in once OIDC is configured — the gateway fails
//!     closed on any unverified request.
//!   * **dev-auth** (bootstrap only): `x-dev-sub` header, gated behind
//!     `MEM_GATEWAY_ALLOW_DEV_AUTH=1` and ignored entirely once OIDC is on.
//!
//! Once a `sub` is established and looked up in the control plane, we mint an
//! in-process [`CapabilityGrant`] from the membership role and run every
//! operation through the same `grant.check()` the MCP server uses — so the HTTP
//! and MCP surfaces share one authorization primitive.

use ed25519_dalek::SigningKey;
use mem_authz::{CapabilityGrant, PolicyProfile, ResourceScope};

use crate::control::{Membership, Role};

/// Derive the gateway's stable ed25519 key from `MEM_GATEWAY_ASSERTER_SEED`
/// (blake3 → 32 bytes). Used both to sign minted grants and as the write
/// asserter; keeping it stable keeps signatures verifiable across restarts.
pub fn signing_key_from_seed(seed: &str) -> SigningKey {
    let digest = blake3::hash(seed.as_bytes());
    SigningKey::from_bytes(digest.as_bytes())
}

fn policy_for(role: Role) -> PolicyProfile {
    match role {
        Role::OrgOwner => PolicyProfile::Maintainer,
        Role::Admin => PolicyProfile::Operator,
        Role::Member => PolicyProfile::Guided,
        Role::ReadOnly => PolicyProfile::ReadOnly,
    }
}

/// Normalize a control-plane scope id to the resource id the routes check.
/// `"*"` stays a wildcard; an already-qualified `"repo:.../memory"` passes
/// through; a bare tenant name (`"citrate-chain"`) is expanded — so humans can
/// author `control.json` with plain repo names.
fn normalize_resource(id: &str) -> String {
    if id == "*" || id.starts_with("repo:") {
        id.to_string()
    } else {
        repo_resource(id)
    }
}

fn resources_for(m: &Membership) -> Vec<ResourceScope> {
    match m.role {
        // Owner/Admin implicitly hold the whole Org.
        Role::OrgOwner | Role::Admin => vec![ResourceScope {
            resource_id: "*".into(),
            can_read: true,
            can_write: true,
        }],
        Role::Member => m
            .scopes
            .iter()
            .map(|s| ResourceScope {
                resource_id: normalize_resource(&s.resource_id),
                can_read: s.can_read,
                can_write: s.can_write,
            })
            .collect(),
        // ReadOnly: same scopes, write forced off.
        Role::ReadOnly => m
            .scopes
            .iter()
            .map(|s| ResourceScope {
                resource_id: normalize_resource(&s.resource_id),
                can_read: s.can_read,
                can_write: false,
            })
            .collect(),
    }
}

/// Mint a signed, short-lived in-process grant for a verified principal. The
/// signature uses the gateway key so the grant is well-formed (verifiable) even
/// though it never leaves the process.
pub fn mint_grant(
    sk: &SigningKey,
    issuer: &str,
    m: &Membership,
    now_ms: u64,
    ttl_ms: u64,
) -> CapabilityGrant {
    let mut grant = CapabilityGrant {
        id: format!("gw:{}:{}", m.org, now_ms),
        issuer: issuer.to_string(),
        recipient: m.sub.clone(),
        allowed_resources: resources_for(m),
        policy: policy_for(m.role),
        expires_at_ms: now_ms.saturating_add(ttl_ms),
        revoked: false,
        delegation_chain: Vec::new(),
        issuer_pubkey: Vec::new(),
        signature: Vec::new(),
    };
    grant.sign_with(sk);
    grant
}

/// Resource id convention shared with the MCP surface: a repo tenant maps to
/// `repo:<tenant>/memory`; Org-wide operations check `*`.
pub fn repo_resource(tenant: &str) -> String {
    format!("repo:{tenant}/memory")
}

// ---------------------------------------------------------------------------
// OIDC + connect-token verification (needs jsonwebtoken → server feature only).
// ---------------------------------------------------------------------------

#[cfg(feature = "server")]
mod verify {
    use std::collections::HashMap;

    use jsonwebtoken::{
        decode, decode_header, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation,
    };
    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    #[derive(Debug, Error)]
    pub enum AuthError {
        #[error("jwks parse: {0}")]
        Jwks(String),
        #[error("no usable RSA verifying key in JWKS")]
        NoKeys,
        #[error("token rejected: {0}")]
        Token(String),
        #[error("no key matches token kid")]
        NoMatchingKey,
        /// CONSUMER-VERIFIERS: this build pins no identity ML-DSA-65 key, so every token is
        /// refused (`crate::identity_pq_pin::IDENTITY_PQ_PIN` is empty).
        #[error("this build pins no identity ML-DSA-65 key; every identity token is refused")]
        PqNotPinned,
        /// CONSUMER-VERIFIERS: the ML-DSA-65 half is missing, malformed, from an unpinned key, or
        /// does not verify (no RSA-only path).
        #[error("the identity token's ML-DSA-65 half is missing or does not verify")]
        PqRejected,
    }

    /// The smallest RSA modulus an identity key may have (identity #80: RSA-3072).
    pub const RSA_MIN_BITS: usize = 3072;

    fn rsa_modulus_bits(n_b64url: &str) -> usize {
        use base64::Engine as _;
        let Ok(n) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(n_b64url) else {
            return 0;
        };
        match n.iter().position(|b| *b != 0) {
            None => 0,
            Some(i) => (n.len() - i - 1) * 8 + (8 - n[i].leading_zeros() as usize),
        }
    }

    #[derive(Debug, Deserialize)]
    struct Claims {
        sub: String,
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        email_verified: Option<bool>,
        #[serde(default)]
        wallet_address: Option<String>,
    }

    /// The verified identity of a caller — richer than a bare `sub`. `email` and
    /// `wallet_address` are surfaced so the gateway can JIT-provision an
    /// allowlisted teammate on first login (a human's opaque `sub` is unknown
    /// until then). `email` is only trustworthy for authorization when
    /// `email_verified` is true.
    #[derive(Debug, Clone)]
    pub struct Principal {
        pub sub: String,
        pub email: Option<String>,
        pub email_verified: bool,
        pub wallet_address: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct Jwk {
        kty: String,
        #[serde(default)]
        kid: Option<String>,
        #[serde(default)]
        n: Option<String>,
        #[serde(default)]
        e: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct JwkSet {
        keys: Vec<Jwk>,
    }

    /// Verifies RS256 id_tokens against a fixed JWKS (no startup network fetch by
    /// design — rotate by redeploying the file).
    ///
    /// CONSUMER-VERIFIERS: every token must also carry its ML-DSA-65 half, verified under the
    /// identity key pinned in this build (`pins`); RSA keys under 3072 bits are not loaded.
    pub struct OidcVerifier {
        issuer: String,
        audience: String,
        pins: Result<citrate_pqc::jws::PqPinSet, citrate_pqc::jws::JwsError>,
        by_kid: HashMap<String, DecodingKey>,
        // Keys with no `kid` — tried when a token carries no/unknown kid.
        anonymous: Vec<DecodingKey>,
    }

    impl OidcVerifier {
        /// The production verifier: the RSA keys from `jwks_json` and the identity ML-DSA-65 pin
        /// compiled into this build. An empty pin still builds (so the gateway starts and says
        /// why), but every token is then refused with [`AuthError::PqNotPinned`].
        pub fn from_jwks(issuer: &str, audience: &str, jwks_json: &str) -> Result<Self, AuthError> {
            Self::from_jwks_and_pin(
                issuer,
                audience,
                jwks_json,
                crate::identity_pq_pin::IDENTITY_PQ_PIN,
            )
        }

        /// Whether this build pins an identity ML-DSA-65 key (for the startup log).
        pub fn pq_pinned(&self) -> bool {
            self.pins.is_ok()
        }

        /// As [`Self::from_jwks`], with an explicit pin string (tests; production passes the
        /// compiled constant).
        pub fn from_jwks_and_pin(
            issuer: &str,
            audience: &str,
            jwks_json: &str,
            pin: &str,
        ) -> Result<Self, AuthError> {
            let set: JwkSet =
                serde_json::from_str(jwks_json).map_err(|e| AuthError::Jwks(e.to_string()))?;
            let mut by_kid = HashMap::new();
            let mut anonymous = Vec::new();
            for k in set.keys {
                if k.kty != "RSA" {
                    continue;
                }
                let (n, e) = match (k.n.as_deref(), k.e.as_deref()) {
                    (Some(n), Some(e)) => (n, e),
                    _ => continue,
                };
                // CONSUMER-VERIFIERS: identity signs with RSA-3072; a smaller key is not loaded.
                if rsa_modulus_bits(n) < RSA_MIN_BITS {
                    continue;
                }
                let key = DecodingKey::from_rsa_components(n, e)
                    .map_err(|e| AuthError::Jwks(e.to_string()))?;
                match k.kid {
                    Some(kid) => {
                        by_kid.insert(kid, key);
                    }
                    None => anonymous.push(key),
                }
            }
            if by_kid.is_empty() && anonymous.is_empty() {
                return Err(AuthError::NoKeys);
            }
            Ok(OidcVerifier {
                issuer: issuer.to_string(),
                audience: audience.to_string(),
                pins: citrate_pqc::jws::PqPinSet::parse(pin),
                by_kid,
                anonymous,
            })
        }

        fn validation(&self) -> Validation {
            let mut v = Validation::new(Algorithm::RS256);
            v.set_issuer(&[self.issuer.as_str()]);
            v.set_audience(&[self.audience.as_str()]);
            v.validate_exp = true;
            v
        }

        /// Verify a bearer token and its ML-DSA-65 half, returning the `sub` on success.
        pub fn verify(&self, token: &str, pq_sig: Option<&str>) -> Result<String, AuthError> {
            self.verify_principal(token, pq_sig).map(|p| p.sub)
        }

        /// Verify a bearer token, returning the full [`Principal`] (sub plus the
        /// email/wallet claims used for JIT provisioning) on success. Same
        /// verification as [`verify`] — RS256 pinned, issuer + audience + expiry
        /// enforced; the extra claims are read only after the signature checks out.
        ///
        /// CONSUMER-VERIFIERS: `pq_sig` (header `X-Citrate-PQ-Sig`) is the token's detached
        /// ML-DSA-65 half; it must verify under the pinned identity key, and the RS256 checks run
        /// on the same token in the same call. Missing, unpinned or failing: refused.
        pub fn verify_principal(
            &self,
            token: &str,
            pq_sig: Option<&str>,
        ) -> Result<Principal, AuthError> {
            use citrate_pqc::jws::{verify_dual_compact, JwsError};
            let pins = match &self.pins {
                Ok(p) => p,
                Err(JwsError::NotPinned) => return Err(AuthError::PqNotPinned),
                Err(_) => return Err(AuthError::PqRejected),
            };
            let pq_sig = pq_sig.ok_or(AuthError::PqRejected)?;
            let mut rs256_err = None;
            verify_dual_compact(token, pq_sig, pins, |t| {
                self.verify_rs256(t).map_err(|e| rs256_err = Some(e))
            })
            .map(|v| v.claims)
            .map_err(|_| rs256_err.unwrap_or(AuthError::PqRejected))
        }

        /// The RS256 half (the pre-CONSUMER-VERIFIERS checks); only reached through
        /// [`Self::verify_principal`].
        fn verify_rs256(&self, token: &str) -> Result<Principal, AuthError> {
            let header = decode_header(token).map_err(|e| AuthError::Token(e.to_string()))?;
            let validation = self.validation();

            // Prefer the key whose kid matches; otherwise try anonymous keys.
            let candidates: Vec<&DecodingKey> = match header.kid.as_deref() {
                Some(kid) => match self.by_kid.get(kid) {
                    Some(k) => vec![k],
                    None if !self.anonymous.is_empty() => self.anonymous.iter().collect(),
                    None => return Err(AuthError::NoMatchingKey),
                },
                None => {
                    let mut v: Vec<&DecodingKey> = self.anonymous.iter().collect();
                    v.extend(self.by_kid.values());
                    v
                }
            };

            let mut last = AuthError::NoMatchingKey;
            for key in candidates {
                match decode::<Claims>(token, key, &validation) {
                    Ok(data) => {
                        let c = data.claims;
                        return Ok(Principal {
                            sub: c.sub,
                            email: c.email,
                            email_verified: c.email_verified.unwrap_or(false),
                            wallet_address: c.wallet_address,
                        });
                    }
                    Err(e) => last = AuthError::Token(e.to_string()),
                }
            }
            Err(last)
        }
    }

    /// The scope/tenant attenuation a BYOM connect token declares. `verify` used
    /// to read ONLY `sub` and silently drop these, so the gateway minted the
    /// principal's FULL membership grant regardless of what the token claimed
    /// (MEM-B-008). They are now surfaced and INTERSECTED with the membership at
    /// use time (`http::attenuate_grant`).
    #[derive(Debug, Clone)]
    pub struct ConnectClaims {
        pub sub: String,
        /// Comma-separated scope minted into the token (e.g. `"read,propose"`).
        /// When present it attenuates the grant; absent → read-only (least
        /// privilege) so a legacy claimless token cannot silently grant write.
        pub scope: Option<String>,
        /// Tenants the token was scoped to; when present the grant is restricted to
        /// these repos (never widened beyond the membership).
        pub tenants: Option<Vec<String>>,
        /// PBA-L3c-032: the org the token was minted for. The BYOM handler refuses
        /// a token whose org is absent or is not this gateway's org.
        pub org: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct ConnectTokenClaims {
        sub: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        tenants: Option<Vec<String>>,
        #[serde(default)]
        org: Option<String>,
    }

    /// Verify a BYOM connect token (HS256, `MEM_CONNECT_SECRET`). Returns the
    /// token's `sub` AND its declared attenuation (`scope`/`tenants`) — the caller
    /// matches `sub` against the path `:sub` and intersects the attenuation with
    /// the principal's membership before using it (MEM-B-008).
    pub fn verify_connect_token(secret: &str, token: &str) -> Result<ConnectClaims, AuthError> {
        let key = DecodingKey::from_secret(secret.as_bytes());
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = true;
        // Connect tokens are gateway-minted; no iss/aud constraints here.
        validation.validate_aud = false;
        decode::<ConnectTokenClaims>(token, &key, &validation)
            .map(|d| ConnectClaims {
                sub: d.claims.sub,
                scope: d.claims.scope,
                tenants: d.claims.tenants,
                org: d.claims.org,
            })
            .map_err(|e| AuthError::Token(e.to_string()))
    }

    #[derive(Debug, Serialize)]
    struct MintClaims {
        sub: String,
        exp: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tenants: Vec<String>,
        /// PBA-L3c-032: org binding (always minted).
        org: String,
    }

    /// Mint an HS256 connect token for `sub`, carrying its declared `scope`/
    /// `tenants` attenuation, expiring `ttl_secs` after `now_secs`. Symmetric with
    /// [`verify_connect_token`] — signed with the same `MEM_CONNECT_SECRET`, so a
    /// token minted here verifies there. This is what lets a client trade a
    /// verified OIDC id_token for an agent token, so a user never handles a raw
    /// secret. The attenuation is honored at use time (MEM-B-008), so it is a real
    /// bound on the token, not a decorative label.
    pub fn mint_connect_token(
        secret: &str,
        org: &str,
        sub: &str,
        scope: Option<&str>,
        tenants: &[String],
        now_secs: usize,
        ttl_secs: usize,
    ) -> Result<String, AuthError> {
        let claims = MintClaims {
            sub: sub.to_string(),
            exp: now_secs.saturating_add(ttl_secs),
            scope: scope.map(|s| s.to_string()),
            tenants: tenants.to_vec(),
            org: org.to_string(),
        };
        encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .map_err(|e| AuthError::Token(e.to_string()))
    }
}

#[cfg(feature = "server")]
pub use verify::{mint_connect_token, verify_connect_token};
#[cfg(feature = "server")]
pub use verify::{AuthError, ConnectClaims, OidcVerifier, Principal};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Membership, Role, Scope};

    fn membership(role: Role, scopes: Vec<Scope>) -> Membership {
        Membership {
            sub: "sub-1".into(),
            org: "citrate-federation".into(),
            role,
            scopes,
            parent: None,
        }
    }

    #[cfg(feature = "server")]
    fn now_secs() -> usize {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as usize
    }

    #[cfg(feature = "server")]
    #[test]
    fn minted_connect_token_verifies_and_carries_sub_and_scope() {
        let secret = "connect-secret-xyz";
        // exp in the real future (jsonwebtoken validates exp against system time)
        let token = mint_connect_token(
            secret,
            "citrate-federation",
            "user-42",
            Some("read,propose"),
            &["citrate-landing".to_string()],
            now_secs(),
            3600,
        )
        .unwrap();
        let claims = verify_connect_token(secret, &token).unwrap();
        assert_eq!(claims.sub, "user-42");
        // MEM-B-008: the scope/tenants attenuation survives the round-trip (it used
        // to be silently dropped at verify).
        assert_eq!(claims.scope.as_deref(), Some("read,propose"));
        assert_eq!(
            claims.tenants.as_deref(),
            Some(&["citrate-landing".to_string()][..])
        );
        // PBA-L3c-032: the org binding survives the round-trip too.
        assert_eq!(claims.org.as_deref(), Some("citrate-federation"));
        // a different secret rejects it
        assert!(verify_connect_token("wrong-secret", &token).is_err());
    }

    #[cfg(feature = "server")]
    #[test]
    fn expired_connect_token_is_rejected() {
        let secret = "s";
        // minted well in the past (beyond jsonwebtoken's default 60s leeway)
        let token =
            mint_connect_token(secret, "org", "u", None, &[], now_secs() - 1000, 1).unwrap();
        assert!(verify_connect_token(secret, &token).is_err());
    }

    #[test]
    fn seed_key_is_deterministic() {
        let a = signing_key_from_seed("hunter2");
        let b = signing_key_from_seed("hunter2");
        assert_eq!(a.to_bytes(), b.to_bytes());
        let c = signing_key_from_seed("other");
        assert_ne!(a.to_bytes(), c.to_bytes());
    }

    #[test]
    fn owner_grant_is_wildcard_rw_and_verifies() {
        let sk = signing_key_from_seed("seed");
        let g = mint_grant(
            &sk,
            "https://auth.citrate.ai",
            &membership(Role::OrgOwner, vec![]),
            1000,
            60_000,
        );
        g.verify_signature().expect("minted grant must verify");
        assert!(g
            .check("repo:citrate-chain/memory", mem_authz::Op::Write, 1500)
            .is_ok());
        assert!(g.check("anything", mem_authz::Op::Read, 1500).is_ok());
    }

    /// The contributor shape the `@citrate.ai` domain rule provisions: a `Member`
    /// with `*` read+write mints a `Guided` grant, which writes (assert, propose)
    /// but is not a reviewer; `Admin` and `OrgOwner` are.
    #[test]
    fn member_contributes_but_only_admin_and_owner_review() {
        let sk = signing_key_from_seed("seed");
        let all = || {
            vec![Scope {
                resource_id: "*".into(),
                can_read: true,
                can_write: true,
            }]
        };
        let member = mint_grant(&sk, "iss", &membership(Role::Member, all()), 1000, 60_000);
        assert_eq!(member.policy, PolicyProfile::Guided);
        assert!(member
            .check("repo:citrate-chain/memory", mem_authz::Op::Write, 1500)
            .is_ok());
        assert!(!member.policy.can_confirm());
        for role in [Role::Admin, Role::OrgOwner] {
            let g = mint_grant(&sk, "iss", &membership(role, vec![]), 1000, 60_000);
            assert!(g.policy.can_confirm(), "{role:?}");
        }
        let ro = mint_grant(&sk, "iss", &membership(Role::ReadOnly, all()), 1000, 60_000);
        assert!(!ro.policy.can_confirm());
    }

    #[test]
    fn readonly_cannot_write() {
        let sk = signing_key_from_seed("seed");
        let m = membership(
            Role::ReadOnly,
            vec![Scope {
                resource_id: "citrate-chain".into(),
                can_read: true,
                can_write: true,
            }],
        );
        let g = mint_grant(&sk, "iss", &m, 1000, 60_000);
        // bare tenant name in the scope is normalized to the route resource id
        assert!(g
            .check("repo:citrate-chain/memory", mem_authz::Op::Read, 1500)
            .is_ok());
        assert!(g
            .check("repo:citrate-chain/memory", mem_authz::Op::Write, 1500)
            .is_err());
    }

    #[test]
    fn expired_grant_is_rejected() {
        let sk = signing_key_from_seed("seed");
        let g = mint_grant(
            &sk,
            "iss",
            &membership(Role::OrgOwner, vec![]),
            1000,
            60_000,
        );
        assert!(g.check("*", mem_authz::Op::Read, 1000 + 60_001).is_err());
    }

    // ---- CONSUMER-VERIFIERS (owner R3.5/R6.1/R7.7): dual-signed identity id_tokens ----

    #[cfg(feature = "server")]
    mod cv {
        use super::*;
        use base64::Engine as _;
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};

        const ISS: &str = "https://auth.citrate.ai";
        const AUD: &str = "memrizz";
        const PQ_KID: &str = "citrate-pq-test-1";
        /// A 2048-bit public modulus (below the RSA-3072 floor).
        const N_2048: &str = "tVzTISbU07XYc0TV4rl8C_Ub7dTZxHPqLJeUEC5_dn7FWEfT-79EhD_R6wVERQ6MZs7kfW_1CkGUV5HZTER6LWU2MeiaTnOMozjTXpoC8zGp5R3W1KSA80GQxZsn-YI-gKYG-SiElpzBEwbhYGjW6HlWLrP8CeYeBaE49lmYf_zbErdGA1QD26AO3NRH4DCZos64Tuk-1fCvJiNkPaAkwowl_cmmH9dmmusHkZ0XENr8Fx7PQji_PTzpQdobBOlAaMbnSPUomQiAWi0tc-6CzGyMhPt0hbQqexF5fD1zvbr5jrp9SmF_3CeDJegjhcKQ_RjvSNV5OigGYtLZ-YO7yw";

        fn b64() -> base64::engine::GeneralPurpose {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
        }

        fn jwks() -> String {
            let n = include_str!("testdata/oidc_test_rsa3072.n").trim();
            serde_json::json!({"keys": [{"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "rsa-1", "n": n, "e": "AQAB"}]}).to_string()
        }

        fn pq_key(seed: u8) -> (citrate_pqc::sig::PqSigningKey, Vec<u8>) {
            citrate_pqc::sig::PqSigningKey::from_seed(
                citrate_pqc::sig::PqSigAlg::MlDsa65,
                &[seed; 32],
            )
            .unwrap()
        }

        fn pin() -> String {
            format!("{PQ_KID}:{}", b64().encode(pq_key(0x5a).1))
        }

        fn verifier() -> OidcVerifier {
            OidcVerifier::from_jwks_and_pin(ISS, AUD, &jwks(), &pin()).unwrap()
        }

        fn id_token(sub: &str) -> String {
            let mut h = Header::new(Algorithm::RS256);
            h.kid = Some("rsa-1".into());
            h.typ = Some("JWT".into());
            let claims =
                serde_json::json!({"iss": ISS, "aud": AUD, "sub": sub, "exp": now_secs() + 600});
            let key = EncodingKey::from_rsa_pem(include_bytes!("testdata/oidc_test_rsa3072.pem"))
                .unwrap();
            encode(&h, &claims, &key).unwrap()
        }

        fn pq(token: &str, seed: u8) -> String {
            citrate_pqc::jws::cosign_compact(token, PQ_KID, &pq_key(seed).0, &mut rand_core::OsRng)
                .unwrap()
        }

        #[test]
        fn cv_a_dual_signed_token_verifies() {
            let t = id_token("user-1");
            let p = verifier()
                .verify_principal(&t, Some(&pq(&t, 0x5a)))
                .unwrap();
            assert_eq!(p.sub, "user-1");
            assert_eq!(
                verifier().verify(&t, Some(&pq(&t, 0x5a))).unwrap(),
                "user-1"
            );
        }

        #[test]
        fn cv_a_token_without_its_ml_dsa_half_is_refused() {
            let t = id_token("user-1");
            assert!(matches!(
                verifier().verify_principal(&t, None),
                Err(AuthError::PqRejected)
            ));
            assert!(matches!(
                verifier().verify_principal(&t, Some("")),
                Err(AuthError::PqRejected)
            ));
        }

        #[test]
        fn cv_an_unpinned_or_mismatched_ml_dsa_half_is_refused() {
            let t = id_token("user-1");
            assert!(verifier()
                .verify_principal(&t, Some(&pq(&t, 0x77)))
                .is_err());
            let other = id_token("attacker");
            assert!(verifier()
                .verify_principal(&other, Some(&pq(&t, 0x5a)))
                .is_err());
        }

        #[test]
        fn cv_an_empty_pin_refuses_every_token() {
            let v = OidcVerifier::from_jwks_and_pin(ISS, AUD, &jwks(), "").unwrap();
            assert!(!v.pq_pinned());
            let t = id_token("user-1");
            assert!(matches!(
                v.verify_principal(&t, Some(&pq(&t, 0x5a))),
                Err(AuthError::PqNotPinned)
            ));
        }

        #[test]
        fn cv_the_rs256_half_is_still_required() {
            let t = id_token("user-1");
            let mut parts: Vec<String> = t.split('.').map(String::from).collect();
            let mut sig = b64().decode(&parts[2]).unwrap();
            sig[0] ^= 1;
            parts[2] = b64().encode(sig);
            let forged = parts.join(".");
            assert!(verifier()
                .verify_principal(&forged, Some(&pq(&forged, 0x5a)))
                .is_err());
        }

        #[test]
        fn cv_rsa_keys_under_3072_bits_are_not_loaded() {
            let small = serde_json::json!({"keys": [{"kty": "RSA", "kid": "rsa-1", "n": N_2048, "e": "AQAB"}]}).to_string();
            assert!(matches!(
                OidcVerifier::from_jwks_and_pin(ISS, AUD, &small, &pin()),
                Err(AuthError::NoKeys)
            ));
        }

        #[test]
        fn cv_the_production_pin_is_empty_or_valid() {
            let v = OidcVerifier::from_jwks(ISS, AUD, &jwks()).unwrap();
            if !v.pq_pinned() {
                assert!(
                    crate::identity_pq_pin::IDENTITY_PQ_PIN.trim().is_empty(),
                    "a non-empty pin must parse"
                );
            }
        }

        /// The soak key sitting (2026-12-10, `ceremony_kind` soak) minted the identity ML-DSA-65
        /// token key. Source: `identity.pq_pin` of the sitting's outputs file (POST-import sha256
        /// baeb62b99b77c92d78b72b88ea59296efe4f9664bd98d937ef21bcc4159c81af). The gateway pins
        /// exactly that key: its kid, one key, 1952 bytes, SHA-256 of the key bytes.
        #[test]
        fn cv_the_build_pins_the_soak_sitting_identity_key() {
            use sha2::Digest as _;
            let v = OidcVerifier::from_jwks(ISS, AUD, &jwks()).unwrap();
            assert!(v.pq_pinned(), "the production pin parses");
            let pin = crate::identity_pq_pin::IDENTITY_PQ_PIN;
            let (kid, key) = pin.split_once(':').expect("<kid>:<base64url key>");
            assert_eq!(kid, "citrate-soak-pq-a1058a139f423782");
            assert!(!key.contains(','), "one key, no rotation successor");
            let key = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(key)
                .expect("base64url");
            assert_eq!(key.len(), 1952);
            assert_eq!(
                hex::encode(sha2::Sha256::digest(&key)),
                "a1058a139f423782aaa0ec14de950aba445a3dc7096c0023f3e00cb494fd8068"
            );
        }
    }
}
