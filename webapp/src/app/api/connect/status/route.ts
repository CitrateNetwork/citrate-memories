/**
 * GET /api/connect/status: does the signed-in caller have Citrate Memories
 * access? Backs the /connect onboarding portal.
 *
 * Data source (Rule 7): the verified OIDC session (sub, email, email_verified)
 * from `verifySession`, then the mem-gateway membership gate via the Org-scoped
 * `GET /api/orgs/citrate-federation/health` read with the caller's own bearer.
 * That gate is the same one every agent call passes through, and it runs
 * just-in-time provisioning from the team allowlist, so a first-time
 * @citrate.ai employee is provisioned by this very check.
 *
 * Always answers 200 with a {@link ConnectStatus} (the state is data, not an
 * HTTP error) except when the per-account rate limit sheds load (429).
 */
import { verifySession, tokenFromRequest, pqSigFromRequest } from "@/lib/auth/session";
import { checkRateLimit, clientIp } from "@/lib/api/ratelimit";
import { gateway, GatewayError } from "@/lib/gateway/client";
import { publicGatewayMessage } from "@/lib/gateway/bff";
import { accessFromGatewayError, buildStatus, CONNECT_ORG, type ConnectAccess } from "@/lib/connect/status";

export const dynamic = "force-dynamic";

/** Status checks per second per (account, IP); the page asks once per load. */
const STATUS_RATE_PER_SEC = 2;

export async function GET(req: Request): Promise<Response> {
  const session = await verifySession(req);
  if (!session.authenticated || !session.sub) {
    return Response.json(buildStatus("signed_out", null, false), {
      headers: { "cache-control": "no-store" },
    });
  }

  const rl = await checkRateLimit(`connect-status:${session.sub}:${clientIp(req)}`, STATUS_RATE_PER_SEC);
  if (!rl.ok) {
    return Response.json(
      { error: "rate_limited" },
      { status: 429, headers: rl.retryAfter ? { "retry-after": String(rl.retryAfter) } : {} },
    );
  }

  let access: ConnectAccess;
  try {
    await gateway.orgHealth({ sub: session.sub, token: tokenFromRequest(req), pqSig: pqSigFromRequest(req) }, CONNECT_ORG);
    access = "granted";
  } catch (e) {
    access = e instanceof GatewayError ? accessFromGatewayError(e.status, publicGatewayMessage(e)) : "unavailable";
  }

  return Response.json(buildStatus(access, session.email, session.emailVerified), {
    headers: { "cache-control": "no-store" },
  });
}
