---
description: Sign in to Citrate Memories (opens your browser at the identity layer; no key to paste)
---

Run the Citrate Memories sign-in for this user. This performs a one-time,
browser-based login at the Citrate identity layer (`auth.citrate.ai`) and stores
a rotating credential locally — the user never copies or pastes a token.

Do this:

1. Run:

   ```bash
   python3 "${CLAUDE_PLUGIN_ROOT}/mcp-connector.py" login
   ```

2. A browser tab opens to the Citrate sign-in page. Tell the user to sign in
   with their Citrate account (the same login as the rest of the Citrate tools).
   If the browser does not open, the command prints a URL in the terminal — tell
   the user to paste it into their browser.

3. When it prints `signed in as …`, sign-in succeeded. The `citrate-memories`
   MCP server will now answer from the shared knowledge DAG. If the server was
   already running, ask the user to reconnect it (restart Claude Code, or
   `/mcp` → reconnect).

Notes:
- Access follows the user's **email/identity**, not a key. Every verified
  `@citrate.ai` email can read all repos. If sign-in works but memory calls
  return `no membership in org` (403), the user signed in with an account that is
  not a verified `@citrate.ai` email and is not on the team allowlist (see
  `docs/TEAM_ACCESS.md`, or https://memrizz.citrate.ai/connect to check access).
- The login needs a local browser. On a headless/server host (no browser, SSH,
  container), run the device-code sign-in instead and relay the link and code it
  prints to the user:

  ```bash
  python3 "${CLAUDE_PLUGIN_ROOT}/mcp-connector.py" login --device
  ```
