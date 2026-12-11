/**
 * Source tripwire for the OIDC callback client component (CONSUMER-VERIFIERS): the
 * server refuses an id_token without its detached ML-DSA-65 half, so the callback must
 * hand the /token response's `citrate_pq_sig` to /api/auth/session, and must not
 * substitute the access token for a missing id_token.
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";

const page = readFileSync(join(__dirname, "..", "..", "components", "auth", "CallbackClient.tsx"), "utf8");

describe("OIDC callback forwards the ML-DSA-65 signature", () => {
  it("posts citrate_pq_sig from the token response to /api/auth/session", () => {
    const post = page.slice(page.indexOf('fetch("/api/auth/session"'));
    expect(post).toMatch(/citrate_pq_sig:\s*tok\.citrate_pq_sig/);
  });

  it("never falls back to the access token as the id_token", () => {
    expect(page).not.toMatch(/tok\.id_token\s*\|\|\s*tok\.access_token/);
  });
});
