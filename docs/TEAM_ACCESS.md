---
title: Citrate Memories — Team Access (entitlement, allowlist, agent setup)
created: 2026-09-28
updated: 2026-12-19
branch: feat/connect-portal
author: Larry Klosowski (with Claude Opus 4.8; 2026-12-08 update with Claude Opus 5.5)
status: active
---

# Team access: how people get Citrate Memories

Access follows **identity**, not keys. An operator adds a teammate's email (or
wallet) to one allowlist; the teammate signs in with their Citrate account and is
**auto-provisioned** — no token is minted, copied, or pasted by anyone.

There are two layers, and both are keyed off the same login:

1. **Identity (`auth.citrate.ai`)** — who can sign in at all. Everyone uses their
   Citrate account (email + password with a verified-email step, passkey, or
   wallet).
2. **Authorization (this gateway)** — who is a member of the `citrate-federation`
   org and what they may read/write. This is the **team allowlist** below.

## Every Citrate employee: the `@citrate.ai` domain rule

Owner decision (2026-12-08, widened 2026-12-19): **a verified `@citrate.ai` email
is the whole qualification to read and to contribute**, with no per-person step.
Contribute means assert and propose; promoting someone else's proposal to
load-bearing stays with reviewers (see Roles). The live allowlist carries one
top-level `domains` rule next to `members`:

```json
{
  "members": [ ... ],
  "domains": [
    {
      "domain": "citrate.ai",
      "role": "Member",
      "scopes": [ { "resource_id": "*", "can_read": true, "can_write": true } ]
    }
  ]
}
```

How it matches (gateway side, `crates/mem-gateway/src/allowlist.rs`):

- Only a **verified** email counts (`email_verified: true` in the id_token). An
  employee who has not confirmed their email code yet is not matched.
- The domain is the part after the email's **last** `@` and must equal the rule
  **exactly** (case-insensitive): `citrate.ai` never matches `x.citrate.ai`,
  `evilcitrate.ai`, or `citrate.ai.evil.example`.
- A named `members` entry always wins over a domain rule, so an individual can be
  given more (for example `can_write` on a repo, or `OrgOwner`) or less than the
  domain default.
- Like every allowlist grant, it provisions on first authenticated request and
  then lives in `control.json`.

Employees onboard themselves at **https://memrizz.citrate.ai/connect** (see
"How a teammate connects" below).

## Granting a teammate (the one thing an operator does)

Anyone outside the domain rule (a contractor, a partner, a non-`@citrate.ai`
login) still needs a named entry. Edit the live allowlist on the gateway host:

```
$MEM_TEAM_ALLOWLIST        # production: /var/lib/memrizz/team-allowlist.json  (0600, NOT in git)
```

Add an entry to `members` (schema in [`deploy/team-allowlist.example.json`](../deploy/team-allowlist.example.json)):

```json
{
  "name": "Jordan — Acme Robotics",
  "email": "jordan@acme.example",
  "role": "ReadOnly",
  "scopes": [ { "resource_id": "*", "can_read": true } ]
}
```

That's the whole grant. No restart is needed — the gateway re-reads the file the
next time an unprovisioned person authenticates. The teammate then signs in
(browser at https://memrizz.citrate.ai, or via their agent) and is provisioned on
first call. To confirm:

```bash
sudo journalctl -u mem-gateway -f | grep JIT-provisioned   # watch for their sub
```

### Roles

| Role | Grants |
| --- | --- |
| `OrgOwner` | Implicit `*` read+write over the whole org (no `scopes` needed). Reviewer. |
| `Admin` | Implicit `*` read+write; manages memberships. Reviewer. |
| `Member` | Exactly the `scopes` you list (read and/or write per resource). Contributor. |
| `ReadOnly` | The `scopes` you list, with **write forced off** — read-only. |

**Contributor vs reviewer.** Write scope lets a person or their agent add to the
graph: `memory.assert` (a signed, attributed, append-only assertion),
`memory.propose_edge` (an edge that starts quarantined and is shown as
"(proposed)"), and `memory.merge_diff`. `memory.confirm_edge`, which makes a
proposal load-bearing and for a `supersedes` edge retires the target node, needs
a reviewer (`Admin` or `OrgOwner`). One exception: the author of an edge's target
node may confirm an edge onto their own node, so a contributor can retire their
own earlier claim. The existing second-party rule for `supersedes` / `refutes` /
`contradicts` on another principal's node still applies to reviewers. Give
someone `Admin` when they should review; that role also manages memberships.

`resource_id` is a repo tenant (e.g. `citrate-chain`) or `*` for all federation
knowledge. Give consumers `ReadOnly` + `{ "*": read }`. Grant `can_write`
(propose/assert) only to contributors, per repo.

### Matching rules (security)

- An entry matches on **verified email** (case-insensitive) **or** wallet address
  (lowercased). An **unverified** email never matches.
- The identity a person logs in with becomes an opaque `sub`; the allowlist maps
  their human identifier → that `sub` the first time, and the membership persists
  in `control.json` keyed by `sub`. Editing the allowlist later does not retroact
  on someone already provisioned — change their row in `control.json` (or remove
  the membership) to adjust an existing member.
- Fail-closed: a missing/broken allowlist provisions nobody; an unlisted person
  gets `403 no membership in org`.

### Removing / changing an existing member

The allowlist provisions on first login only. To revoke or change someone already
provisioned, edit `control.json` (`$MEM_GATEWAY_CONTROL_PATH`, production
`/var/lib/memrizz/control.json`): remove their membership object, or change its
`role`/`scopes`. Also remove them from the allowlist so they aren't re-provisioned
on their next login.

## How a teammate connects

Send them to **https://memrizz.citrate.ai/connect**. The portal signs them in
with their Citrate account, checks with the gateway whether they have access (and
explains why not, if they don't), and gives copy-paste setup for Claude Code,
Claude Desktop, Codex, Cursor, VS Code / Copilot, any MCP client, and headless
servers, plus a "tell your agent" prompt. The same paths are in
[`clients/README.md`](../clients/README.md):

- **Browser (no install)** — https://memrizz.citrate.ai. Best for non-technical
  use. [`clients/browser/README.md`](../clients/browser/README.md)
- **Claude Code** — the `citrate` plugin marketplace + `/citrate-memories-login`.
- **Codex** — [`clients/codex/README.md`](../clients/codex/README.md)
- **Cursor / any MCP client** — [`clients/cursor/README.md`](../clients/cursor/README.md)

For agent paths, the person signs in **once** with a browser login at the
identity layer (`python3 mcp-connector.py login`, which the agent can run for
them). The connector stores a rotating credential locally and mints fresh
identity tokens per call — there is no long-lived key on disk to leak, and
nothing to paste.

### Non-technical members

They never touch a terminal. Either:
- use the **browser** path (zero install), or
- tell their agent **"set up Citrate Memories and sign me in"** — the agent runs
  the one-time login; they just complete the sign-in in the browser tab.

## How it works under the hood (for maintainers)

- **Connector** (`scripts/mcp-connector.py`, served at
  `https://mem-gateway.citrate.ai/connector.py`): a single stdlib-Python file. In
  `login` mode it runs an RFC 8252 loopback PKCE flow against `auth.citrate.ai`
  using the first-party `memrizz` client (already registered with a
  `http://127.0.0.1:3000/auth/callback` loopback redirect) and stores the refresh
  token under `~/.citrate/memories-auth.json` (0600). In bridge mode it refreshes
  an id_token as needed and POSTs each MCP JSON-RPC line to `/mcp/u/:sub` with
  `Authorization: Bearer <id_token>` and `X-Citrate-PQ-Sig: <citrate_pq_sig>`.
  The second header is the id_token's detached ML-DSA-65 signature, which
  `auth.citrate.ai` returns next to every id_token (code, refresh and device
  grants). The gateway refuses an identity token without it, so the connector
  stores the pair together and replaces both on refresh. A credential file from
  before 2026-12-19 has no signature; the connector refreshes it on first use, no
  new login needed while the refresh token is valid.
- **Gateway** (`crates/mem-gateway`): the OIDC verifier reads `email` /
  `email_verified` / `wallet_address` in addition to `sub`; `gate()` (REST) and
  `byom()` (`/mcp/u/:sub`) both **JIT-provision** an unprovisioned caller from the
  allowlist (`crates/mem-gateway/src/allowlist.rs`), then persist the membership.
  `byom` accepts **either** an OIDC id_token (full membership authority) **or** an
  HS256 connect token (attenuated — the legacy webapp path). Everything is
  fail-closed and audited to the gateway audit chain.
- **Env** (systemd `mem-gateway.service`): `MEM_TEAM_ALLOWLIST` points at the live
  allowlist; unset ⇒ JIT off (unknown subs 403 as before).
- **Portal access check** (`webapp/src/app/api/connect/status/route.ts`): the
  `/connect` page asks the BFF, which verifies the session cookie (sub, `email`,
  `email_verified`) and then calls `GET /api/orgs/citrate-federation/health` on
  the gateway with the person's own bearer. That read runs the same membership
  gate (and JIT provisioning) as every agent call, so a first-time employee is
  provisioned by the check itself. 200 means access; 403 `no membership in org`
  means no grant; any other 403 means a repo-scoped member.

## Server-side / headless agents (e.g. Hermes): device-code sign-in

The browser loopback login needs a local browser, so it does not fit an agent on
a remote host, in a container, or behind SSH. For those, the connector has an
**RFC 8628 device authorization grant**:

```bash
mkdir -p ~/.citrate
curl -fsSL https://mem-gateway.citrate.ai/connector.py -o ~/.citrate/mcp-connector.py
python3 ~/.citrate/mcp-connector.py login --device
```

It prints a link (`https://auth.citrate.ai/device`) and a short code. The person
opens the link on any device, enters the code, and signs in with their
`@citrate.ai` account; the connector polls until they finish and then stores the
same `~/.citrate/memories-auth.json` (0600) as the browser login, with the same
refresh behavior. Run the agent as the same OS user that ran the login.

How it works:

- The device endpoint is read from discovery
  (`device_authorization_endpoint` in `https://auth.citrate.ai/.well-known/openid-configuration`),
  never hardcoded; the connector refuses cleanly if discovery does not advertise
  it or does not list `urn:ietf:params:oauth:grant-type:device_code` in
  `grant_types_supported`.
- Same public `memrizz` client and scope (`openid profile wallet offline_access`)
  as the loopback login, so the id_token audience and the gateway's verification
  are unchanged.
- Polling follows the RFC: the server's `interval` (default 5 s),
  `authorization_pending` keeps waiting, `slow_down` adds 5 s for every later
  poll, `access_denied` and `expired_token` stop with a clear message, and the
  code's `expires_in` bounds the loop. A transient network error backs off and
  retries within that deadline.
- Verified 2026-12-08 against production: discovery advertises the grant, and a
  device authorization request for `client_id=memrizz` returns a `user_code`
  with `verification_uri` `https://auth.citrate.ai/device`; polling returns
  `authorization_pending` until the user approves.

The operator-issued connect token (`/connect/token`) remains available for
service accounts with no human to approve a code.
