/**
 * The /connect snippets must match the checked-in client guides byte-for-shape,
 * so the portal can never drift into an invented config. Each JSON block is
 * parsed, the Codex TOML is compared line-for-line with clients/codex/README.md,
 * and the Claude Code commands must appear in clients/README.md.
 */
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import {
  agentGuides,
  codexToml,
  CONNECTOR_PATH_PLACEHOLDER,
  connectorPath,
  CONNECTOR_URL,
  DEVICE_LOGIN_CMD,
  ENV,
  LOGIN_CMD,
  mcpServersJson,
  SERVER_NAME,
  tellYourAgentPrompt,
  vscodeJson,
} from "./agents";

const REPO = join(__dirname, "..", "..", "..", "..");
const read = (...p: string[]) => readFileSync(join(REPO, ...p), "utf8");

/** The first fenced block of `lang` in a markdown file. */
function fenced(md: string, lang: string): string {
  const m = md.match(new RegExp("```" + lang + "\\n([\\s\\S]*?)```"));
  if (!m) throw new Error(`no ${lang} block`);
  return m[1].trimEnd();
}

describe("snippets match the client guides", () => {
  it("Cursor/Desktop mcpServers JSON equals clients/cursor/README.md", () => {
    const guide = JSON.parse(fenced(read("clients", "cursor", "README.md"), "json"));
    expect(JSON.parse(mcpServersJson(CONNECTOR_PATH_PLACEHOLDER))).toEqual(guide);
  });

  it("the server block has the same shape as the Claude Code plugin's .mcp.json", () => {
    const plugin = JSON.parse(read("clients", "claude-code", "citrate-memories", ".mcp.json"));
    const ours = JSON.parse(mcpServersJson("/x/mcp-connector.py"));
    const p = plugin.mcpServers[SERVER_NAME];
    const o = ours.mcpServers[SERVER_NAME];
    expect(Object.keys(o).sort()).toEqual(Object.keys(p).sort());
    expect(o.command).toBe(p.command);
    expect(o.env).toEqual(p.env);
  });

  it("Codex TOML equals clients/codex/README.md", () => {
    const guide = fenced(read("clients", "codex", "README.md"), "toml");
    expect(codexToml(CONNECTOR_PATH_PLACEHOLDER)).toBe(guide);
  });

  it("Claude Code plugin commands are the ones in clients/README.md", () => {
    const readme = read("clients", "README.md");
    const cc = agentGuides("").find((g) => g.id === "claude-code");
    const codes = (cc?.steps ?? []).map((s) => s.code ?? "").join("\n");
    for (const cmd of [
      "/plugin marketplace add CitrateNetwork/citrate-memories",
      "/plugin install citrate-memories@citrate",
      "/citrate-memories-login",
    ]) {
      expect(readme).toContain(cmd);
      expect(codes).toContain(cmd);
    }
  });

  it("the plugin marketplace is named `citrate` and lists citrate-memories", () => {
    const mk = JSON.parse(read(".claude-plugin", "marketplace.json"));
    expect(mk.name).toBe("citrate");
    expect(mk.plugins.map((p: { name: string }) => p.name)).toContain("citrate-memories");
  });

  it("the download URL and login command match the guides", () => {
    const codex = read("clients", "codex", "README.md");
    expect(codex).toContain(`curl -fsSL ${CONNECTOR_URL} -o ~/.citrate/mcp-connector.py`);
    expect(codex).toContain(LOGIN_CMD);
  });
});

describe("VS Code / Copilot", () => {
  it("uses the `servers` key with an explicit stdio type", () => {
    const v = JSON.parse(vscodeJson("/home/me/.citrate/mcp-connector.py"));
    expect(v.mcpServers).toBeUndefined();
    expect(v.servers[SERVER_NAME]).toEqual({
      type: "stdio",
      command: "python3",
      args: ["/home/me/.citrate/mcp-connector.py"],
      env: { ...ENV },
    });
  });
});

describe("path handling", () => {
  it("empty input falls back to the placeholder; input is trimmed", () => {
    expect(connectorPath("")).toBe(CONNECTOR_PATH_PLACEHOLDER);
    expect(connectorPath("  /Users/me/.citrate/mcp-connector.py ")).toBe("/Users/me/.citrate/mcp-connector.py");
  });

  it("Windows paths and quotes stay valid JSON and valid TOML strings", () => {
    const p = 'C:\\Users\\me "x"\\.citrate\\mcp-connector.py';
    expect(JSON.parse(mcpServersJson(p)).mcpServers[SERVER_NAME].args[0]).toBe(p);
    expect(JSON.parse(vscodeJson(p)).servers[SERVER_NAME].args[0]).toBe(p);
    const argsLine = codexToml(p).split("\n").find((l) => l.startsWith("args = "));
    // TOML basic strings use the same escapes as JSON for \\ and \".
    expect(JSON.parse(argsLine!.slice("args = ".length))).toEqual([p]);
  });

  it("every config snippet carries the typed path", () => {
    const p = "/Users/me/.citrate/mcp-connector.py";
    for (const g of agentGuides(p)) {
      if (g.id === "claude-code") continue; // the plugin bundles the connector
      expect(g.steps.some((s) => s.code?.includes(p)), g.id).toBe(true);
    }
  });
});

describe("guides", () => {
  const guides = agentGuides("");

  it("cover every agent the portal promises", () => {
    expect(guides.map((g) => g.id)).toEqual([
      "claude-code", "claude-desktop", "codex", "cursor", "vscode", "generic", "headless",
    ]);
  });

  it("the headless tab uses the device-code login", () => {
    const h = guides.find((g) => g.id === "headless");
    expect(h?.steps.some((s) => s.code === DEVICE_LOGIN_CMD)).toBe(true);
  });

  it("the Tell-your-agent prompt names the connector URL, both logins, and the portal", () => {
    const p = tellYourAgentPrompt();
    expect(p.startsWith("Set up Citrate Memories and sign me in")).toBe(true);
    expect(p).toContain(CONNECTOR_URL);
    expect(p).toContain(LOGIN_CMD);
    expect(p).toContain(DEVICE_LOGIN_CMD);
    expect(p).toContain("https://memrizz.citrate.ai/connect");
  });

  it("no user-facing copy uses an em-dash", () => {
    const text = [
      tellYourAgentPrompt(),
      ...guides.flatMap((g) => [g.label, g.blurb, ...g.steps.flatMap((s) => [s.title, s.code ?? "", s.note ?? ""])]),
    ].join("\n");
    expect(text).not.toMatch(/\u2014/);
  });
});
