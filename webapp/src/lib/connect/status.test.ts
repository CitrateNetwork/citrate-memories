/**
 * /connect access-status logic: the email-domain rule (mirrors the gateway's
 * exact, verified-only domain match), gateway-error mapping, the copy the page
 * shows for every state, and defensive parsing of the BFF body.
 */
import { describe, expect, it } from "vitest";
import {
  accessFromGatewayError,
  buildStatus,
  describeStatus,
  isCitrateEmail,
  parseStatus,
  type ConnectAccess,
} from "./status";

describe("isCitrateEmail (exact, verified-only domain rule)", () => {
  it("accepts a verified @citrate.ai address, any case", () => {
    expect(isCitrateEmail("reed@citrate.ai", true)).toBe(true);
    expect(isCitrateEmail("Reed@Citrate.AI", true)).toBe(true);
  });

  it("never accepts an unverified address", () => {
    expect(isCitrateEmail("reed@citrate.ai", false)).toBe(false);
  });

  it("is exact: no subdomain, suffix, or prefix lookalikes", () => {
    expect(isCitrateEmail("x@sub.citrate.ai", true)).toBe(false);
    expect(isCitrateEmail("x@evilcitrate.ai", true)).toBe(false);
    expect(isCitrateEmail("x@citrate.ai.evil.example", true)).toBe(false);
  });

  it("uses the last @ and rejects malformed addresses", () => {
    expect(isCitrateEmail("a@citrate.ai@evil.example", true)).toBe(false);
    expect(isCitrateEmail("@citrate.ai", true)).toBe(false);
    expect(isCitrateEmail("reed@", true)).toBe(false);
    expect(isCitrateEmail(null, true)).toBe(false);
    expect(isCitrateEmail("", true)).toBe(false);
  });
});

describe("accessFromGatewayError", () => {
  it("401 means the session must be renewed", () => {
    expect(accessFromGatewayError(401, "invalid token")).toBe("signed_out");
  });
  it("403 no membership means no access", () => {
    expect(accessFromGatewayError(403, "no membership in org")).toBe("no_access");
  });
  it("any other 403 is a scoped member", () => {
    expect(accessFromGatewayError(403, "not authorized for resource")).toBe("limited");
  });
  it("404 / 429 / 5xx mean the check itself failed", () => {
    for (const s of [404, 429, 500, 502, 503]) expect(accessFromGatewayError(s, "x")).toBe("unavailable");
  });
});

describe("buildStatus", () => {
  it("an email with no verified flag is unverified and not a Citrate email", () => {
    const s = buildStatus("no_access", "reed@citrate.ai", undefined);
    expect(s.emailVerified).toBe(false);
    expect(s.citrateEmail).toBe(false);
  });
  it("verified requires an email to exist", () => {
    expect(buildStatus("granted", null, true).emailVerified).toBe(false);
  });
  it("a verified Citrate email is flagged", () => {
    expect(buildStatus("granted", "reed@citrate.ai", true).citrateEmail).toBe(true);
  });
});

describe("describeStatus copy", () => {
  const all: ConnectAccess[] = ["signed_out", "granted", "limited", "no_access", "unavailable"];

  it("granted says you have access and names the account", () => {
    const c = describeStatus(buildStatus("granted", "reed@citrate.ai", true));
    expect(c.tone).toBe("ok");
    expect(c.title).toBe("You have access");
    expect(c.body).toContain("reed@citrate.ai");
  });

  it("no_access with a non-Citrate email tells them to use their @citrate.ai account and contact ops", () => {
    const c = describeStatus(buildStatus("no_access", "reed@gmail.com", true));
    expect(c.tone).toBe("warn");
    expect(c.title).toContain("Signed in as reed@gmail.com, but no access");
    expect(c.body).toContain("verified @citrate.ai address");
    expect(c.body).toContain("Contact ops");
  });

  it("no_access with an unverified email asks them to verify first", () => {
    const c = describeStatus(buildStatus("no_access", "reed@citrate.ai", false));
    expect(c.body).toContain("not verified");
  });

  it("no_access with a verified Citrate email escalates to ops", () => {
    const c = describeStatus(buildStatus("no_access", "reed@citrate.ai", true));
    expect(c.body).toContain("did not grant access");
  });

  it("no_access with no email at all says so", () => {
    const c = describeStatus(buildStatus("no_access", null, false));
    expect(c.title).toContain("your Citrate account");
    expect(c.body).toContain("no email address");
  });

  it("every state has copy, and none of it uses an em-dash", () => {
    for (const a of all) {
      for (const email of [null, "reed@citrate.ai", "reed@gmail.com"]) {
        const c = describeStatus(buildStatus(a, email, true));
        expect(c.title.length).toBeGreaterThan(0);
        expect(c.body.length).toBeGreaterThan(0);
        expect(`${c.title} ${c.body}`).not.toMatch(/—/);
      }
    }
  });
});

describe("parseStatus (defensive)", () => {
  it("round-trips a well-formed body", () => {
    const s = parseStatus({ access: "granted", email: "reed@citrate.ai", emailVerified: true });
    expect(s).toEqual({ access: "granted", email: "reed@citrate.ai", emailVerified: true, citrateEmail: true });
  });
  it("an unknown access value or junk body is unavailable", () => {
    expect(parseStatus({ access: "admin" }).access).toBe("unavailable");
    expect(parseStatus(null).access).toBe("unavailable");
    expect(parseStatus("nope").access).toBe("unavailable");
  });
  it("ignores a non-string email and a truthy-but-not-true verified flag", () => {
    const s = parseStatus({ access: "no_access", email: 42, emailVerified: "yes" });
    expect(s.email).toBeNull();
    expect(s.emailVerified).toBe(false);
  });
});
