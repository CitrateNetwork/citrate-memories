/**
 * Post-login return path (used by /connect's "Sign in" so the callback lands the
 * person back on /connect) must never become an open redirect. Also covers the
 * email-claim normalization the /connect status relies on.
 */
import { describe, expect, it } from "vitest";
import { safeReturnPath } from "./return-to";
import { emailClaims } from "./session";

describe("safeReturnPath", () => {
  it("keeps same-origin paths, including query and hash", () => {
    expect(safeReturnPath("/connect")).toBe("/connect");
    expect(safeReturnPath("/connect?tab=codex#steps")).toBe("/connect?tab=codex#steps");
  });

  it("falls back to / for anything that could leave the origin", () => {
    for (const bad of [
      null,
      undefined,
      "",
      "connect",
      "https://evil.example/",
      "//evil.example/",
      "/\\evil.example",
      "/\\/evil.example",
      "javascript:alert(1)",
      "/con\nnect",
      "/con\tnect",
      "/" + "a".repeat(600),
    ]) {
      expect(safeReturnPath(bad as string | null | undefined), String(bad)).toBe("/");
    }
  });
});

describe("emailClaims", () => {
  it("reads a verified email", () => {
    expect(emailClaims({ email: "reed@citrate.ai", email_verified: true })).toEqual({
      email: "reed@citrate.ai",
      emailVerified: true,
    });
  });

  it("accepts the string form some issuers emit", () => {
    expect(emailClaims({ email: "a@citrate.ai", email_verified: "true" }).emailVerified).toBe(true);
  });

  it("anything but true is unverified, and no email means unverified", () => {
    expect(emailClaims({ email: "a@citrate.ai", email_verified: false }).emailVerified).toBe(false);
    expect(emailClaims({ email: "a@citrate.ai", email_verified: 1 }).emailVerified).toBe(false);
    expect(emailClaims({ email: "a@citrate.ai" }).emailVerified).toBe(false);
    expect(emailClaims({ email_verified: true })).toEqual({ email: undefined, emailVerified: false });
    expect(emailClaims({ email: 7, email_verified: true })).toEqual({ email: undefined, emailVerified: false });
  });
});
