/**
 * Auth-cookie plumbing (FUA-EXPLORER-04 lineage). The OIDC id/access tokens live
 * in httpOnly cookies — never in web storage, never readable by page script.
 * Shared by the /api/auth/session route (set/clear) and `verifySession` (read
 * fallback when no Authorization header is present).
 *
 * Web-standard Request/Headers only (no next/server import) so every piece is
 * unit-testable in the node vitest environment.
 */

/** httpOnly cookie carrying the OIDC ID token (the app's session credential). */
export const ID_COOKIE = "citrate_oidc_id";
/** httpOnly cookie carrying the authority access token (logout/userinfo). */
export const ACCESS_COOKIE = "citrate_oidc_access";

/**
 * CONSUMER-VERIFIERS: the id_token's detached ML-DSA-65 signature
 * (`citrate_pq_sig`, `<protected>.<signature>`, ~4.5 KB base64url) is over the
 * 4096-byte single-cookie limit, so it rides in two httpOnly cookies with the
 * id cookie's attributes and lifetime. verifySession needs both halves.
 */
export const PQ_COOKIE_0 = "citrate_oidc_pq_0";
export const PQ_COOKIE_1 = "citrate_oidc_pq_1";
/** Upper bound on a detached ML-DSA-65 entry (3309-byte signature is 4412 chars). */
const PQ_SIG_MAX = 6144;

/** Loose JWT shape check (three base64url segments, bounded size). */
export function looksLikeJwt(token: string): boolean {
  return (
    token.length > 0 &&
    token.length <= 8192 &&
    /^[\w-]+\.[\w-]+\.[\w-]*$/.test(token)
  );
}

/** Decode (NOT verify) a JWT payload. Verification stays in verifySession. */
export function decodeJwtPayload(jwt: string): Record<string, unknown> | null {
  try {
    const payload = jwt.split(".")[1];
    return JSON.parse(Buffer.from(payload, "base64url").toString("utf8"));
  } catch {
    return null;
  }
}

/** Read one cookie from a standard Request. */
export function cookieValue(req: Request, name: string): string | null {
  const header = req.headers.get("cookie");
  if (!header) return null;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq === -1) continue;
    if (part.slice(0, eq).trim() === name) {
      try {
        return decodeURIComponent(part.slice(eq + 1).trim()) || null;
      } catch {
        return part.slice(eq + 1).trim() || null;
      }
    }
  }
  return null;
}

/**
 * Serialize the httpOnly auth cookie. SameSite=Strict: the cookie rides only on
 * same-site requests (all the app's API fetches), never cross-site — the CSRF
 * mitigation for cookie auth. `Secure` outside dev.
 */
export function serializeAuthCookie(name: string, value: string, maxAge: number): string {
  const secure = process.env.NODE_ENV === "production" ? "; Secure" : "";
  return (
    `${name}=${encodeURIComponent(value)}; Path=/; HttpOnly; SameSite=Strict` +
    `; Max-Age=${Math.max(0, Math.floor(maxAge))}${secure}`
  );
}

/** Expire the cookie immediately (server-side logout). */
export function clearAuthCookie(name: string): string {
  const secure = process.env.NODE_ENV === "production" ? "; Secure" : "";
  return `${name}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0${secure}`;
}

/** Shape check for a detached ML-DSA-65 entry: `<protected>.<signature>`, base64url, bounded. */
export function looksLikePqSig(sig: unknown): sig is string {
  return (
    typeof sig === "string" &&
    sig.length > 0 &&
    sig.length <= PQ_SIG_MAX &&
    /^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(sig)
  );
}

/** Split the detached signature into the two cookie halves. */
export function splitPqSig(sig: string): [string, string] {
  const mid = Math.ceil(sig.length / 2);
  return [sig.slice(0, mid), sig.slice(mid)];
}

/** Set-Cookie headers for both halves (same attributes as the id cookie). */
export function pqSigCookies(sig: string, maxAge: number): string[] {
  const [a, b] = splitPqSig(sig);
  return [serializeAuthCookie(PQ_COOKIE_0, a, maxAge), serializeAuthCookie(PQ_COOKIE_1, b, maxAge)];
}

/** Clear both halves (wherever the id cookie is cleared). */
export function clearPqSigCookies(): string[] {
  return [clearAuthCookie(PQ_COOKIE_0), clearAuthCookie(PQ_COOKIE_1)];
}

/** Rejoin the detached signature from the request cookies; null if either half is missing. */
export function pqSigFromCookies(req: Request): string | null {
  const a = cookieValue(req, PQ_COOKIE_0);
  const b = cookieValue(req, PQ_COOKIE_1);
  if (!a || !b) return null;
  const sig = a + b;
  return looksLikePqSig(sig) ? sig : null;
}
