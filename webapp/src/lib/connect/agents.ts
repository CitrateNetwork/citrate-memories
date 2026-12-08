/**
 * Per-agent setup instructions for the /connect portal. Every snippet here is
 * the same shape as the checked-in client guides (clients/README.md,
 * clients/codex/README.md, clients/cursor/README.md, the Claude Code plugin's
 * .mcp.json); the tests parse each JSON/TOML block to keep them honest.
 *
 * All agents use the one stdlib-Python connector served by the gateway. It is a
 * stdio MCP server that signs in once at auth.citrate.ai and then mints fresh
 * identity tokens per call, so there is no key in any of these configs.
 */

export const GATEWAY_ORIGIN = "https://mem-gateway.citrate.ai";
export const ISSUER = "https://auth.citrate.ai";
export const CONNECTOR_URL = `${GATEWAY_ORIGIN}/connector.py`;
export const PORTAL_URL = "https://memrizz.citrate.ai/connect";
export const SERVER_NAME = "citrate-memories";

/** Where the download step puts the connector (shell form, `~` expands). */
export const CONNECTOR_SHELL_PATH = "~/.citrate/mcp-connector.py";
/** Placeholder shown until the person types their own absolute path. */
export const CONNECTOR_PATH_PLACEHOLDER = "/ABSOLUTE/PATH/TO/.citrate/mcp-connector.py";

export const ENV = {
  MEM_GATEWAY_ORIGIN: GATEWAY_ORIGIN,
  MEM_ISSUER: ISSUER,
} as const;

export type AgentId =
  | "claude-code"
  | "claude-desktop"
  | "codex"
  | "cursor"
  | "vscode"
  | "generic"
  | "headless";

export interface Step {
  title: string;
  /** Text to show in a code block with a copy button. */
  code?: string;
  /** Optional plain-language note under the step. */
  note?: string;
}

export interface AgentGuide {
  id: AgentId;
  label: string;
  /** One-line summary under the tab strip. */
  blurb: string;
  steps: Step[];
}

export const DOWNLOAD_CMD = `mkdir -p ~/.citrate
curl -fsSL ${CONNECTOR_URL} -o ${CONNECTOR_SHELL_PATH}
chmod +x ${CONNECTOR_SHELL_PATH}`;

export const LOGIN_CMD = `python3 ${CONNECTOR_SHELL_PATH} login`;
export const DEVICE_LOGIN_CMD = `python3 ${CONNECTOR_SHELL_PATH} login --device`;

/** Prints the absolute connector path to paste into a config. */
export const WHERE_CMD = `python3 -c "import os; print(os.path.expanduser('${CONNECTOR_SHELL_PATH}'))"`;

/** Normalize the person's typed path; empty falls back to the placeholder. */
export function connectorPath(input: string | null | undefined): string {
  const t = (input ?? "").trim();
  return t || CONNECTOR_PATH_PLACEHOLDER;
}

/** The stdio server block shared by Claude Desktop and Cursor (`mcpServers`). */
export function mcpServersJson(path: string): string {
  return JSON.stringify(
    { mcpServers: { [SERVER_NAME]: { command: "python3", args: [path], env: { ...ENV } } } },
    null,
    2,
  );
}

/** VS Code / GitHub Copilot: `.vscode/mcp.json` uses `servers` and an explicit `type`. */
export function vscodeJson(path: string): string {
  return JSON.stringify(
    { servers: { [SERVER_NAME]: { type: "stdio", command: "python3", args: [path], env: { ...ENV } } } },
    null,
    2,
  );
}

/** Codex: `~/.codex/config.toml`. JSON string escaping is valid TOML basic-string escaping. */
export function codexToml(path: string): string {
  const s = (v: string) => JSON.stringify(v);
  return `[mcp_servers.${SERVER_NAME}]
command = "python3"
args = [${s(path)}]
env = { MEM_GATEWAY_ORIGIN = ${s(ENV.MEM_GATEWAY_ORIGIN)}, MEM_ISSUER = ${s(ENV.MEM_ISSUER)} }`;
}

/** The generic stdio command line any MCP client can run. */
export function genericCommand(path: string): string {
  return `command:  python3
args:     ${path}
env:      MEM_GATEWAY_ORIGIN=${ENV.MEM_GATEWAY_ORIGIN}
          MEM_ISSUER=${ENV.MEM_ISSUER}`;
}

/** The copy-paste prompt for "let my agent do it". */
export function tellYourAgentPrompt(): string {
  return `Set up Citrate Memories and sign me in.

1. Download the connector: curl -fsSL ${CONNECTOR_URL} -o ${CONNECTOR_SHELL_PATH} (create ~/.citrate first).
2. Run: ${LOGIN_CMD}
   It opens my browser so I can sign in with my @citrate.ai account. If this machine has no browser, run "${DEVICE_LOGIN_CMD}" instead and show me the code and link it prints.
3. Add a stdio MCP server named "${SERVER_NAME}" to your MCP config: command "python3", args [the absolute path of ${CONNECTOR_SHELL_PATH}], env MEM_GATEWAY_ORIGIN=${ENV.MEM_GATEWAY_ORIGIN} and MEM_ISSUER=${ENV.MEM_ISSUER}.
4. Tell me when it is connected (I may need to restart you).

Setup guide: ${PORTAL_URL}`;
}

const getConnector: Step = {
  title: "Get the connector (once)",
  code: DOWNLOAD_CMD,
  note: "A single Python file with no dependencies. The download URL is public and holds no secrets.",
};

const signIn: Step = {
  title: "Sign in (once)",
  code: LOGIN_CMD,
  note: "Your browser opens to auth.citrate.ai. Sign in with your @citrate.ai account. When it prints \"signed in as ...\" you are done; nothing to copy or paste.",
};

const findPath: Step = {
  title: "Find your connector's absolute path",
  code: WHERE_CMD,
  note: "Configs below need the absolute path (~ is not expanded there). Paste it into the path box above and every snippet updates.",
};

export function agentGuides(pathInput: string | null | undefined): AgentGuide[] {
  const path = connectorPath(pathInput);
  return [
    {
      id: "claude-code",
      label: "Claude Code",
      blurb: "The plugin bundles the connector and the MCP server. No config file to edit.",
      steps: [
        {
          title: "Install the plugin (in Claude Code)",
          code: `/plugin marketplace add CitrateNetwork/citrate-memories
/plugin install citrate-memories@citrate`,
        },
        {
          title: "Sign in",
          code: "/citrate-memories-login",
          note: "Opens your browser at auth.citrate.ai. After it says \"signed in as ...\", restart Claude Code or run /mcp and reconnect citrate-memories.",
        },
        {
          title: "Try it",
          code: "Using citrate memories, what's the latest on citrate-chain?",
        },
      ],
    },
    {
      id: "claude-desktop",
      label: "Claude Desktop",
      blurb: "Claude Desktop runs the connector as a local stdio MCP server.",
      steps: [
        getConnector,
        signIn,
        findPath,
        {
          title: "Add the server to claude_desktop_config.json",
          code: mcpServersJson(path),
          note: "Settings, Developer, Edit Config opens the file (macOS: ~/Library/Application Support/Claude/claude_desktop_config.json; Windows: %APPDATA%\\Claude\\claude_desktop_config.json). Merge this into any existing \"mcpServers\", save, and fully quit and reopen Claude Desktop.",
        },
      ],
    },
    {
      id: "codex",
      label: "Codex",
      blurb: "Codex supports stdio MCP servers in ~/.codex/config.toml.",
      steps: [
        getConnector,
        signIn,
        findPath,
        {
          title: "Add the server to ~/.codex/config.toml",
          code: codexToml(path),
          note: "Restart Codex after saving.",
        },
      ],
    },
    {
      id: "cursor",
      label: "Cursor",
      blurb: "Cursor reads stdio MCP servers from ~/.cursor/mcp.json.",
      steps: [
        getConnector,
        signIn,
        findPath,
        {
          title: "Add the server to ~/.cursor/mcp.json",
          code: mcpServersJson(path),
          note: "Create the file if it is missing, or merge into its existing \"mcpServers\". Reload Cursor.",
        },
      ],
    },
    {
      id: "vscode",
      label: "VS Code / Copilot",
      blurb: "VS Code (GitHub Copilot agent mode) reads MCP servers from .vscode/mcp.json under a \"servers\" key.",
      steps: [
        getConnector,
        signIn,
        findPath,
        {
          title: "Add the server to .vscode/mcp.json",
          code: vscodeJson(path),
          note: "Put it in your workspace's .vscode/mcp.json (or your user MCP config). Note the key is \"servers\", not \"mcpServers\". Start the server from the MCP view, then use Copilot in agent mode.",
        },
      ],
    },
    {
      id: "generic",
      label: "Any MCP client",
      blurb: "Any client that can launch a stdio MCP server works the same way.",
      steps: [
        {
          title: "Download and sign in",
          code: `mkdir -p ~/.citrate
curl -fsSL ${CONNECTOR_URL} -o ${CONNECTOR_SHELL_PATH} && ${LOGIN_CMD}`,
        },
        {
          title: "Point your client at the connector",
          code: genericCommand(path),
          note: "Register it as a stdio server named citrate-memories. The env values are the defaults, so clients without env support work too.",
        },
      ],
    },
    {
      id: "headless",
      label: "Remote server / headless",
      blurb: "For an agent on a remote host or in a container with no browser: sign in with a one-time code from any device.",
      steps: [
        getConnector,
        {
          title: "Sign in with a device code",
          code: DEVICE_LOGIN_CMD,
          note: "It prints a link (auth.citrate.ai/device) and a short code. Open the link on your laptop or phone, enter the code, and sign in with your @citrate.ai account. The server finishes on its own and stores the same rotating credential as the browser login.",
        },
        {
          title: "Point the agent at the connector",
          code: genericCommand(path),
          note: "Use the absolute path on that server. The credential lives in ~/.citrate/memories-auth.json (0600) of the account that ran the login, so run the agent as that same user.",
        },
      ],
    },
  ];
}
