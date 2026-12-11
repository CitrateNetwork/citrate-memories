/**
 * FUA-EXPLORER-04 — httpOnly auth-cookie plumbing. Covers the serializer
 * attributes (HttpOnly + SameSite=Strict are the load-bearing properties), the
 * request-cookie reader, and `tokenFromRequest` precedence (header wins, cookie
 * is the fallback transport for browsers).
 */
import { describe, expect, it } from "vitest";
import {
  ID_COOKIE,
  ACCESS_COOKIE,
  cookieValue,
  decodeJwtPayload,
  looksLikeJwt,
  serializeAuthCookie,
  clearAuthCookie,
} from "./cookies";
import { tokenFromRequest, pqSigFromRequest } from "./session";
import {
  PQ_COOKIE_0,
  PQ_COOKIE_1,
  looksLikePqSig,
  splitPqSig,
  pqSigCookies,
  pqSigFromCookies,
} from "./cookies";

function b64url(obj: unknown): string {
  return Buffer.from(JSON.stringify(obj)).toString("base64url");
}
const FAKE_JWT = `${b64url({ alg: "RS256" })}.${b64url({ sub: "user-1", exp: 99 })}.sig`;

describe("auth cookie serialization", () => {
  it("sets HttpOnly + SameSite=Strict + Path=/ + Max-Age", () => {
    const c = serializeAuthCookie(ID_COOKIE, FAKE_JWT, 3600);
    expect(c).toContain(`${ID_COOKIE}=`);
    expect(c).toContain("HttpOnly");
    expect(c).toContain("SameSite=Strict");
    expect(c).toContain("Path=/");
    expect(c).toContain("Max-Age=3600");
  });

  it("clearAuthCookie expires immediately and stays HttpOnly", () => {
    const c = clearAuthCookie(ACCESS_COOKIE);
    expect(c).toContain("Max-Age=0");
    expect(c).toContain("HttpOnly");
    expect(c).toContain("SameSite=Strict");
  });

  it("floors negative max-age to 0", () => {
    expect(serializeAuthCookie(ID_COOKIE, FAKE_JWT, -50)).toContain("Max-Age=0");
  });
});

describe("cookieValue", () => {
  it("reads a named cookie among several", () => {
    const req = new Request("http://x/", {
      headers: { cookie: `a=1; ${ID_COOKIE}=${encodeURIComponent(FAKE_JWT)}; b=2` },
    });
    expect(cookieValue(req, ID_COOKIE)).toBe(FAKE_JWT);
  });

  it("returns null when absent or empty", () => {
    expect(cookieValue(new Request("http://x/"), ID_COOKIE)).toBeNull();
    const req = new Request("http://x/", { headers: { cookie: `${ID_COOKIE}=` } });
    expect(cookieValue(req, ID_COOKIE)).toBeNull();
  });
});

describe("JWT shape helpers", () => {
  it("accepts a three-segment base64url token, rejects junk and oversized", () => {
    expect(looksLikeJwt(FAKE_JWT)).toBe(true);
    expect(looksLikeJwt("not a jwt")).toBe(false);
    expect(looksLikeJwt("a.b")).toBe(false);
    expect(looksLikeJwt("x".repeat(9000) + ".y.z")).toBe(false);
  });

  it("decodes the payload without verifying", () => {
    expect(decodeJwtPayload(FAKE_JWT)).toEqual({ sub: "user-1", exp: 99 });
    expect(decodeJwtPayload("garbage")).toBeNull();
  });
});

describe("tokenFromRequest (verifySession transport)", () => {
  it("prefers the Authorization header", () => {
    const req = new Request("http://x/", {
      headers: { authorization: "Bearer header-token", cookie: `${ID_COOKIE}=cookie-token` },
    });
    expect(tokenFromRequest(req)).toBe("header-token");
  });

  it("falls back to the httpOnly session cookie", () => {
    const req = new Request("http://x/", { headers: { cookie: `${ID_COOKIE}=cookie-token` } });
    expect(tokenFromRequest(req)).toBe("cookie-token");
  });

  it("returns null with neither", () => {
    expect(tokenFromRequest(new Request("http://x/"))).toBeNull();
  });
});

// CONSUMER-VERIFIERS: the detached ML-DSA-65 entry (~4.5 KB base64url) is over the
// 4096-byte single-cookie limit, so it rides in two httpOnly cookies.
describe("ML-DSA-65 detached signature cookies (split / join)", () => {
  const prot = Buffer.from(JSON.stringify({ alg: "ML-DSA-65", kid: "k", typ: "JWT" })).toString("base64url");
  const SIG = `${prot}.${Buffer.alloc(3309, 7).toString("base64url")}`;
  const cookieHeader = (cs: string[]) => cs.map((c) => c.split(";")[0]).join("; ");

  it("splits into two halves that each fit one cookie and join back exactly", () => {
    const [a, b] = splitPqSig(SIG);
    expect(a + b).toBe(SIG);
    expect(a.length).toBeGreaterThan(0);
    expect(b.length).toBeGreaterThan(0);
    const cs = pqSigCookies(SIG, 3600);
    expect(cs).toHaveLength(2);
    for (const c of cs) {
      expect(c.length).toBeLessThan(4096);
      expect(c).toContain("HttpOnly");
      expect(c).toContain("SameSite=Strict");
      expect(c).toContain("Max-Age=3600");
    }
    expect(cs[0].startsWith(`${PQ_COOKIE_0}=`)).toBe(true);
    expect(cs[1].startsWith(`${PQ_COOKIE_1}=`)).toBe(true);
    const req = new Request("http://x/", { headers: { cookie: cookieHeader(cs) } });
    expect(pqSigFromCookies(req)).toBe(SIG);
  });

  it("a missing or empty half yields no signature (the request is refused)", () => {
    const [c0, c1] = pqSigCookies(SIG, 3600);
    expect(pqSigFromCookies(new Request("http://x/", { headers: { cookie: cookieHeader([c0]) } }))).toBeNull();
    expect(pqSigFromCookies(new Request("http://x/", { headers: { cookie: cookieHeader([c1]) } }))).toBeNull();
    expect(
      pqSigFromCookies(new Request("http://x/", { headers: { cookie: `${cookieHeader([c0])}; ${PQ_COOKIE_1}=` } })),
    ).toBeNull();
    expect(pqSigFromCookies(new Request("http://x/"))).toBeNull();
  });

  it("only a <protected>.<signature> base64url shape is a signature", () => {
    expect(looksLikePqSig(SIG)).toBe(true);
    expect(looksLikePqSig("")).toBe(false);
    expect(looksLikePqSig("a.b.c")).toBe(false);
    expect(looksLikePqSig("has space.x")).toBe(false);
    expect(looksLikePqSig(`${prot}.${"A".repeat(9000)}`)).toBe(false);
  });

  it("pqSigFromRequest pairs the source with the token: header with header, cookie with cookie", () => {
    const cs = pqSigCookies(SIG, 3600);
    const both = new Request("http://x/", {
      headers: { authorization: "Bearer h", "x-citrate-pq-sig": SIG, cookie: cookieHeader(cs) },
    });
    expect(pqSigFromRequest(both)).toBe(SIG);
    // A Bearer token without X-Citrate-PQ-Sig does not borrow the cookie signature.
    const bearerOnly = new Request("http://x/", { headers: { authorization: "Bearer h", cookie: cookieHeader(cs) } });
    expect(pqSigFromRequest(bearerOnly)).toBeNull();
    const cookieOnly = new Request("http://x/", { headers: { cookie: cookieHeader(cs) } });
    expect(pqSigFromRequest(cookieOnly)).toBe(SIG);
  });
});
