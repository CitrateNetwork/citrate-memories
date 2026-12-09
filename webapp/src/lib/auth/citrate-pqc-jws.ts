// @citrate/pqc-envelope jws: the verifier Citrate apps use for auth.citrate.ai's dual-signed
// tokens (CONSUMER-VERIFIERS; owner decisions 2026-12-08 round 3 item 5, round 6 item 1, round 7
// item 7). The TypeScript twin of the Rust `citrate_pqc::jws` module: same pin format, same
// golden (golden/jws-dual-v1.json), same refusals.
//
// A Citrate token is a compact RS256 JWS (the ordinary id_token, RSA >= 3072 bits) plus a
// detached ML-DSA-65 entry `<protected>.<signature>` (FIPS 204, pure, empty context) over
// `ASCII(protected || "." || payload)` with the compact token's payload segment (citrate-identity
// docs/DUAL_SIGNED_TOKENS.md). It arrives as `citrate_pq_sig` in the /token response,
// `assertion_pq` on the loopback, or the `X-Citrate-PQ-Sig` header.
//
// verifyDualCompact REQUIRES BOTH: RS256 under a key from the authority's JWKS (selected by kid,
// >= 3072 bits) AND ML-DSA-65 under a key PINNED in this build. The ML-DSA-65 key is never taken
// from /jwks (classical TLS). There is no classical-only path; an empty pin refuses everything.
// Claims (iss, aud, exp, nonce) are the caller's to check on the returned object, as before.
//
// Pin string (build time, variable CITRATE_IDENTITY_PQ_PIN):
//   <kid>:<base64url ML-DSA-65 public key, 1952 bytes>[,<kid>:<key>]   (at most 2 entries)
//
// NON-STANDARD: JOSE alg "ML-DSA-65" / kty "AKP" follow draft-ietf-cose-dilithium.
// Runtime: Node 24.7+ (node:crypto, OpenSSL 3.5 ML-DSA). No dependencies.
//
// Consumers that cannot take the package yet carry this file VERBATIM with its sha256 recorded
// next to it (citrate-federation manifest, CONSUMER-VERIFIERS note). Never edit a vendored copy.
import { createPublicKey, verify as nodeVerify, type JsonWebKey, type KeyObject } from "node:crypto";

export const PIN_ENV = "CITRATE_IDENTITY_PQ_PIN";
export const MAX_PINS = 2;
export const CLASSICAL_ALG = "RS256";
export const PQ_ALG = "ML-DSA-65";
export const RSA_MIN_BITS = 3072;
export const MLDSA65_PUBLIC_KEY_LEN = 1952;
export const MLDSA65_SIGNATURE_LEN = 3309;
const FORBIDDEN_HEADER_MEMBERS = ["jwk", "jku", "x5u", "x5c", "crit", "b64", "zip"];
const PQ_HEADER_MEMBERS = new Set(["alg", "kid", "typ"]);
const MAX_KID_LEN = 128;
const B64URL_RE = /^[A-Za-z0-9_-]*$/;
const KID_RE = /^[\x21-\x7e]+$/;

export type JwsErrorKind = "NotPinned" | "BadPin" | "Malformed" | "UnpinnedKey" | "Signature";

export class JwsError extends Error {
  readonly kind: JwsErrorKind;
  constructor(kind: JwsErrorKind, message: string) {
    super(message);
    this.kind = kind;
    this.name = "JwsError";
  }
}

const malformed = (why: string): never => {
  throw new JwsError("Malformed", `the identity token is malformed: ${why}`);
};
const badPin = (why: string): never => {
  throw new JwsError("BadPin", `the identity ML-DSA-65 pin is malformed: ${why}`);
};

/** One pinned identity ML-DSA-65 key. */
export interface PqPin {
  readonly kid: string;
  readonly publicKey: Buffer;
}

/** A published RSA JWK as /jwks serves it (other members ignored). */
export interface RsaJwk {
  kty: string;
  kid?: string;
  alg?: string;
  use?: string;
  n?: string;
  e?: string;
  [k: string]: unknown;
}

export interface VerifiedDual {
  claims: Record<string, unknown>;
  rsaKid: string;
  pqKid: string;
  typ: string | undefined;
}

/** Strict base64url without padding: canonical encodings only. */
function b64url(s: unknown): Buffer | null {
  if (typeof s !== "string" || !B64URL_RE.test(s)) return null;
  const b = Buffer.from(s, "base64url");
  return b.toString("base64url") === s ? b : null;
}

function validKid(k: unknown): k is string {
  return typeof k === "string" && k.length > 0 && k.length <= MAX_KID_LEN && KID_RE.test(k) && !/[,:]/.test(k);
}

/**
 * Parse a build-time pin string. Absent, empty or whitespace: NotPinned (every token is refused).
 * Anything not exactly `<kid>:<key>[,<kid>:<key>]` with 1952-byte keys: BadPin.
 */
export function parsePins(spec: string | undefined | null): PqPin[] {
  const s = (spec ?? "").trim();
  if (s.length === 0) {
    throw new JwsError(
      "NotPinned",
      `this build pins no identity ML-DSA-65 key (${PIN_ENV} was empty at build time); every identity token is refused`,
    );
  }
  const pins: PqPin[] = [];
  for (const raw of s.split(",")) {
    const entry = raw.trim();
    const i = entry.indexOf(":");
    if (i < 0) badPin("an entry is not <kid>:<key>");
    const kid = entry.slice(0, i);
    if (!validKid(kid)) badPin("a kid is empty, too long or not printable ASCII");
    const key = b64url(entry.slice(i + 1));
    if (!key) badPin("a key is not base64url");
    if (key!.length !== MLDSA65_PUBLIC_KEY_LEN) badPin("a key is not 1952 bytes (ML-DSA-65)");
    if (pins.some((p) => p.kid === kid)) badPin("a kid is pinned twice");
    pins.push(Object.freeze({ kid, publicKey: key! }));
    if (pins.length > MAX_PINS) badPin("more than two keys are pinned");
  }
  return pins;
}

function header(seg: string, what: string): Record<string, unknown> {
  const raw = b64url(seg);
  if (!raw || raw.length === 0) malformed(`${what} is not base64url`);
  let h: unknown;
  try {
    h = JSON.parse(raw!.toString("utf8"));
  } catch {
    malformed(`${what} is not JSON`);
  }
  if (!h || typeof h !== "object" || Array.isArray(h)) malformed(`${what} is not an object`);
  return h as Record<string, unknown>;
}

function bitLength(bytes: Buffer): number {
  let i = 0;
  while (i < bytes.length && bytes[i] === 0) i++;
  if (i === bytes.length) return 0;
  return (bytes.length - i - 1) * 8 + (32 - Math.clz32(bytes[i]!));
}

function rsaKeyFor(jwks: readonly RsaJwk[], kid: string): RsaJwk {
  const found = jwks.filter((k) => k && k.kid === kid);
  if (found.length !== 1) malformed(`the token names no single published RSA key "${kid}"`);
  const k = found[0]!;
  if (k.kty !== "RSA") malformed(`key "${kid}" is not RSA`);
  if (k.alg !== undefined && k.alg !== CLASSICAL_ALG) malformed(`key "${kid}" is not an RS256 key`);
  if (k.use !== undefined && k.use !== "sig") malformed(`key "${kid}" is not a signing key`);
  if ("d" in k || "p" in k) malformed(`key "${kid}" is published with private members`);
  return k;
}

/** The RSA public key for (n, e): canonical base64url, modulus of at least RSA_MIN_BITS. */
function rsaPublicKey(n: unknown, e: unknown): KeyObject {
  const nb = b64url(n);
  if (!nb || !b64url(e) || typeof e !== "string" || e.length === 0) malformed("the RSA key is incomplete");
  const bits = bitLength(nb!);
  if (bits < RSA_MIN_BITS) malformed(`the RSA key has ${bits} bits; at least ${RSA_MIN_BITS} are required`);
  try {
    return createPublicKey({ key: { kty: "RSA", n: n as string, e: e as string } as JsonWebKey, format: "jwk" });
  } catch {
    return malformed("the RSA key is malformed");
  }
}

/**
 * RS256 verify (RSASSA-PKCS1-v1_5 with SHA-256) through node:crypto under the RSA key (n, e),
 * base64url, at least RSA_MIN_BITS. A key under the floor or malformed throws JwsError("Malformed");
 * a bad signature is false. Exported for the Wycheproof vector test.
 */
export function rs256Verify(n: string, e: string, msg: Uint8Array, sig: Uint8Array): boolean {
  const key = rsaPublicKey(n, e);
  try {
    return nodeVerify("RSA-SHA256", msg, key, sig);
  } catch {
    return false;
  }
}

function mldsaKey(pk: Buffer): KeyObject {
  try {
    const key = createPublicKey({
      key: { kty: "AKP", alg: PQ_ALG, pub: pk.toString("base64url") } as unknown as JsonWebKey,
      format: "jwk",
    });
    if ((key.asymmetricKeyType as string | undefined) === "ml-dsa-65") return key;
  } catch {
    // fall through
  }
  throw new JwsError(
    "Signature",
    "this runtime has no ML-DSA-65 (Node 24.7+ with OpenSSL 3.5 is required) or the pinned key is invalid",
  );
}

/**
 * ML-DSA-65 verify (FIPS 204 Algorithm 3, pure, empty context) through node:crypto. Wrong
 * lengths are false; a runtime without ML-DSA-65 throws (fail closed). Exported for the
 * Wycheproof vector test.
 */
export function mldsa65Verify(pk: Uint8Array, msg: Uint8Array, sig: Uint8Array): boolean {
  if (pk.length !== MLDSA65_PUBLIC_KEY_LEN || sig.length !== MLDSA65_SIGNATURE_LEN) return false;
  // Any 1952 bytes decode under FIPS 204 pkDecode, so mldsaKey only fails without ML-DSA.
  const key = mldsaKey(Buffer.from(pk));
  try {
    return nodeVerify(null, msg, key, sig);
  } catch {
    return false;
  }
}

/**
 * Verify a Citrate dual-signed token: `compact` (the RS256 id_token or assertion) and
 * `pqDetached` (`citrate_pq_sig` / `assertion_pq` / `X-Citrate-PQ-Sig`). Both halves must verify:
 * RS256 under the JWKS key its kid names (>= 3072 bits), ML-DSA-65 under a PINNED key its kid
 * names. Throws JwsError otherwise. Returns the decoded claims for the caller's iss/aud/exp checks.
 */
export function verifyDualCompact(
  compact: unknown,
  pqDetached: unknown,
  opts: { pins: readonly PqPin[]; rsaJwks: { keys: readonly RsaJwk[] } | readonly RsaJwk[]; typ?: string },
): VerifiedDual {
  const pins = opts.pins;
  if (!Array.isArray(pins) || pins.length === 0) {
    throw new JwsError("NotPinned", `this build pins no identity ML-DSA-65 key (${PIN_ENV}); every identity token is refused`);
  }
  const keys = Array.isArray(opts.rsaJwks) ? opts.rsaJwks : (opts.rsaJwks as { keys?: unknown }).keys;
  if (!Array.isArray(keys)) malformed("the RSA key set is unreadable");

  const c = typeof compact === "string" ? compact.split(".") : [];
  if (c.length !== 3) malformed("the token is not a compact JWS");
  const p = typeof pqDetached === "string" ? pqDetached.split(".") : [];
  if (p.length !== 2) malformed("the ML-DSA-65 entry is not <protected>.<signature>");
  const [cProt, cPayload, cSig] = c as [string, string, string];
  const [pProt, pSig] = p as [string, string];

  const payload = b64url(cPayload);
  if (!payload) malformed("the payload is not base64url");
  const rsaSig = b64url(cSig);
  if (!rsaSig || rsaSig.length === 0) malformed("the RS256 signature is not base64url");

  const hRsa = header(cProt, "the RS256 header");
  for (const m of FORBIDDEN_HEADER_MEMBERS) {
    if (m in hRsa) malformed("a header carries jwk, jku, x5u, x5c, crit, b64 or zip");
  }
  if (hRsa.alg !== CLASSICAL_ALG) malformed("the classical signature is not RS256");
  if (!validKid(hRsa.kid)) malformed("a header names no valid kid");

  const hPq = header(pProt, "the ML-DSA-65 header");
  for (const m of Object.keys(hPq)) {
    if (!PQ_HEADER_MEMBERS.has(m)) malformed("the ML-DSA-65 header carries a member other than alg, kid, typ");
  }
  if (hPq.alg !== PQ_ALG) malformed("the second signature is not ML-DSA-65");
  if (hPq.typ !== hRsa.typ) malformed("the two signatures disagree on typ");
  if (opts.typ !== undefined && hRsa.typ !== opts.typ) malformed("the token has the wrong typ");
  if (!validKid(hPq.kid)) malformed("a header names no valid kid");
  const pin = pins.find((x) => x.kid === hPq.kid);
  if (!pin) throw new JwsError("UnpinnedKey", "the token's ML-DSA-65 key is not the identity key pinned in this build");
  const pqSig = b64url(pSig);
  if (!pqSig) malformed("the ML-DSA-65 signature is not base64url");
  if (pqSig!.length !== MLDSA65_SIGNATURE_LEN) malformed("the ML-DSA-65 signature is not 3309 bytes");

  const jRsa = rsaKeyFor(keys as RsaJwk[], hRsa.kid as string);
  rsaPublicKey(jRsa.n, jRsa.e); // refuse an undersized or malformed key before any verify
  const kPq = mldsaKey(pin.publicKey);

  // Evaluate both before deciding, so the time taken does not say which half failed.
  const rsaOk = rs256Verify(jRsa.n as string, jRsa.e as string, Buffer.from(`${cProt}.${cPayload}`, "ascii"), rsaSig!);
  let pqOk = false;
  try {
    pqOk = nodeVerify(null, Buffer.from(`${pProt}.${cPayload}`, "ascii"), kPq, pqSig!);
  } catch {
    pqOk = false;
  }
  if (!(rsaOk && pqOk)) {
    throw new JwsError("Signature", "the identity token does not verify under both RS256 and ML-DSA-65");
  }
  let claims: unknown;
  try {
    claims = JSON.parse(payload!.toString("utf8"));
  } catch {
    malformed("the payload is not JSON");
  }
  if (!claims || typeof claims !== "object" || Array.isArray(claims)) malformed("the payload is not a claims object");
  return {
    claims: claims as Record<string, unknown>,
    rsaKid: hRsa.kid as string,
    pqKid: hPq.kid as string,
    typ: typeof hRsa.typ === "string" ? hRsa.typ : undefined,
  };
}
