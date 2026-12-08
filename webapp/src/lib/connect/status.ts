/**
 * Connect portal (/connect) access status: the pure logic shared by the BFF
 * route (`/api/connect/status`) and the page. No I/O here, so every branch is
 * unit-tested.
 *
 * Data source (Rule 7): the caller's verified OIDC session (email +
 * email_verified claims from auth.citrate.ai) and the mem-gateway membership
 * gate, probed with the Org-scoped `/api/orgs/:org/health` read. The gateway is
 * the authority on access; the email-domain check here only explains a denial.
 */

/** The Org every Citrate employee is provisioned into. */
export const CONNECT_ORG = "citrate-federation";

/** Verified emails on this domain are auto-granted read access by the gateway. */
export const CITRATE_EMAIL_DOMAIN = "citrate.ai";

/** Where people go when the gateway denies a verified Citrate address. */
export const OPS_CONTACT = "team@citrate.ai";

export type ConnectAccess =
  /** No valid session: show the sign-in step. */
  | "signed_out"
  /** The gateway let the caller read the whole Org. */
  | "granted"
  /** A member, but scoped to specific repos rather than all of them. */
  | "limited"
  /** Signed in, but the gateway has no membership for this identity. */
  | "no_access"
  /** The gateway could not answer (down, misconfigured, rate limited). */
  | "unavailable";

export interface ConnectStatus {
  access: ConnectAccess;
  /** The identity's email claim, when present. */
  email: string | null;
  emailVerified: boolean;
  /** True when the email is a verified address on {@link CITRATE_EMAIL_DOMAIN}. */
  citrateEmail: boolean;
}

/**
 * Exact-domain match on the part after the last `@`, case-insensitive, and only
 * for a verified address. `x@evil-citrate.ai` and `x@citrate.ai.evil` do not
 * match; neither does a subdomain, mirroring the gateway's exact domain rule.
 */
export function isCitrateEmail(email: string | null | undefined, verified: boolean): boolean {
  if (!verified || !email) return false;
  const at = email.lastIndexOf("@");
  if (at <= 0 || at === email.length - 1) return false;
  return email.slice(at + 1).trim().toLowerCase() === CITRATE_EMAIL_DOMAIN;
}

/**
 * Map a gateway refusal to an access state. `message` is the gateway's own
 * `error` string (see `publicGatewayMessage`).
 *  - 401: the gateway rejected the session token (expired or wrong audience),
 *    so the person needs to sign in again.
 *  - 403 "no membership in org": no grant at all.
 *  - any other 403: a member whose scopes do not cover every repo.
 *  - everything else (404 unknown org, 429, 5xx): the check itself failed.
 */
export function accessFromGatewayError(status: number, message: string): ConnectAccess {
  if (status === 401) return "signed_out";
  if (status === 403) return /no membership/i.test(message) ? "no_access" : "limited";
  return "unavailable";
}

export function buildStatus(
  access: ConnectAccess,
  email: string | null | undefined,
  emailVerified: boolean | undefined,
): ConnectStatus {
  const e = email ?? null;
  const v = Boolean(e) && emailVerified === true;
  return { access, email: e, emailVerified: v, citrateEmail: isCitrateEmail(e, v) };
}

export type StatusTone = "ok" | "warn" | "info";

export interface StatusCopy {
  tone: StatusTone;
  title: string;
  body: string;
}

/** The headline and explanation the page shows for a status. */
export function describeStatus(s: ConnectStatus): StatusCopy {
  const who = s.email ?? "your Citrate account";
  switch (s.access) {
    case "signed_out":
      return {
        tone: "info",
        title: "Sign in to check your access",
        body: `Sign in with your @${CITRATE_EMAIL_DOMAIN} account. Every verified @${CITRATE_EMAIL_DOMAIN} email gets read access to all Citrate repos automatically.`,
      };
    case "granted":
      return {
        tone: "ok",
        title: "You have access",
        body: `Signed in as ${who}. You can read every Citrate repo in Citrate Memories. Pick your agent below and follow the steps.`,
      };
    case "limited":
      return {
        tone: "ok",
        title: "You have scoped access",
        body: `Signed in as ${who}. Your membership covers specific repos rather than all of them, so your agent can read those repos only. Contact ops at ${OPS_CONTACT} if you need wider access.`,
      };
    case "no_access": {
      let why: string;
      if (!s.email) {
        why = `This account has no email address on it. Access is granted to verified @${CITRATE_EMAIL_DOMAIN} emails.`;
      } else if (!s.emailVerified) {
        why = `Your email is not verified yet. Confirm the code we emailed you at sign-in, then sign in again.`;
      } else if (!s.citrateEmail) {
        why = `Your email must be a verified @${CITRATE_EMAIL_DOMAIN} address. Sign out and sign in with your @${CITRATE_EMAIL_DOMAIN} account.`;
      } else {
        why = `Your @${CITRATE_EMAIL_DOMAIN} email is verified, but the gateway did not grant access.`;
      }
      return {
        tone: "warn",
        title: `Signed in as ${who}, but no access`,
        body: `${why} Contact ops at ${OPS_CONTACT} if this looks wrong.`,
      };
    }
    case "unavailable":
      return {
        tone: "warn",
        title: "Could not check your access",
        body: "The memory gateway did not answer just now. The setup steps below still apply; reload in a minute to check again.",
      };
  }
}

/** Parse the BFF response body defensively (the page never trusts its shape). */
export function parseStatus(body: unknown): ConnectStatus {
  const b = (body ?? {}) as Partial<ConnectStatus>;
  const known: ConnectAccess[] = ["signed_out", "granted", "limited", "no_access", "unavailable"];
  const access = known.includes(b.access as ConnectAccess) ? (b.access as ConnectAccess) : "unavailable";
  return buildStatus(access, typeof b.email === "string" ? b.email : null, b.emailVerified === true);
}
