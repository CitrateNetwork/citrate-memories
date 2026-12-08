/**
 * GET /api/connect/status, end to end through the real auth seam and gateway
 * client. Only the HTTP layer is stood in: a loopback JWKS (the identity
 * authority) and a loopback gateway that answers `/api/orgs/:org/health` the way
 * mem-gateway's membership gate does (200 / 401 / 403 / 503).
 */
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { type CryptoKey, exportJWK, generateKeyPair, SignJWT } from "jose";
import { ID_COOKIE } from "@/lib/auth/cookies";

const ISSUER = "https://auth.test";
const AUDIENCE = "memrizz";
const KID = "connect-status-test";

let key: CryptoKey;
let jwks: Server;
let gw: Server;
let jwksUrl = "";
let gwOrigin = "";
/** sub → how the fake gateway answers that caller. */
const gatewayAnswers = new Map<string, { status: number; body: unknown }>();
let lastAuth: string | null = null;
let lastPath: string | null = null;

async function mint(sub: string, claims: Record<string, unknown>): Promise<string> {
  const now = Math.floor(Date.now() / 1000);
  return new SignJWT(claims)
    .setProtectedHeader({ alg: "RS256", kid: KID })
    .setIssuer(ISSUER)
    .setAudience(AUDIENCE)
    .setSubject(sub)
    .setIssuedAt(now - 30)
    .setExpirationTime(now + 300)
    .sign(key);
}

function cookieReq(token?: string): Request {
  return new Request("https://memrizz.test/api/connect/status", {
    headers: token ? { cookie: `${ID_COOKIE}=${token}` } : {},
  });
}

async function loadRoute(env: Record<string, string | undefined> = {}) {
  vi.resetModules();
  process.env.NEXT_PUBLIC_AUTH_MODE = "oidc";
  process.env.OIDC_ISSUER = ISSUER;
  process.env.OIDC_AUDIENCE = AUDIENCE;
  process.env.OIDC_JWKS_URL = jwksUrl;
  process.env.MEM_GATEWAY_ORIGIN = gwOrigin;
  delete process.env.MEM_GATEWAY_DEV_SUB;
  for (const [k, v] of Object.entries(env)) {
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  return import("./route");
}

beforeAll(async () => {
  ({ privateKey: key } = await generateKeyPair("RS256", { extractable: true }));
  const jwk = await exportJWK(key);
  const pub = { kty: jwk.kty, n: jwk.n, e: jwk.e, alg: "RS256", use: "sig", kid: KID };
  jwks = createServer((_req, res) => {
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify({ keys: [pub] }));
  });
  await new Promise<void>((r) => jwks.listen(0, "127.0.0.1", () => r()));
  jwksUrl = `http://127.0.0.1:${(jwks.address() as AddressInfo).port}/jwks`;

  gw = createServer((req, res) => {
    lastAuth = (req.headers.authorization as string) ?? null;
    lastPath = req.url ?? null;
    // The gateway authenticates the bearer itself; the fake keys on the JWT sub.
    let sub = "";
    try {
      const payload = (lastAuth ?? "").replace(/^Bearer /, "").split(".")[1];
      sub = JSON.parse(Buffer.from(payload, "base64url").toString("utf8")).sub;
    } catch {
      sub = "";
    }
    const a = gatewayAnswers.get(sub) ?? { status: 401, body: { error: "missing bearer" } };
    res.statusCode = a.status;
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify(a.body));
  });
  await new Promise<void>((r) => gw.listen(0, "127.0.0.1", () => r()));
  gwOrigin = `http://127.0.0.1:${(gw.address() as AddressInfo).port}`;
});

afterAll(async () => {
  await new Promise<void>((r) => jwks.close(() => r()));
  await new Promise<void>((r) => gw.close(() => r()));
});

describe("GET /api/connect/status", () => {
  it("is signed_out with no session, and never calls the gateway", async () => {
    const { GET } = await loadRoute();
    lastPath = null;
    const res = await GET(cookieReq());
    expect(res.status).toBe(200);
    expect(await res.json()).toEqual({ access: "signed_out", email: null, emailVerified: false, citrateEmail: false });
    expect(lastPath).toBeNull();
  });

  it("is signed_out for a token minted for another relying party", async () => {
    const { GET } = await loadRoute({ OIDC_AUDIENCE: "some-other-rp" });
    const res = await GET(cookieReq(await mint("u-aud", { email: "a@citrate.ai", email_verified: true })));
    expect((await res.json()).access).toBe("signed_out");
  });

  it("granted: probes the org-scoped health read with the caller's own bearer", async () => {
    gatewayAnswers.set("u-granted", { status: 200, body: { ok: true, org: "citrate-federation" } });
    const { GET } = await loadRoute();
    const tok = await mint("u-granted", { email: "reed@citrate.ai", email_verified: true });
    const res = await GET(cookieReq(tok));
    expect(res.headers.get("cache-control")).toBe("no-store");
    expect(await res.json()).toEqual({
      access: "granted",
      email: "reed@citrate.ai",
      emailVerified: true,
      citrateEmail: true,
    });
    expect(lastPath).toBe("/api/orgs/citrate-federation/health");
    expect(lastAuth).toBe(`Bearer ${tok}`);
  });

  it("no_access: gateway 403 no membership, non-Citrate email", async () => {
    gatewayAnswers.set("u-outsider", { status: 403, body: { error: "no membership in org" } });
    const { GET } = await loadRoute();
    const res = await GET(cookieReq(await mint("u-outsider", { email: "someone@gmail.com", email_verified: true })));
    expect(await res.json()).toEqual({
      access: "no_access",
      email: "someone@gmail.com",
      emailVerified: true,
      citrateEmail: false,
    });
  });

  it("no_access: an unverified @citrate.ai email is reported as unverified", async () => {
    gatewayAnswers.set("u-unverified", { status: 403, body: { error: "no membership in org" } });
    const { GET } = await loadRoute();
    const res = await GET(cookieReq(await mint("u-unverified", { email: "new@citrate.ai", email_verified: false })));
    const body = await res.json();
    expect(body.access).toBe("no_access");
    expect(body.emailVerified).toBe(false);
    expect(body.citrateEmail).toBe(false);
  });

  it("limited: a member whose scopes do not cover the whole org", async () => {
    gatewayAnswers.set("u-scoped", { status: 403, body: { error: "not authorized for resource" } });
    const { GET } = await loadRoute();
    const res = await GET(cookieReq(await mint("u-scoped", { email: "c@citrate.ai", email_verified: true })));
    expect((await res.json()).access).toBe("limited");
  });

  it("signed_out when the gateway rejects the bearer (401)", async () => {
    gatewayAnswers.set("u-stale", { status: 401, body: { error: "invalid token" } });
    const { GET } = await loadRoute();
    const res = await GET(cookieReq(await mint("u-stale", { email: "s@citrate.ai", email_verified: true })));
    expect((await res.json()).access).toBe("signed_out");
  });

  it("unavailable when the gateway errors", async () => {
    gatewayAnswers.set("u-down", { status: 503, body: { error: "store unavailable" } });
    const { GET } = await loadRoute();
    const res = await GET(cookieReq(await mint("u-down", { email: "d@citrate.ai", email_verified: true })));
    expect(res.status).toBe(200);
    expect((await res.json()).access).toBe("unavailable");
  });

  it("unavailable (fail closed) when MEM_GATEWAY_ORIGIN is unset", async () => {
    const { GET } = await loadRoute({ MEM_GATEWAY_ORIGIN: undefined });
    const res = await GET(cookieReq(await mint("u-noorigin", { email: "n@citrate.ai", email_verified: true })));
    expect((await res.json()).access).toBe("unavailable");
  });

  it("rate limits repeated checks per account", async () => {
    gatewayAnswers.set("u-spam", { status: 200, body: { ok: true } });
    const { GET } = await loadRoute();
    const tok = await mint("u-spam", { email: "x@citrate.ai", email_verified: true });
    const statuses: number[] = [];
    for (let i = 0; i < 12; i++) statuses.push((await GET(cookieReq(tok))).status);
    expect(statuses).toContain(429);
  });
});

describe("/connect page", () => {
  it("is force-dynamic so the nonce CSP can stamp its scripts", () => {
    const src = readFileSync(join(__dirname, "..", "..", "..", "connect", "page.tsx"), "utf8");
    expect(src).toMatch(/export const dynamic = "force-dynamic"/);
    expect(src).not.toMatch(/^"use client"/m);
  });
});
