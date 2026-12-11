/**
 * CONSUMER-VERIFIERS (owner R6.1/R7.7): Memrizz REQUIRES both halves of an
 * auth.citrate.ai identity token, RS256 (RSA >= 3072, key from the authority
 * JWKS by kid) AND ML-DSA-65 under the key PINNED in this build. An empty pin
 * refuses everything; there is no RSA-only path.
 *
 * The pin module is replaced for this file with the test authority's pin (the
 * production constant stays empty until the soak key sitting); the "empty pin"
 * cases re-mock it to "".
 */
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
  authority,
  pqSigner,
  rsaSigner,
  signDual,
  startAuthorityServer,
  tamperPqSig,
} from "./__fixtures__/dualToken";
import { JwsError, parsePins, verifyDualCompact } from "./citrate-pqc-jws";
import { IDENTITY_PQ_PIN } from "./identity-pq-pin";
import { verifyIdentityToken, identityConfig } from "./identity-token";

const VENDORED_SHA256 = "ff91452eec7c8711d69ca7cf381f1525b79d2f91a9c28a11f2becc596655c05c";
const ISSUER = "https://auth.citrate.test";
const AUDIENCE = "memrizz";

let srv: Awaited<ReturnType<typeof startAuthorityServer>>;
beforeAll(async () => {
  srv = await startAuthorityServer();
});
afterAll(async () => {
  await srv.close();
});

const now = () => Math.floor(Date.now() / 1000);
const claims = (o: Record<string, unknown> = {}) => ({
  iss: ISSUER,
  aud: AUDIENCE,
  sub: "did:cit:User-1",
  iat: now() - 10,
  exp: now() + 300,
  ...o,
});
const expect_ = () => ({ issuer: ISSUER, audience: AUDIENCE, jwksUrl: srv.jwksUrl });
const testPins = () => parsePins(authority().pq.pin);

async function refusal(p: Promise<unknown>): Promise<Error> {
  try {
    await p;
  } catch (e) {
    return e as Error;
  }
  throw new Error("expected the identity token to be refused");
}

describe("vendored citrate-pqc ts/src/jws.ts (citrate-pqc#28 @ de12f1bb)", () => {
  it("is byte-identical to the reviewed upstream file (sha256 tripwire)", () => {
    const bytes = readFileSync(join(__dirname, "citrate-pqc-jws.ts"));
    expect(createHash("sha256").update(bytes).digest("hex")).toBe(VENDORED_SHA256);
  });

  it("verifies the citrate-pqc golden dual token under its pin and JWKS", () => {
    const golden = JSON.parse(readFileSync(join(__dirname, "__fixtures__", "jws-dual-v1.json"), "utf8"));
    const out = verifyDualCompact(golden.id_token, golden.citrate_pq_sig, {
      pins: parsePins(golden.pin),
      rsaJwks: { keys: [golden.rsa_jwk, golden.pq_jwk] },
      typ: "JWT",
    });
    expect(out.claims).toEqual(golden.claims);
    expect(out.pqKid).toBe(golden.pq_kid);
  });

  it("refuses the golden token when its ML-DSA-65 half is tampered", () => {
    const golden = JSON.parse(readFileSync(join(__dirname, "__fixtures__", "jws-dual-v1.json"), "utf8"));
    expect(() =>
      verifyDualCompact(golden.id_token, tamperPqSig(golden.citrate_pq_sig), {
        pins: parsePins(golden.pin),
        rsaJwks: { keys: [golden.rsa_jwk] },
      }),
    ).toThrow(JwsError);
  });
});

describe("the committed pin (src/lib/auth/identity-pq-pin.ts)", () => {
  it("is either empty (refuse everything, NotPinned) or 1-2 well-formed ML-DSA-65 keys", () => {
    if (IDENTITY_PQ_PIN.trim() === "") {
      expect(() => parsePins(IDENTITY_PQ_PIN)).toThrow(/pins no identity ML-DSA-65 key/);
    } else {
      const pins = parsePins(IDENTITY_PQ_PIN);
      expect(pins.length).toBeGreaterThanOrEqual(1);
      expect(pins.length).toBeLessThanOrEqual(2);
    }
  });
});

describe("verifyIdentityToken", () => {
  it("accepts a dual token (RS256 RSA-3072 + pinned ML-DSA-65) and returns its claims", async () => {
    const { idToken, pqSig } = signDual(claims());
    const out = await verifyIdentityToken(idToken, pqSig, expect_(), testPins());
    expect(out.sub).toBe("did:cit:User-1");
  });

  it("refuses with the NotPinned message when the production pin is empty", async () => {
    vi.resetModules();
    vi.doMock("./identity-pq-pin", () => ({ IDENTITY_PQ_PIN: "" }));
    const fresh = await import("./identity-token");
    const { idToken, pqSig } = signDual(claims());
    const e = await refusal(fresh.verifyIdentityToken(idToken, pqSig, expect_()));
    expect((e as JwsError).kind).toBe("NotPinned");
    expect(e.message).toMatch(/pins no identity ML-DSA-65 key/);
    vi.doUnmock("./identity-pq-pin");
  });

  it("refuses when citrate_pq_sig is missing", async () => {
    const { idToken } = signDual(claims());
    for (const missing of [undefined, null, ""]) {
      const e = await refusal(verifyIdentityToken(idToken, missing, expect_(), testPins()));
      expect(e).toBeInstanceOf(JwsError);
    }
  });

  it("refuses a tampered ML-DSA-65 half", async () => {
    const { idToken, pqSig } = signDual(claims());
    const e = await refusal(verifyIdentityToken(idToken, tamperPqSig(pqSig), expect_(), testPins()));
    expect((e as JwsError).kind).toBe("Signature");
  });

  it("refuses a token whose RSA half is valid but whose ML-DSA-65 half is from another key", async () => {
    // Same pinned kid, different ML-DSA key: RS256 verifies, ML-DSA does not.
    const imposter = { ...pqSigner(authority().pq.kid) };
    const { idToken, pqSig } = signDual(claims(), { pq: imposter });
    const e = await refusal(verifyIdentityToken(idToken, pqSig, expect_(), testPins()));
    expect((e as JwsError).kind).toBe("Signature");
  });

  it("refuses an ML-DSA-65 half under a kid this build does not pin", async () => {
    const { idToken, pqSig } = signDual(claims(), { pq: pqSigner("citrate-pq-unpinned") });
    const e = await refusal(verifyIdentityToken(idToken, pqSig, expect_(), testPins()));
    expect((e as JwsError).kind).toBe("UnpinnedKey");
  });

  it("refuses a tampered RS256 half even when the ML-DSA-65 half verifies", async () => {
    const { idToken, pqSig } = signDual(claims());
    const [h, p, s] = idToken.split(".");
    const bad = `${h}.${p}.${s.slice(0, 10)}${s[10] === "A" ? "B" : "A"}${s.slice(11)}`;
    const e = await refusal(verifyIdentityToken(bad, pqSig, expect_(), testPins()));
    expect((e as JwsError).kind).toBe("Signature");
  });

  it("refuses an RSA key under 3072 bits", async () => {
    const small = rsaSigner("citrate-test-rsa-2048", 2048);
    srv.setKeys([authority().rsa.jwk, small.jwk]);
    try {
      const { idToken, pqSig } = signDual(claims(), { rsa: small });
      // A distinct URL: the verifier caches the JWKS (and rate-limits refetches) per URL.
      const fresh = { ...expect_(), jwksUrl: `${srv.jwksUrl}?case=rsa2048` };
      const e = await refusal(verifyIdentityToken(idToken, pqSig, fresh, testPins()));
      expect(e.message).toMatch(/at least 3072/);
    } finally {
      srv.setKeys([authority().rsa.jwk]);
    }
  });

  it("still enforces iss, aud, exp, nbf and the nonce on the verified claims", async () => {
    const cases: [Record<string, unknown>, RegExp][] = [
      [{ iss: "https://evil.example" }, /iss/],
      [{ aud: "some-other-rp" }, /aud/],
      [{ exp: now() - 120 }, /expired/],
      [{ exp: undefined }, /exp/],
      [{ nbf: now() + 600 }, /not yet valid/],
    ];
    for (const [o, why] of cases) {
      const { idToken, pqSig } = signDual(claims(o));
      const e = await refusal(verifyIdentityToken(idToken, pqSig, expect_(), testPins()));
      expect(e.message).toMatch(why);
    }
    const { idToken, pqSig } = signDual(claims({ nonce: "n-1", aud: ["x", AUDIENCE] }));
    await expect(
      verifyIdentityToken(idToken, pqSig, { ...expect_(), nonce: "n-1" }, testPins()),
    ).resolves.toBeTruthy();
    const e = await refusal(verifyIdentityToken(idToken, pqSig, { ...expect_(), nonce: "n-2" }, testPins()));
    expect(e.message).toMatch(/nonce/);
  });

  it("never reads the ML-DSA-65 key from /jwks (a published AKP key does not stand in for the pin)", async () => {
    const other = pqSigner("citrate-pq-published");
    srv.setKeys([authority().rsa.jwk, { kty: "AKP", alg: "ML-DSA-65", use: "sig", kid: other.kid, pub: other.pub }]);
    try {
      const { idToken, pqSig } = signDual(claims(), { pq: other });
      const e = await refusal(verifyIdentityToken(idToken, pqSig, expect_(), testPins()));
      expect((e as JwsError).kind).toBe("UnpinnedKey");
    } finally {
      srv.setKeys([authority().rsa.jwk]);
    }
  });
});

describe("identityConfig", () => {
  it("is null (fail closed) unless issuer, audience and JWKS URL are all set", () => {
    expect(identityConfig({ OIDC_ISSUER: ISSUER, OIDC_AUDIENCE: AUDIENCE })).toBeNull();
    expect(identityConfig({ OIDC_ISSUER: ISSUER, OIDC_JWKS_URL: "http://x/jwks" })).toBeNull();
    expect(identityConfig({ OIDC_AUDIENCE: AUDIENCE, OIDC_JWKS_URL: "http://x/jwks" })).toBeNull();
    expect(
      identityConfig({ OIDC_ISSUER: ISSUER, OIDC_AUDIENCE: AUDIENCE, OIDC_JWKS_URL: "http://x/jwks" }),
    ).toEqual({ issuer: ISSUER, audience: AUDIENCE, jwksUrl: "http://x/jwks" });
  });
});

describe("runtime", () => {
  it("package.json selects Node 24 (node:crypto ML-DSA-65 needs Node 24.7+)", () => {
    const pkg = JSON.parse(readFileSync(join(__dirname, "..", "..", "..", "package.json"), "utf8"));
    expect(pkg.engines?.node).toBe("24.x");
  });
});
