import { afterAll, beforeAll, describe, it, expect, vi } from "vitest";
import { POST, GET, DELETE } from "./route";
import { ID_COOKIE, PQ_COOKIE_0, PQ_COOKIE_1, pqSigFromCookies } from "@/lib/auth/cookies";
import { authority, pqSigner, signDual, startAuthorityServer, tamperPqSig } from "@/lib/auth/__fixtures__/dualToken";

// CONSUMER-VERIFIERS: in oidc mode (the default) POST verifies both halves of the
// dual-signed id_token (RS256 + the pinned ML-DSA-65 key) before it sets any cookie.
// The production pin is empty until the soak key sitting; the test key is pinned here.
vi.mock("@/lib/auth/identity-pq-pin", async () => {
  const { authority: a } = await import("@/lib/auth/__fixtures__/dualToken");
  return { IDENTITY_PQ_PIN: a().pq.pin };
});
const ISSUER = "https://auth.citrate.test";
const AUDIENCE = "memrizz";
let srv: Awaited<ReturnType<typeof startAuthorityServer>>;
beforeAll(async () => {
  srv = await startAuthorityServer();
  process.env.OIDC_ISSUER = ISSUER;
  process.env.OIDC_AUDIENCE = AUDIENCE;
  process.env.OIDC_JWKS_URL = srv.jwksUrl;
});
afterAll(async () => {
  await srv.close();
  delete process.env.OIDC_ISSUER;
  delete process.env.OIDC_AUDIENCE;
  delete process.env.OIDC_JWKS_URL;
});
/** A dual-signed id_token + citrate_pq_sig as the authority's /token response carries them. */
function dual(payload: Record<string, unknown>, signers: Parameters<typeof signDual>[1] = {}) {
  const t = signDual({ iss: ISSUER, aud: AUDIENCE, iat: Math.floor(Date.now() / 1000) - 5, ...payload }, signers);
  return { id_token: t.idToken, citrate_pq_sig: t.pqSig };
}

/** A syntactically-valid JWT (header.payload.sig) with the given payload object. */
function jwt(payload: Record<string, unknown>): string {
  const seg = (o: unknown) => Buffer.from(JSON.stringify(o)).toString("base64url");
  return `${seg({ alg: "none" })}.${seg(payload)}.sig`;
}

function postReq(body: unknown): Request {
  return new Request("https://app/api/auth/session", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

describe("POST /api/auth/session", () => {
  it("sets an httpOnly SameSite=Strict id cookie for a well-formed JWT", async () => {
    const res = await POST(postReq(dual({ sub: "u1", exp: 9999999999 })));
    expect(res.status).toBe(200);
    const cookie = res.headers.get("set-cookie") ?? "";
    expect(cookie).toContain(`${ID_COOKIE}=`);
    expect(cookie).toContain("HttpOnly");
    expect(cookie).toContain("SameSite=Strict");
  });

  it("rejects a non-JWT credential in a verifying mode (fail closed)", async () => {
    const res = await POST(postReq({ id_token: "not-a-jwt" }));
    expect(res.status).toBe(400);
  });

  it("rejects an already-expired token", async () => {
    const res = await POST(postReq(dual({ sub: "u1", exp: 100 })));
    expect(res.status).toBe(400);
  });

  it("rejects a missing id_token", async () => {
    const res = await POST(postReq({}));
    expect(res.status).toBe(400);
  });

  it("rejects invalid JSON", async () => {
    const res = await POST(
      // Declared JSON (PBA-L3c-031 refuses undeclared/text bodies with 415 before
      // parsing — see pba-l3c-031.test.ts); the malformed body is still a 400.
      new Request("https://app/api/auth/session", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "{",
      }),
    );
    expect(res.status).toBe(400);
  });
});

describe("POST /api/auth/session verifies both signatures (CONSUMER-VERIFIERS)", () => {
  it("stores the ML-DSA-65 signature in two cookies with the id cookie's lifetime", async () => {
    const body = dual({ sub: "u1", exp: Math.floor(Date.now() / 1000) + 3600 });
    const res = await POST(postReq(body));
    expect(res.status).toBe(200);
    const cs = res.headers.getSetCookie();
    const age = (n: string) => /Max-Age=(\d+)/.exec(cs.find((c) => c.startsWith(`${n}=`)) ?? "")?.[1];
    for (const n of [PQ_COOKIE_0, PQ_COOKIE_1]) {
      const c = cs.find((x) => x.startsWith(`${n}=`));
      expect(c).toContain("HttpOnly");
      expect(c).toContain("SameSite=Strict");
      expect(c!.length).toBeLessThan(4096);
      expect(age(n)).toBe(age(ID_COOKIE));
    }
    const jar = cs.map((c) => c.split(";")[0]).join("; ");
    expect(pqSigFromCookies(new Request("https://app/", { headers: { cookie: jar } }))).toBe(body.citrate_pq_sig);
  });

  it("refuses (401, no cookie) an id_token without citrate_pq_sig, an unsigned one, or a forged half", async () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    const exp = Math.floor(Date.now() / 1000) + 3600;
    const good = dual({ sub: "u1", exp });
    const cases = [
      { id_token: good.id_token },
      { id_token: jwt({ iss: ISSUER, aud: AUDIENCE, sub: "u1", exp }), citrate_pq_sig: good.citrate_pq_sig },
      { ...good, citrate_pq_sig: tamperPqSig(good.citrate_pq_sig) },
      dual({ sub: "u1", exp }, { pq: pqSigner("citrate-pq-unpinned") }),
      dual({ sub: "u1", exp }, { pq: pqSigner(authority().pq.kid) }),
      dual({ sub: "u1", exp, aud: "other-rp" }),
    ];
    for (const body of cases) {
      const res = await POST(postReq(body));
      expect(res.status).toBe(401);
      expect(res.headers.getSetCookie()).toHaveLength(0);
    }
    errors.mockRestore();
  });

  it("refuses every token while the build pins no ML-DSA-65 key", async () => {
    vi.resetModules();
    vi.doMock("@/lib/auth/identity-pq-pin", () => ({ IDENTITY_PQ_PIN: "" }));
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const fresh = await import("./route");
      const res = await fresh.POST(postReq(dual({ sub: "u1", exp: Math.floor(Date.now() / 1000) + 3600 })));
      expect(res.status).toBe(401);
      expect(errors.mock.calls.map((a) => String(a[0])).join("\n")).toMatch(/pins no identity ML-DSA-65 key/);
    } finally {
      errors.mockRestore();
      vi.doMock("@/lib/auth/identity-pq-pin", () => ({ IDENTITY_PQ_PIN: authority().pq.pin }));
    }
  });
});

describe("GET /api/auth/session", () => {
  it("reports unauthenticated with no cookie (oidc fail-closed default)", async () => {
    const res = await GET(new Request("https://app/api/auth/session"));
    expect(res.status).toBe(200);
    const body = (await res.json()) as { authenticated: boolean };
    expect(body.authenticated).toBe(false);
  });
});

describe("DELETE /api/auth/session", () => {
  it("clears the cookie (Max-Age=0)", async () => {
    const res = await DELETE();
    expect(res.status).toBe(200);
    const cookie = res.headers.get("set-cookie") ?? "";
    expect(cookie).toContain(`${ID_COOKIE}=`);
    expect(cookie).toContain("Max-Age=0");
    // CONSUMER-VERIFIERS: the ML-DSA-65 halves are cleared with the session.
    const cs = res.headers.getSetCookie();
    for (const n of [PQ_COOKIE_0, PQ_COOKIE_1]) {
      expect(cs.some((c) => c.startsWith(`${n}=;`) && /Max-Age=0/.test(c))).toBe(true);
    }
  });
});
