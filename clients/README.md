# Connect to Citrate Memories — pick your path

Citrate Memories is the team's shared, always-current memory of every Citrate
repo. Access follows your **identity**: every verified `@citrate.ai` email can
read all repos automatically, and anyone else is added to the team allowlist by
an operator. There's no key to copy or paste.

**Fastest path: https://memrizz.citrate.ai/connect** signs you in, confirms your
access, and gives copy-paste setup for every agent below.

## Just want to look things up? (no install)

Go to **https://memrizz.citrate.ai** and sign in with your Citrate account. Done.
This is the right path for most non-technical use. See
[`browser/README.md`](browser/README.md).

## Want your AI agent to pull from memory?

You sign in once (a browser login at the identity layer), then your agent can
recall the federation's knowledge while it works. Pick your client:

| Client | Guide |
| --- | --- |
| **Claude Code** | Install the plugin (below), then `/citrate-memories-login`. |
| **Codex** | [`codex/README.md`](codex/README.md) |
| **Cursor / any MCP client** | [`cursor/README.md`](cursor/README.md) |
| **Claude Desktop, VS Code / Copilot** | https://memrizz.citrate.ai/connect (same connector; config snippets per client) |
| **Remote server / headless agent** | [Headless sign-in](#server-side--headless-agents-no-browser) below |

### Claude Code plugin (the no-config path)

```
/plugin marketplace add CitrateNetwork/citrate-memories
/plugin install citrate-memories@citrate
/citrate-memories-login
```

The plugin bundles the connector and adds the `citrate-memories` MCP server; the
login command opens your browser to sign in. After it says `signed in as …`,
reconnect the server (restart Claude Code or `/mcp` → reconnect) and ask:
"Using citrate memories, what's the latest on <repo>?"

## Non-technical, but your agent should do the setup

You don't have to run any commands yourself. Tell your agent (Claude Code,
Codex, …): **"Set up Citrate Memories and sign me in."** It runs the one-time
login for you; you just complete the sign-in in the browser tab that opens.

## Server-side / headless agents (no browser)

On a remote server, in a container, or over SSH, sign in with a one-time code
instead of a local browser (RFC 8628 device flow):

```bash
mkdir -p ~/.citrate
curl -fsSL https://mem-gateway.citrate.ai/connector.py -o ~/.citrate/mcp-connector.py
python3 ~/.citrate/mcp-connector.py login --device
```

It prints a link (`https://auth.citrate.ai/device`) and a short code. Open the
link on your laptop or phone, enter the code, and sign in with your `@citrate.ai`
account. The server finishes on its own and stores the same rotating credential
as the browser login. Then point the agent at
`python3 /absolute/path/to/.citrate/mcp-connector.py` as a stdio MCP server,
running as the same OS user.

## Notes

- **Entitlement:** if sign-in works but memory calls return `no membership in
  org` (403), your login is not a verified `@citrate.ai` email and you are not
  on the allowlist. Sign in with your `@citrate.ai` account, or ask an operator.
  See [`../docs/TEAM_ACCESS.md`](../docs/TEAM_ACCESS.md).
