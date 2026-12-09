import type { Metadata } from "next";
import { ConnectPortal } from "@/components/connect/ConnectPortal";
import { AuthProvider } from "@/lib/auth/client";

/**
 * /connect: the employee onboarding portal for Citrate Memories over MCP.
 *
 * Server component so `force-dynamic` takes effect: the per-request nonce CSP
 * (src/proxy.ts) only stamps framework scripts on dynamically-rendered routes. A
 * statically-prerendered client page ships scripts with no nonce, which
 * `script-src 'strict-dynamic'` blocks, and the page would never hydrate (the
 * same trap `/` and `/auth/callback` hit; same fix).
 */
export const dynamic = "force-dynamic";

export const metadata: Metadata = {
  title: "Connect your agent | Citrate Memories",
  description:
    "Connect Claude Code, Claude Desktop, Codex, Cursor, VS Code, or any MCP client to Citrate Memories with your @citrate.ai account.",
};

export default function ConnectRoute() {
  return (
    <AuthProvider>
      <ConnectPortal />
    </AuthProvider>
  );
}
