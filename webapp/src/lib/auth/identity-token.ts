/**
 * Identity-token verification (CONSUMER-VERIFIERS, owner R6.1/R7.7).
 *
 * auth.citrate.ai signs every identity token twice (citrate-identity
 * docs/DUAL_SIGNED_TOKENS.md): the id_token is an ordinary compact RS256 JWS
 * (RSA-3072), and the /token response carries `citrate_pq_sig`, a detached
 * ML-DSA-65 entry `<protected>.<signature>` over the same payload. This module
 * REQUIRES BOTH halves through the vendored citrate-pqc verifier:
 *
 *  - RS256 under the authority's JWKS key named by kid (fetched from
 *    OIDC_JWKS_URL; RSA keys only, at least 3072 bits),
 *  - ML-DSA-65 under the key PINNED in this build (IDENTITY_PQ_PIN). The
 *    ML-DSA-65 key is never taken from /jwks. An empty pin refuses every token
 *    (JwsError "NotPinned"); there is no env override and no RSA-only fallback.
 *
 * Then the claim checks Memrizz always made (iss, aud, exp, nbf, and the
 * nonce where the caller has one) run on the verified claims.
 *
 * Data source (Rule 7): the authority's JWKS document at OIDC_JWKS_URL for the
 * RSA keys; the committed pin constant for the ML-DSA-65 key.
 */
import { JwsError, parsePins, verifyDualCompact, type PqPin, type RsaJwk } from "./citrate-pqc-jws";
import { IDENTITY_PQ_PIN } from "./identity-pq-pin";

export interface IdentityExpectations {
  issuer: string;
  audience: string;
  jwksUrl: string;
  /** When set, the token's `nonce` claim must equal it. */
  nonce?: string;
  /** Seconds since the epoch (defaults to now). */
  now?: number;
}

/** A claim check failed on an otherwise dual-verified token. */
export class IdentityClaimError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "IdentityClaimError";
  }
}

/**
 * Server configuration for identity verification, or null when any part is
 * missing (fail closed: every token is refused until all three are set).
 */
export function identityConfig(
  env: Record<string, string | undefined> = process.env,
): { issuer: string; audience: string; jwksUrl: string } | null {
  const issuer = env.OIDC_ISSUER;
  const audience = env.OIDC_AUDIENCE;
  const jwksUrl = env.OIDC_JWKS_URL;
  if (!issuer || !audience || !jwksUrl) return null;
  return { issuer, audience, jwksUrl };
}

// --- JWKS (RSA keys only) ----------------------------------------------------

const JWKS_TTL_MS = 10 * 60_000;
const JWKS_REFETCH_COOLDOWN_MS = 30_000;
const jwksCache = new Map<string, { keys: RsaJwk[]; at: number }>();

function headerKid(compact: string): string | null {
  try {
    const h = JSON.parse(Buffer.from(compact.split(".")[0] ?? "", "base64url").toString("utf8"));
    return typeof h?.kid === "string" ? h.kid : null;
  } catch {
    return null;
  }
}

async function fetchJwks(url: string): Promise<RsaJwk[]> {
  let body: unknown;
  try {
    const res = await fetch(url, { cache: "no-store", signal: AbortSignal.timeout(5000) });
    if (!res.ok) throw new Error(`status ${res.status}`);
    body = await res.json();
  } catch {
    throw new Error("the identity JWKS could not be fetched");
  }
  const keys = (body as { keys?: unknown })?.keys;
  if (!Array.isArray(keys)) throw new Error("the identity JWKS has no keys array");
  return keys.filter((k): k is RsaJwk => !!k && typeof k === "object" && (k as RsaJwk).kty === "RSA");
}

/** The authority's RSA keys, cached; refetched (rate-limited) when the token's kid is unknown. */
async function rsaJwks(url: string, kid: string | null): Promise<RsaJwk[]> {
  const t = Date.now();
  const hit = jwksCache.get(url);
  const known = hit && kid !== null && hit.keys.some((k) => k.kid === kid);
  if (hit && t - hit.at < JWKS_TTL_MS && (known || t - hit.at < JWKS_REFETCH_COOLDOWN_MS)) {
    return hit.keys;
  }
  const keys = await fetchJwks(url);
  jwksCache.set(url, { keys, at: t });
  return keys;
}

// --- claims --------------------------------------------------------------------

/** The claim checks jose's jwtVerify made before (iss, aud, exp, nbf), plus the nonce. */
export function checkIdentityClaims(claims: Record<string, unknown>, e: IdentityExpectations): void {
  const now = e.now ?? Math.floor(Date.now() / 1000);
  if (claims.iss !== e.issuer) throw new IdentityClaimError("unexpected iss");
  const aud = claims.aud;
  const audOk = typeof aud === "string" ? aud === e.audience : Array.isArray(aud) && aud.includes(e.audience);
  if (!audOk) throw new IdentityClaimError("unexpected aud");
  if (typeof claims.exp !== "number" || !Number.isFinite(claims.exp)) {
    throw new IdentityClaimError("the identity token has no numeric exp");
  }
  if (claims.exp <= now) throw new IdentityClaimError("the identity token has expired");
  if (claims.nbf !== undefined && (typeof claims.nbf !== "number" || claims.nbf > now)) {
    throw new IdentityClaimError("the identity token is not yet valid (nbf)");
  }
  if (claims.iat !== undefined && typeof claims.iat !== "number") {
    throw new IdentityClaimError("the identity token has a non-numeric iat");
  }
  if (e.nonce !== undefined && claims.nonce !== e.nonce) {
    throw new IdentityClaimError("the identity token nonce does not match");
  }
}

// --- the verifier ----------------------------------------------------------------

/**
 * Verify an identity token: BOTH signatures, then the claims. Resolves to the
 * verified claims; throws JwsError / IdentityClaimError / Error otherwise.
 *
 * `pins` is a test seam only: production callers omit it and get the committed
 * IDENTITY_PQ_PIN (empty => JwsError "NotPinned" before any network call).
 */
export async function verifyIdentityToken(
  idToken: unknown,
  pqSig: unknown,
  expected: IdentityExpectations,
  pins: readonly PqPin[] = parsePins(IDENTITY_PQ_PIN),
): Promise<Record<string, unknown>> {
  if (typeof idToken !== "string" || idToken.length === 0) {
    throw new JwsError("Malformed", "the identity token is missing");
  }
  if (typeof pqSig !== "string" || pqSig.length === 0) {
    throw new JwsError("Malformed", "the ML-DSA-65 signature (citrate_pq_sig) is missing");
  }
  const keys = await rsaJwks(expected.jwksUrl, headerKid(idToken));
  const { claims } = verifyDualCompact(idToken, pqSig, { pins, rsaJwks: keys });
  checkIdentityClaims(claims, expected);
  return claims;
}

let warnedNotPinned = false;

/**
 * Log why an identity token was refused, server-side, without any token content
 * (JwsError and claim messages carry no token bytes). An empty pin is logged
 * once per process, since it refuses every request until the key sitting.
 */
export function logIdentityRefusal(where: string, e: unknown): void {
  if (e instanceof JwsError) {
    if (e.kind === "NotPinned") {
      if (warnedNotPinned) return;
      warnedNotPinned = true;
    }
    console.error(`[auth] identity token refused at ${where} (${e.kind}): ${e.message}`);
    return;
  }
  if (e instanceof IdentityClaimError) {
    console.error(`[auth] identity token refused at ${where} (claims): ${e.message}`);
    return;
  }
  const msg = e instanceof Error && /identity JWKS/.test(e.message) ? e.message : "verification failed";
  console.error(`[auth] identity token refused at ${where}: ${msg}`);
}
