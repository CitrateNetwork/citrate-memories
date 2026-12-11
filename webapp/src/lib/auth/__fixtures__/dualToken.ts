/**
 * TEST FIXTURE ONLY (never imported by production code): a stand-in identity
 * authority that signs dual tokens the way auth.citrate.ai does
 * (citrate-identity docs/DUAL_SIGNED_TOKENS.md): a compact RS256 id_token under
 * an RSA-3072 key plus a detached ML-DSA-65 entry `<protected>.<signature>` over
 * `protected || "." || payload`. Keys come from node:crypto (Node 24.7+).
 *
 * The keys live on globalThis so a test that calls vi.resetModules() (session.ts
 * reads env at module load) and the vi.mock factory for the pin module see the
 * same authority as the test body.
 */
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { generateKeyPairSync, sign, type KeyObject } from "node:crypto";

const b64 = (b: Uint8Array | string) => Buffer.from(b).toString("base64url");

export interface RsaSigner {
  kid: string;
  privateKey: KeyObject;
  jwk: { kty: "RSA"; alg: "RS256"; use: "sig"; kid: string; n: string; e: string };
}
export interface PqSigner {
  kid: string;
  privateKey: KeyObject;
  pub: string;
  /** Pin string `<kid>:<base64url public key>` as IDENTITY_PQ_PIN carries it. */
  pin: string;
}

export function rsaSigner(kid: string, bits = 3072): RsaSigner {
  const { publicKey, privateKey } = generateKeyPairSync("rsa", { modulusLength: bits });
  const j = publicKey.export({ format: "jwk" }) as { n: string; e: string };
  return { kid, privateKey, jwk: { kty: "RSA", alg: "RS256", use: "sig", kid, n: j.n, e: j.e } };
}

export function pqSigner(kid: string): PqSigner {
  const { publicKey, privateKey } = generateKeyPairSync("ml-dsa-65" as never) as unknown as {
    publicKey: KeyObject;
    privateKey: KeyObject;
  };
  const pub = (publicKey.export({ format: "jwk" }) as unknown as { pub: string }).pub;
  return { kid, privateKey, pub, pin: `${kid}:${pub}` };
}

interface Authority {
  rsa: RsaSigner;
  pq: PqSigner;
}
const g = globalThis as unknown as { __citrateTestAuthority?: Authority };

/** The test authority (stable for the whole test file, across vi.resetModules). */
export function authority(): Authority {
  g.__citrateTestAuthority ??= {
    rsa: rsaSigner("citrate-test-rsa-1"),
    pq: pqSigner("citrate-test-pq-1"),
  };
  return g.__citrateTestAuthority;
}

/** Sign `claims` as a dual token. Override either signer to forge a half. */
export function signDual(
  claims: Record<string, unknown>,
  o: { rsa?: RsaSigner; pq?: PqSigner; typ?: string } = {},
): { idToken: string; pqSig: string } {
  const rsa = o.rsa ?? authority().rsa;
  const pq = o.pq ?? authority().pq;
  const typ = o.typ ?? "JWT";
  const prot = b64(JSON.stringify({ alg: "RS256", kid: rsa.kid, typ }));
  const payload = b64(JSON.stringify(claims));
  const idToken = `${prot}.${payload}.${b64(sign("RSA-SHA256", Buffer.from(`${prot}.${payload}`), rsa.privateKey))}`;
  const pProt = b64(JSON.stringify({ alg: "ML-DSA-65", kid: pq.kid, typ }));
  const pqSig = `${pProt}.${b64(sign(null, Buffer.from(`${pProt}.${payload}`), pq.privateKey))}`;
  return { idToken, pqSig };
}

/** Flip one character of the ML-DSA-65 signature (keeps the encoding canonical). */
export function tamperPqSig(pqSig: string): string {
  const [prot, sig] = pqSig.split(".");
  const i = 10;
  const swapped = sig[i] === "A" ? "B" : "A";
  return `${prot}.${sig.slice(0, i)}${swapped}${sig.slice(i + 1)}`;
}

/**
 * A loopback HTTP server standing in for the authority's /jwks (and, when given,
 * /token and discovery). The JWKS carries the RSA key only; the ML-DSA-65 key is
 * PINNED in the app, never fetched.
 */
export async function startAuthorityServer(
  routes: { token?: () => unknown } = {},
): Promise<{ url: string; jwksUrl: string; close: () => Promise<void>; setKeys: (k: unknown[]) => void }> {
  let keys: unknown[] = [authority().rsa.jwk];
  const server: Server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    const path = (req.url ?? "").split("?")[0];
    if (path === "/jwks") return res.end(JSON.stringify({ keys }));
    if (path === "/token" && routes.token) return res.end(JSON.stringify(routes.token()));
    if (path === "/.well-known/openid-configuration") {
      const { port } = server.address() as AddressInfo;
      return res.end(JSON.stringify({ token_endpoint: `http://127.0.0.1:${port}/token` }));
    }
    res.statusCode = 404;
    res.end("{}");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const { port } = server.address() as AddressInfo;
  const url = `http://127.0.0.1:${port}`;
  return {
    url,
    jwksUrl: `${url}/jwks`,
    setKeys: (k) => {
      keys = k;
    },
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}
