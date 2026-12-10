// The soak key sitting (2026-12-10, ceremony_kind soak) minted the identity ML-DSA-65 token key.
// Source: identity.pq_pin of the sitting's outputs file (POST-import sha256
// baeb62b99b77c92d78b72b88ea59296efe4f9664bd98d937ef21bcc4159c81af).
// The build pins exactly that key (webapp/src/lib/auth/identity-pq-pin.ts): its kid, one key (no rotation
// successor yet), 1952 bytes, and the SHA-256 of the key bytes.
import { createHash } from "node:crypto";
import { describe, expect, it } from "vitest";
import { parsePins } from "./citrate-pqc-jws";
import { IDENTITY_PQ_PIN } from "./identity-pq-pin";

describe("the committed identity pin is the soak sitting's key", () => {
  it("pins one key: kid citrate-soak-pq-a1058a139f423782, 1952 bytes, its SHA-256", () => {
    expect(parsePins(IDENTITY_PQ_PIN)).toHaveLength(1);
    const sep = IDENTITY_PQ_PIN.indexOf(":");
    expect(IDENTITY_PQ_PIN.slice(0, sep)).toBe("citrate-soak-pq-a1058a139f423782");
    const bytes = Buffer.from(IDENTITY_PQ_PIN.slice(sep + 1), "base64url");
    expect(bytes.length).toBe(1952);
    expect(createHash("sha256").update(bytes).digest("hex")).toBe(
      "a1058a139f423782aaa0ec14de950aba445a3dc7096c0023f3e00cb494fd8068",
    );
  });
});
