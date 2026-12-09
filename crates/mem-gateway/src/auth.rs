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
    pub struct OidcVerifier {
        issuer: String,
        audience: String,
        by_kid: HashMap<String, DecodingKey>,
        // Keys with no `kid` — tried when a token carries no/unknown kid.
        anonymous: Vec<DecodingKey>,
    }

    impl OidcVerifier {
        pub fn from_jwks(issuer: &str, audience: &str, jwks_json: &str) -> Result<Self, AuthError> {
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

        /// Verify a bearer token, returning the `sub` on success.
        pub fn verify(&self, token: &str) -> Result<String, AuthError> {
            self.verify_principal(token).map(|p| p.sub)
        }

        /// Verify a bearer token, returning the full [`Principal`] (sub plus the
        /// email/wallet claims used for JIT provisioning) on success. Same
        /// verification as [`verify`] — RS256 pinned, issuer + audience + expiry
        /// enforced; the extra claims are read only after the signature checks out.
        pub fn verify_principal(&self, token: &str) -> Result<Principal, AuthError> {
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
}
