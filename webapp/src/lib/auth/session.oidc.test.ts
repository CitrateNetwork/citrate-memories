/**
 * OIDC relying-party verification seam — the gate for wiring Memrizz as a
 * registered RP of the Citrate identity authority.
 *
 * HERMETIC, headless proof that `verifySession` (oidc mode) verifies
 * authority-shaped, dual-signed ID tokens (CONSUMER-VERIFIERS: RS256 RSA-3072 +
 * a detached ML-DSA-65 half under the pinned key, keys from node:crypto): serve the
 * RSA public half over a real loopback JWKS endpoint, point the verifier at
 * it via the production env seam (OIDC_JWKS_URL / OIDC_ISSUER / OIDC_AUDIENCE),
 * and assert ACCEPT on valid + REJECT on wrong aud / wrong iss / bad sig /
 * expired / missing config.
 */
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import {
  authority,
  pqSigner,
  rsaSigner,
  signDual,
  startAuthorityServer,
  tamperPqSig,
  type RsaSigner,
} from "./__fixtures__/dualToken";
import { ID_COOKIE, PQ_COOKIE_0, PQ_COOKIE_1, pqSigCookies } from "./cookies";

// CONSUMER-VERIFIERS: identity tokens are dual-signed (RS256 RSA-3072 + detached
// ML-DSA-65). The production pin is empty until the soak key sitting; this file
// pins the test authority's ML-DSA-65 key in its place.
vi.mock("./identity-pq-pin", async () => {
  const { authority: a } = await import("./__fixtures__/dualToken");
  return { IDENTITY_PQ_PIN: a().pq.pin };
});

const ISSUER = "http://localhost:3000";
const AUDIENCE = "memrizz";
const WALLET = "0xF78C4B2091Ad55E0A7c0E3b8F4a1D9C62B0d2915"; // mixed case on purpose
const SUB = "did:citrate:user-1";

let foreignKey: RsaSigner;
let srv: Awaited<ReturnType<typeof startAuthorityServer>>;
let jwksUrl: string;

interface Dual {
  idToken: string;
  pqSig: string;
}

/** Mint an authority-shaped, dual-signed ID token (RS256 + ML-DSA-65). */
async function mintToken(
  opts: {
    iss?: string;
    aud?: string;
    sub?: string;
    wallet?: string;
    expSec?: number;
    signer?: RsaSigner;
  } = {},
): Promise<Dual> {
  const {
    iss = ISSUER,
    aud = AUDIENCE,
    sub = SUB,
    wallet = WALLET,
    expSec = 300,
    signer = authority().rsa,
  } = opts;
  const now = Math.floor(Date.now() / 1000);
  return signDual({ wallet_address: wallet, iss, aud, sub, iat: now - 60, exp: now + expSec }, { rsa: signer });
}

/** Bearer id_token + X-Citrate-PQ-Sig (the service / BFF shape). */
function bearerReq(t: Dual): Request {
  return new Request("http://memrizz.local/api/whoami", {
    headers: { authorization: `Bearer ${t.idToken}`, "x-citrate-pq-sig": t.pqSig },
  });
}

/** Browser shape: the httpOnly id cookie + the two ML-DSA-65 halves. */
function cookieReq(t: Dual, drop?: string): Request {
  const jar = [`${ID_COOKIE}=${encodeURIComponent(t.idToken)}`, ...pqSigCookies(t.pqSig, 300).map((c) => c.split(";")[0])]
    .filter((c) => !drop || !c.startsWith(`${drop}=`))
    .join("; ");
  return new Request("http://memrizz.local/api/whoami", { headers: { cookie: jar } });
}

async function loadVerifier() {
  vi.resetModules();
  process.env.NEXT_PUBLIC_AUTH_MODE = "oidc";
  process.env.OIDC_ISSUER = ISSUER;
  process.env.OIDC_AUDIENCE = AUDIENCE;
  process.env.OIDC_JWKS_URL = jwksUrl;
  return import("./session");
}

beforeAll(async () => {
  authority();
  foreignKey = rsaSigner("citrate-test-rsa-1"); // a foreign key under the published kid
  srv = await startAuthorityServer();
  jwksUrl = srv.jwksUrl;
});

afterAll(async () => {
  await srv.close();
});

describe("OIDC RP verification — Memrizz ⇄ Citrate authority", () => {
  it("ACCEPTS a valid authority-shaped ID token (sub preserved, wallet lowercased)", async () => {
    const { verifySession, sessionAddress, sessionOwner } = await loadVerifier();
    const token = await mintToken();
    const s = await verifySession(bearerReq(token));

    expect(s.required).toBe(true);
    expect(s.authenticated).toBe(true);
    expect(s.sub).toBe(SUB);
    expect(s.walletAddress).toBe(WALLET.toLowerCase());
    expect(sessionAddress(s)).toBe(WALLET.toLowerCase());
    expect(sessionOwner(s)).toBe(SUB);
  });

  it("REJECTS a token with the wrong audience", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(bearerReq(await mintToken({ aud: "some-other-rp" })));
    expect(s.authenticated).toBe(false);
  });

  it("REJECTS a token with the wrong issuer", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(bearerReq(await mintToken({ iss: "https://evil.example" })));
    expect(s.authenticated).toBe(false);
  });

  it("REJECTS a token with a bad signature (foreign key)", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(bearerReq(await mintToken({ signer: foreignKey })));
    expect(s.authenticated).toBe(false);
  });

  it("REJECTS an expired token", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(bearerReq(await mintToken({ expSec: -120 })));
    expect(s.authenticated).toBe(false);
  });

  it("REJECTS when no Bearer credential is presented", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(new Request("http://memrizz.local/api/whoami"));
    expect(s.required).toBe(true);
    expect(s.authenticated).toBe(false);
  });

  // --- CONSUMER-VERIFIERS: the ML-DSA-65 half is REQUIRED -------------------

  it("ACCEPTS the browser cookie transport (id cookie + both ML-DSA-65 halves)", async () => {
    const { verifySession } = await loadVerifier();
    const s = await verifySession(cookieReq(await mintToken()));
    expect(s.authenticated).toBe(true);
    expect(s.sub).toBe(SUB);
  });

  it("REJECTS a Bearer token without X-Citrate-PQ-Sig (no RSA-only path)", async () => {
    const { verifySession } = await loadVerifier();
    const t = await mintToken();
    const s = await verifySession(new Request("http://memrizz.local/api/whoami", { headers: { authorization: `Bearer ${t.idToken}` } }));
    expect(s.authenticated).toBe(false);
  });

  it("REJECTS the cookie transport when either ML-DSA-65 half is missing", async () => {
    const { verifySession } = await loadVerifier();
    const t = await mintToken();
    expect((await verifySession(cookieReq(t, PQ_COOKIE_0))).authenticated).toBe(false);
    expect((await verifySession(cookieReq(t, PQ_COOKIE_1))).authenticated).toBe(false);
  });

  it("REJECTS a tampered ML-DSA-65 half, an unpinned kid and an imposter key under the pinned kid", async () => {
    const { verifySession } = await loadVerifier();
    const t = await mintToken();
    expect((await verifySession(bearerReq({ ...t, pqSig: tamperPqSig(t.pqSig) }))).authenticated).toBe(false);
    const now = Math.floor(Date.now() / 1000);
    const c = { iss: ISSUER, aud: AUDIENCE, sub: SUB, iat: now - 60, exp: now + 300 };
    expect((await verifySession(bearerReq(signDual(c, { pq: pqSigner("citrate-pq-unpinned") })))).authenticated).toBe(false);
    expect((await verifySession(bearerReq(signDual(c, { pq: pqSigner(authority().pq.kid) })))).authenticated).toBe(false);
  });

  it("REJECTS every token while the build pins no ML-DSA-65 key (empty pin), logging why", async () => {
    vi.resetModules();
    vi.doMock("./identity-pq-pin", () => ({ IDENTITY_PQ_PIN: "" }));
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      process.env.NEXT_PUBLIC_AUTH_MODE = "oidc";
      process.env.OIDC_ISSUER = ISSUER;
      process.env.OIDC_AUDIENCE = AUDIENCE;
      process.env.OIDC_JWKS_URL = jwksUrl;
      const { verifySession } = await import("./session");
      const t = await mintToken();
      expect((await verifySession(bearerReq(t))).authenticated).toBe(false);
      expect((await verifySession(cookieReq(t))).authenticated).toBe(false);
      const logged = errors.mock.calls.map((a) => String(a[0])).join("\n");
      expect(logged).toMatch(/pins no identity ML-DSA-65 key/);
      expect(logged).not.toContain(t.idToken.split(".")[1]);
    } finally {
      errors.mockRestore();
      vi.doMock("./identity-pq-pin", () => ({ IDENTITY_PQ_PIN: authority().pq.pin }));
    }
  });

  // FUA-EXPLORER-01: audience/issuer enforcement must not be optional.
  async function loadVerifierMissing(which: "aud" | "iss") {
    vi.resetModules();
    process.env.NEXT_PUBLIC_AUTH_MODE = "oidc";
    process.env.OIDC_JWKS_URL = jwksUrl;
    process.env.OIDC_ISSUER = ISSUER;
    process.env.OIDC_AUDIENCE = AUDIENCE;
    if (which === "aud") delete process.env.OIDC_AUDIENCE;
    if (which === "iss") delete process.env.OIDC_ISSUER;
    return import("./session");
  }

  it("FAILS CLOSED when OIDC_AUDIENCE is unset (no silent skip of aud check)", async () => {
    const { verifySession } = await loadVerifierMissing("aud");
    const s = await verifySession(bearerReq(await mintToken()));
    expect(s.authenticated).toBe(false);
  });

  it("FAILS CLOSED when OIDC_ISSUER is unset (no silent skip of iss check)", async () => {
    const { verifySession } = await loadVerifierMissing("iss");
    const s = await verifySession(bearerReq(await mintToken()));
    expect(s.authenticated).toBe(false);
  });
});
