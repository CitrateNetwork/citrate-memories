"use client";

/**
 * The /connect onboarding portal. Three parts, top to bottom:
 *  1. Access: sign in with the existing auth seam (useAuth), then ask the BFF
 *     (`/api/connect/status`) whether the gateway grants this identity access.
 *  2. "Tell your agent": one prompt to paste into any agent that can run shell.
 *  3. Per-agent tabs with the exact config for each client (src/lib/connect/agents.ts).
 *
 * Rendered by a force-dynamic server page (see src/app/connect/page.tsx) so the
 * nonce CSP stamps its scripts.
 */
import { useEffect, useMemo, useState } from "react";
import Link from "next/link";
import { MIcon } from "@/components/icons";
import { useAuth } from "@/lib/auth/client";
import {
  agentGuides,
  CONNECTOR_PATH_PLACEHOLDER,
  CONNECTOR_URL,
  tellYourAgentPrompt,
  type AgentId,
} from "@/lib/connect/agents";
import {
  buildStatus,
  CITRATE_EMAIL_DOMAIN,
  describeStatus,
  OPS_CONTACT,
  parseStatus,
  type ConnectStatus,
} from "@/lib/connect/status";

function CopyBlock({ text, label }: { text: string; label: string }) {
  const [copied, setCopied] = useState(false);
  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      setTimeout(() => setCopied(false), 1800);
    } catch {
      setCopied(false);
    }
  }
  return (
    <div className="code-block portal-code">
      <button
        className="icon-btn copy-fab"
        title={copied ? "Copied" : `Copy ${label}`}
        aria-label={copied ? "Copied" : `Copy ${label}`}
        onClick={() => void copy()}
      >
        <MIcon name={copied ? "check" : "copy"} size={15} />
      </button>
      <pre>{text}</pre>
    </div>
  );
}

function useConnectStatus(ready: boolean, authenticated: boolean) {
  const [fetched, setFetched] = useState<ConnectStatus | null>(null);
  const [nonce, setNonce] = useState(0);

  useEffect(() => {
    if (!ready || !authenticated) return;
    let alive = true;
    (async () => {
      try {
        const res = await fetch("/api/connect/status", { cache: "no-store" });
        const body = res.ok ? await res.json() : { access: "unavailable" };
        if (alive) setFetched(parseStatus(body));
      } catch {
        if (alive) setFetched(buildStatus("unavailable", null, false));
      }
    })();
    return () => {
      alive = false;
    };
  }, [ready, authenticated, nonce]);

  const status: ConnectStatus | null = !ready
    ? null
    : !authenticated
      ? buildStatus("signed_out", null, false)
      : fetched;
  return { status, recheck: () => { setFetched(null); setNonce((n) => n + 1); } };
}

function AccessCard() {
  const auth = useAuth();
  const { status, recheck } = useConnectStatus(auth.ready, auth.authenticated);
  const copy = status ? describeStatus(status) : null;
  const icon = copy?.tone === "ok" ? "check" : copy?.tone === "warn" ? "info" : "shield";

  return (
    <div className="cn-card portal-access" data-tone={copy?.tone ?? "info"}>
      <div className="portal-step-n">1</div>
      <div className="portal-access-body">
        <span className="eyebrow">Your access</span>
        {!copy ? (
          <h3>Checking your access...</h3>
        ) : (
          <>
            <h3>
              <span className="portal-tone"><MIcon name={icon} size={16} /></span>
              {copy.title}
            </h3>
            <p className="sub">{copy.body}</p>
          </>
        )}
        <div className="portal-actions">
          {status?.access === "signed_out" ? (
            <button className="btn-primary-lg" onClick={() => void auth.login("/connect")}>
              Sign in with your @{CITRATE_EMAIL_DOMAIN} account
            </button>
          ) : null}
          {status && status.access !== "signed_out" ? (
            <>
              {status.access === "unavailable" || status.access === "no_access" ? (
                <button className="portal-btn" onClick={recheck}>
                  <MIcon name="refresh" size={14} /> Check again
                </button>
              ) : null}
              <button className="portal-btn" onClick={() => void auth.logout()}>
                Use a different account
              </button>
            </>
          ) : null}
        </div>
      </div>
    </div>
  );
}

export function ConnectPortal() {
  const [agent, setAgent] = useState<AgentId>("claude-code");
  const [path, setPath] = useState("");
  const guides = useMemo(() => agentGuides(path), [path]);
  const guide = guides.find((g) => g.id === agent) ?? guides[0];
  const prompt = useMemo(() => tellYourAgentPrompt(), []);
  const usesPath = guide.steps.some((s) => s.code?.includes(path.trim() || CONNECTOR_PATH_PLACEHOLDER));

  return (
    <div className="portal">
      <header className="portal-top">
        <Link href="/" className="portal-brand"><b>Memrizz</b></Link>
        <span className="portal-crumb">/ connect</span>
        <div className="spacer" />
        <Link href="/" className="portal-btn">Open the constellation</Link>
      </header>

      <main className="portal-inner">
        <div className="route-head">
          <span className="eyebrow">Citrate Memories over MCP</span>
          <h1>Connect your agent</h1>
          <p>
            Citrate Memories is the team&rsquo;s shared, always-current memory of every Citrate repo.
            Connect Claude, Codex, Cursor, Copilot, or any MCP client and it can recall decisions,
            specs, and history while it works. Access follows your Citrate login: every verified
            @{CITRATE_EMAIL_DOMAIN} email can read all repos. There is no key to copy or paste.
          </p>
        </div>

        <AccessCard />

        <div className="cn-card portal-card">
          <div className="portal-step-n">2</div>
          <div className="portal-card-body">
            <span className="eyebrow">Easiest</span>
            <h3>Tell your agent</h3>
            <p className="sub">
              Paste this into any agent that can run commands (Claude Code, Codex, Cursor agent, and
              others). It does the setup; you only finish the sign-in in your browser.
            </p>
            <CopyBlock text={prompt} label="prompt" />
          </div>
        </div>

        <div className="cn-card portal-card">
          <div className="portal-step-n">3</div>
          <div className="portal-card-body">
            <span className="eyebrow">Or set it up yourself</span>
            <h3>Pick your agent</h3>
            <p className="sub">
              Every client runs the same small connector (
              <a className="portal-link" href={CONNECTOR_URL}>connector.py</a>
              , Python 3 standard library only). Sign in once and it keeps a rotating credential
              under ~/.citrate/ (readable only by you).
            </p>

            <div className="code-tabs portal-tabs" role="tablist">
              {guides.map((g) => (
                <button
                  key={g.id}
                  role="tab"
                  aria-selected={agent === g.id}
                  className={"code-tab" + (agent === g.id ? " on" : "")}
                  onClick={() => setAgent(g.id)}
                >
                  {g.label}
                </button>
              ))}
            </div>

            <p className="portal-blurb">{guide.blurb}</p>

            {usesPath ? (
              <label className="portal-path">
                <span>Connector path on this machine</span>
                <input
                  className="field-mono"
                  value={path}
                  placeholder={CONNECTOR_PATH_PLACEHOLDER}
                  spellCheck={false}
                  onChange={(e) => setPath(e.target.value)}
                />
              </label>
            ) : null}

            <ol className="portal-steps">
              {guide.steps.map((s, i) => (
                <li key={`${guide.id}-${i}`}>
                  <div className="portal-step-title">{s.title}</div>
                  {s.code ? <CopyBlock text={s.code} label={s.title.toLowerCase()} /> : null}
                  {s.note ? <p className="portal-note">{s.note}</p> : null}
                </li>
              ))}
            </ol>
          </div>
        </div>

        <div className="cn-card portal-card">
          <div className="portal-card-body">
            <span className="eyebrow">If something goes wrong</span>
            <h3>Troubleshooting</h3>
            <table className="portal-table">
              <tbody>
                <tr>
                  <td className="mono">not signed in</td>
                  <td>No stored credential yet. Run the sign-in step for your agent.</td>
                </tr>
                <tr>
                  <td className="mono">no membership in org (403)</td>
                  <td>
                    Your login is not a verified @{CITRATE_EMAIL_DOMAIN} email. Sign in again with your
                    @{CITRATE_EMAIL_DOMAIN} account, or contact ops at {OPS_CONTACT}.
                  </td>
                </tr>
                <tr>
                  <td className="mono">session expired ... run login</td>
                  <td>The stored credential lapsed. Run the sign-in step again.</td>
                </tr>
                <tr>
                  <td className="mono">cannot bind 127.0.0.1:3000</td>
                  <td>Something else is using port 3000, or there is no local browser. Use the device-code sign-in from the Remote server tab.</td>
                </tr>
              </tbody>
            </table>
          </div>
        </div>
      </main>
    </div>
  );
}
