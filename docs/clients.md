# Supported clients

Toolport auto-detects **30+ AI clients**, installs the gateway into each with one
click, and can import a client's existing servers. It writes the config file shown
below for you, so you never have to edit these by hand.

| Client                  | Config file                                                                                                                                                                  | Format                             |
| ----------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------- |
| Claude Desktop          | `<config>/Claude/claude_desktop_config.json`; the Windows Store build's own copy under `%LOCALAPPDATA%\Packages\Claude_*` when it has one                                    | JSON (`mcpServers`)                |
| Claude Code             | `~/.claude.json`                                                                                                                                                             | JSON (`mcpServers`)                |
| Deep Agents Code        | `$DEEPAGENTS_HOME/.mcp.json` (default `~/.deepagents/.mcp.json`; override must be absolute or begin with `~/`)                                                               | JSON (`mcpServers`)                |
| Cursor                  | `~/.cursor/mcp.json`                                                                                                                                                         | JSON (`mcpServers`, `type: stdio`) |
| Factory Droid           | `~/.factory/mcp.json`                                                                                                                                                        | JSON (`mcpServers`)                |
| Crush                   | `$CRUSH_GLOBAL_CONFIG/crush.json`, or `$XDG_CONFIG_HOME/crush/crush.json` (`~/.config/...` by default, Windows too)                                                          | JSON (`mcp`)                       |
| VS Code                 | `<config>/Code/User/mcp.json`                                                                                                                                                | JSON (`servers`, `type: stdio`)    |
| VS Code Insiders        | `<config>/Code - Insiders/User/mcp.json`                                                                                                                                     | JSON (`servers`, `type: stdio`)    |
| Visual Studio           | `%USERPROFILE%\.mcp.json` (Windows only; requires a Visual Studio 2022 `17.*` or 2026 `18.*` install folder under `%LOCALAPPDATA%\Microsoft\VisualStudio`)                   | JSON (`servers`, `type: stdio`)    |
| Copilot for Xcode       | `~/.config/github-copilot/xcode/mcp.json` (macOS only)                                                                                                                       | JSON (`servers`, `type: stdio`)    |
| Devin Desktop (Cascade) | Shared with Devin Local / CLI                                                                                                                                                | JSON (`mcpServers`)                |
| Devin Local / CLI       | `%APPDATA%/devin/mcp_config.json` (Windows), `$XDG_CONFIG_HOME/devin/mcp_config.json` (`~/.config/...` by default)                                                           | JSON (`mcpServers`)                |
| OpenCode                | `$OPENCODE_CONFIG`, or `opencode.json(c)` in `$OPENCODE_CONFIG_DIR` or `$XDG_CONFIG_HOME/opencode` (`~/.config/...` by default)                                              | JSON (`mcp`, or 2.x `mcp.servers`) |
| Kilo Code               | `$KILO_CONFIG`, or `kilo.jsonc` (or the existing `kilo.json`, `opencode.json(c)`, `config.json`) in `$KILO_CONFIG_DIR` or `$XDG_CONFIG_HOME/kilo`                            | JSONC (`mcp`)                      |
| Codex                   | `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`)                                                                                                                   | TOML (`mcp_servers`)               |
| Copilot CLI             | `~/.copilot/mcp-config.json`                                                                                                                                                 | JSON (`mcpServers`)                |
| Grok Build              | `$GROK_HOME/config.toml` (default `~/.grok/config.toml`)                                                                                                                     | TOML (`mcp_servers`)               |
| Continue                | `~/.continue/config.yaml`                                                                                                                                                    | YAML (`mcpServers`)                |
| Antigravity             | `~/.gemini/config/mcp_config.json` (IDE and Antigravity CLI)                                                                                                                 | JSON (`mcpServers`)                |
| Gemini CLI              | `$GEMINI_CLI_HOME/.gemini/settings.json` (default `~/.gemini/settings.json`)                                                                                                 | JSON (`mcpServers`)                |
| Qwen Code               | `$QWEN_HOME/settings.json` (default `~/.qwen/settings.json`)                                                                                                                 | JSON (`mcpServers`)                |
| JetBrains Junie         | `~/.junie/mcp/mcp.json`                                                                                                                                                      | JSON (`mcpServers`)                |
| Cline                   | `~/.cline/data/settings/cline_mcp_settings.json` (or `CLINE_MCP_SETTINGS_PATH`, `CLINE_DATA_DIR`, `CLINE_DIR`)                                                               | JSON (`mcpServers`)                |
| Roo Code                | `<config>/Code/User/globalStorage/rooveterinaryinc.roo-cline/settings/mcp_settings.json`                                                                                     | JSON (`mcpServers`)                |
| Warp                    | `~/.warp/.mcp.json`                                                                                                                                                          | JSON (`mcpServers`)                |
| Amazon Q                | `~/.aws/amazonq/mcp.json`, or `agents/default.json` once `useLegacyMcpJson` is off                                                                                           | JSON (`mcpServers`)                |
| Kiro                    | `~/.kiro/settings/mcp.json`                                                                                                                                                  | JSON (`mcpServers`)                |
| Auggie CLI              | `~/.augment/settings.json`                                                                                                                                                   | JSON (`mcpServers`)                |
| Qoder CLI               | `~/.qoder/settings.json` (or `$QODER_CONFIG_DIR/settings.json`)                                                                                                              | JSON (`mcpServers`)                |
| Kimi Code               | `$KIMI_CODE_HOME/mcp.json` (default `~/.kimi-code/mcp.json`)                                                                                                                 | JSON (`mcpServers`)                |
| DeepSeek Harness        | `$DSH_HOME/cordis.patch.yml` (default `~/.dsh/cordis.patch.yml`)                                                                                                             | YAML (patch rows)                  |
| Reasonix                | `$REASONIX_HOME/config.toml` (default `~/.reasonix/config.toml`)                                                                                                             | TOML (`[[plugins]]`)               |
| Mistral Vibe            | `$VIBE_HOME/config.toml` (default `~/.vibe/config.toml`)                                                                                                                     | TOML (`[[mcp_servers]]`)           |
| Codewhale               | `~/.codewhale/mcp.json` (or `CODEWHALE_MCP_CONFIG`, `mcp_config_path`)                                                                                                       | JSON (`servers`)                   |
| OpenClaw                | `~/.openclaw/openclaw.json` (or `OPENCLAW_CONFIG_PATH`, `OPENCLAW_STATE_DIR`, `OPENCLAW_PROFILE`)                                                                            | JSON5 (`mcp.servers`)              |
| Rovo Dev CLI            | `~/.rovodev/mcp.json` (or `mcp.mcpConfigPath`)                                                                                                                               | JSON (`mcpServers`)                |
| Rovo CLI                | `~/.rovo/mcp.json` (or `mcp.mcpConfigPath`)                                                                                                                                  | JSON (`mcpServers`)                |
| OpenHands               | `~/.openhands/mcp.json` (or `OPENHANDS_PERSISTENCE_DIR`)                                                                                                                     | JSON (`mcpServers`)                |
| nanobot (HKUDS)         | `~/.nanobot/config.json`                                                                                                                                                     | JSON (`tools.mcpServers`)          |
| PicoClaw                | `$PICOCLAW_CONFIG`, else `$PICOCLAW_HOME/config.json` (default `~/.picoclaw/config.json`)                                                                                    | JSON (`tools.mcp.servers`)         |
| ZCode                   | `~/.zcode/cli/config.json`                                                                                                                                                   | JSON (`mcp.servers`)               |
| Command Code            | `~/.commandcode/mcp.json`                                                                                                                                                    | JSON (`mcpServers`)                |
| WorkBuddy               | `~/.workbuddy/mcp.json`                                                                                                                                                      | JSON (`mcpServers`)                |
| WorkBuddy AI            | `~/.workbuddy-ai/mcp.json`                                                                                                                                                   | JSON (`mcpServers`)                |
| CodeBuddy Code          | `~/.codebuddy/.mcp.json` (or `~/.codebuddy/mcp.json`, `~/.codebuddy.json`, `CODEBUDDY_CONFIG_DIR`)                                                                           | JSONC (`mcpServers`)               |
| ForgeCode               | `~/.forge/.mcp.json` (or `~/forge/.mcp.json`, `FORGE_CONFIG`)                                                                                                                | JSON (`mcpServers`)                |
| AiderDesk               | `~/.aider-desk/mcp-servers.json` (or `AIDER_DESK_HOME_DIR`, `AIDER_DESK_DIR`)                                                                                                | JSON (`mcpServers`)                |
| Snowflake Cortex Code   | `$SNOWFLAKE_HOME/cortex/mcp.json` (default `~/.snowflake/cortex/mcp.json`)                                                                                                   | JSON (`mcpServers`, `type`)        |
| NullClaw                | `$NULLCLAW_HOME/config.json` (default `~/.nullclaw/config.json`)                                                                                                             | JSON (`mcp_servers`)               |
| Tabnine Agent           | `~/.tabnine/mcp_servers.json`                                                                                                                                                | JSON (`mcpServers`)                |
| Tabnine CLI             | `~/.tabnine/agent/settings.json`                                                                                                                                             | JSON (`mcpServers`)                |
| Zed                     | `~/.config/zed/settings.json`                                                                                                                                                | JSON (`context_servers`)           |
| LM Studio               | `mcp.json` in LM Studio's home: the path in `~/.lmstudio-home-pointer`, else `~/.cache/lm-studio` or `~/.lmstudio`                                                           | JSON (`mcpServers`)                |
| Jan                     | `<data>/Jan/data/mcp_config.json`                                                                                                                                            | JSON (`mcpServers`)                |
| BoltAI                  | `~/.boltai/mcp.json`                                                                                                                                                         | JSON (`mcpServers`)                |
| Pi                      | `$PI_CODING_AGENT_DIR/mcp.json` (default `~/.pi/agent/mcp.json`)                                                                                                             | JSON (`mcpServers`)                |
| Oh My Pi                | `~/.omp/agent/mcp.json`, or the `OMP_PROFILE` / `PI_PROFILE` profile's agent dir, or `PI_CODING_AGENT_DIR`                                                                   | JSON (`mcpServers`)                |
| Goose                   | `$GOOSE_PATH_ROOT/config/config.yaml`, else `$XDG_CONFIG_HOME/goose/config.yaml` (`~/.config/...`) on macOS and Linux, `%APPDATA%\Block\goose\config\config.yaml` on Windows | YAML (`extensions`)                |
| Hermes                  | `$HERMES_HOME/config.yaml`, else `~/.hermes/config.yaml` (`%LOCALAPPDATA%\hermes\config.yaml` on Windows)                                                                    | YAML (`mcp_servers`)               |
| AnythingLLM             | `<config>/anythingllm-desktop/storage/plugins/anythingllm_mcp_servers.json`                                                                                                  | JSON (`mcpServers`)                |
| Witsy                   | `<config>/Witsy/settings.json`                                                                                                                                               | JSON (`mcpServers`)                |
| Amp                     | `~/.config/amp/settings.json` (or an existing `settings.jsonc`)                                                                                                              | JSON (`amp.mcpServers`)            |

`<config>` is your OS application-config dir (`%APPDATA%` on Windows, `~/Library/Application Support` on macOS, `~/.config` on Linux); `<data>` is the data dir (`~/.local/share` on Linux, the same as `<config>` elsewhere). Zed and Goose paths vary slightly by OS; Toolport resolves the right one automatically.

### Deep Agents Code

Deep Agents Code reads strict JSON and rejects an empty `mcpServers` object.
If a pre-existing `.mcp.json` is unchanged after Connect, Toolport restores it
byte for byte on Disconnect; later user edits are preserved while Toolport's
entry is removed. Toolport removes the file when it created it.
`DEEPAGENTS_HOME` is used only when it is absolute or begins with `~/`; other
values fall back to `~/.deepagents/.mcp.json`.

### Visual Studio

Visual Studio 2022 (17.14 and later) and Visual Studio 2026 read user-level MCP
servers from `%USERPROFILE%\.mcp.json` on Windows. Because `.mcp.json` sits
directly in the home folder and can belong to another tool, Toolport detects
Visual Studio only when `%LOCALAPPDATA%\Microsoft\VisualStudio` contains a
`17.*` or `18.*` instance folder (Visual Studio 17.13 and 17.14 share the `17.`
prefix and cannot be distinguished by folder name alone). On macOS and Linux,
Visual Studio is not detected.

When a client moves its config, Toolport writes the connection where the client
reads now, keeping its profile, on its next launch and on Connect. It takes its entry
out of the old file only when there is evidence this machine's client no longer reads
it, and never when the new file holds a different connection. Otherwise both files
keep a working entry (one client row), and Disconnect, uninstall and "Remove from all
clients" take Toolport out of both and put each file back byte for byte.

| Client                   | Old file                                                                        | Toolport removes its old entry when | Evidence                                                                                                                                                                                                                               |
| ------------------------ | ------------------------------------------------------------------------------- | ----------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Goose (macOS)            | `~/Library/Application Support/Block/goose/config.yaml`                         | always                              | No release read it: goose `paths.rs` uses etcetera's Xdg strategy on macOS since 54af4c9; only an older Toolport wrote there                                                                                                           |
| Cline                    | VS Code `globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json` | never                               | Cline 4.0.0 migrates the file once and records it (`mcp-settings-legacy-migration.ts`), but a rollback to 3.x reads only the old file again. A downloaded Cline 4 folder or the migration record only decides where the new entry goes |
| Hermes (Windows)         | `~\.hermes\config.yaml`                                                         | `HERMES_HOME` is set                | The installer sets it and Hermes then reads only that folder; pip and git installs before 2026.6 read `~\.hermes`                                                                                                                      |
| LM Studio                | the other default home's `mcp.json`                                             | never                               | lmstudio-js reads the home `~/.lmstudio-home-pointer` names, but the closed-source app may predate the pointer                                                                                                                         |
| Reasonix                 | a legacy `config.toml`                                                          | never                               | Reasonix uses legacy files only while its home file is missing (`paths.go`), but a rollback to a release that knew only the legacy file reads it again                                                                                 |
| Devin Desktop (Windsurf) | `~/.codeium/windsurf/mcp_config.json`                                           | never                               | Devin still imports it by default (`read_config_from.windsurf`)                                                                                                                                                                        |
| Antigravity              | `~/.gemini/antigravity-ide/` and `~/.gemini/antigravity/mcp_config.json`        | never                               | 1.x read them; no vendor statement that current builds ignore them. Links to the new file are left as they are                                                                                                                         |
| Crush (Windows)          | `%LOCALAPPDATA%\crush\crush.json`                                               | never                               | Crush still merges it last, so it wins (`load.go`)                                                                                                                                                                                     |
| Amazon Q                 | `~/.aws/amazonq/mcp.json`                                                       | never                               | The IDE loads it on top of `agents/default.json` while `useLegacyMcpJson` is on, and Q CLI reads it                                                                                                                                    |

Claude Desktop's MSIX copy is not moved: which file the Store build reads when both
exist is unverified, so the real `%APPDATA%\Claude` file stays the target when it
exists. A location you chose with an environment variable is per shell, so the
default file is left alone.

### Several Claude Code accounts

Toolport also finds Claude Code config folders beside `~/.claude.json`, such as
`~/.claude2`, and you can add others with **Add client location**. When there is
more than one, the Clients page lists them under one Claude Code entry. Each
profile shows the command that starts it, the claude.ai account signed in to it
and when it was last used.

The command comes from small launcher scripts in `~/.local/bin`, `~/bin` or your
own PATH folders, and from bash or zsh aliases, that set `CLAUDE_CONFIG_DIR` and
run `claude`. A folder with no such launcher is named by its path.

`~/.claude/.claude.json` with the same account as `~/.claude.json` is usually
written by background tools that set `CLAUDE_CONFIG_DIR=~/.claude`. Claude Code
itself does not read it, so it is listed behind a note instead of as its own
profile. Show lists it if you want to connect it anyway.

### Several Codex homes

Codex keeps each account in its own `CODEX_HOME`. Toolport finds folders beside
`~/.codex`, such as `~/.codex2`, and `.codex` folders one level below home that a
launcher script or alias sets `CODEX_HOME` to, such as `~/Codex-Work/.codex`.
Only homes that already have a `config.toml` are listed; add any other with
**Add client location**. Like Claude Code profiles, they are listed under one
Codex entry with the command that starts each and when it was last used. The
account isn't shown, because Codex keeps it next to its sign-in tokens.

A home found through a launcher stays listed while the launcher exists. If you
remove the launcher after connecting that home, it stays until you disconnect and
remove it.

### T3 Code instances

T3 Code runs Claude Code, Codex and other clients as providers. Toolport labels the
rows T3 Code's instances use and lists homes only T3 Code knows about. See
[Toolport with T3 Code](t3-code.md).

### Auggie CLI setup

Toolport manages Auggie's user settings at `~/.augment/settings.json`
(`C:\Users\<username>\.augment\settings.json` on Windows). That file also holds
Auggie's shell, theme, tool permissions, and other settings, so Toolport
rewrites only the `mcpServers` key and leaves comments and the rest of the file
as they are. Project (`<workspace>/.augment/settings.json`) and managed
settings files are left alone.

### Qoder CLI setup

Toolport reads and updates [Qoder CLI user settings](https://docs.qoder.com/cli/settings)
at `~/.qoder/settings.json` on macOS and Linux or `%USERPROFILE%\.qoder\settings.json`
on Windows. Set `QODER_CONFIG_DIR` to an absolute directory to use a different
location. Connect and Disconnect edit only the Toolport entry in
[`mcpServers`](https://docs.qoder.com/cli/mcp-reference). Project settings stay untouched.

Disconnect before changing `QODER_CONFIG_DIR`. If the directory has already
changed, restore the previous value (or unset it for the default), restart
Toolport and disconnect. This keeps the original connection available for cleanup.

Connect migrates an old `conduit` gateway. If an unrelated server uses that
name, Connect leaves the file unchanged until the server is renamed.

### DeepSeek Harness setup

DeepSeek Harness (`dsh`) reads MCP servers from Cordis patch files. Toolport
manages the home layer, `$DSH_HOME/cordis.patch.yml` (default
`~/.dsh/cordis.patch.yml`), which dsh applies over every profile, so the gateway
is available in the Web UI and every other profile. Connect adds one `insert`
row with a `@deepseek-ai/dsh-mcp-client` entry named `toolport`; Disconnect
removes just that entry. Comments, `!!js` expressions, other plugins and your
own servers stay as they are, and a server you turned off with a
`disabled: true` row is left alone. Per-profile layers under
`$DSH_HOME/profiles/<name>/` are not changed. Start a new dsh session after
connecting; the running one keeps the tools it started with.

dsh connects to stdio and Streamable HTTP servers, so an SSE server can't be
moved into its config, and server names are limited to letters, digits, `-` and
`_` (32 at most). If a patch file is written in a layout Toolport can't edit
exactly, such as a single-line flow list, Toolport leaves it untouched and says
so. Groups created in the home patch are resolved in file order, including
later group disables. Inserts targeting an uninspected profile layer stay
untouched and are not offered as active servers. You can still connect the
gateway. Locally targeted server inserts can be edited in place. Grouped
servers stay in dsh when importing: moving them would lose their group's
activation context.

### Reasonix setup

Reasonix keeps MCP servers as `[[plugins]]` tables in its global config,
`config.toml` in the Reasonix home: `~/.reasonix` on macOS and Linux,
`%APPDATA%\reasonix` on Windows, or `REASONIX_HOME`. The CLI and Reasonix
Studio share it. Connect adds one `[[plugins]]` table named `toolport`;
Disconnect removes just that table. Comments, other settings and your own
servers stay as they are, and a changed server is edited in place. Project
`reasonix.toml` and `.mcp.json` files are not changed. Start a new Reasonix
session after connecting. Reasonix also loads the user servers in Claude Code's
`~/.claude.json`; once Reasonix is connected, its own `toolport` table takes
the place of Claude Code's, so its calls show up as Reasonix in Activity.

Reasonix keeps an MCP server's tools behind its own capability search, so
Toolport's Auto mode lists the full catalog. It does not pick up catalog
changes during a session, so a server you add in Toolport appears in the next
session. Plugin lists written inline (`plugins = [{ ... }]`) are left untouched.
Duplicate names use the last command with merged disabled-tool policies. You
can connect the gateway while leaving those tables intact; resolve a duplicated
name before moving or replacing that server.

Global rules follow `REASONIX_STATE_HOME`, then `[storage] state` in the global
config, then the Reasonix home. Absolute paths and leading `~` are supported;
configured `${VAR}` and `${VAR:-default}` references are expanded. Relative
paths depend on Reasonix's launch directory and fall back to the home here.
The Skills page includes nested directory and single-file Markdown skills,
with `[skills] max_depth` (default 3, capped at 5). Nested skills need a
description; flat files under `.claude/skills` need skill frontmatter. Skill
toggles use `[skills] disabled_skills` only when Toolport can verify the exact
identifier: an ASCII filename and printable ASCII frontmatter with LF or CRLF
line endings, no tabs or other controls, and at most one literal `name:` field.
That name must be a bare, unquoted value containing only letters, digits, dots,
underscores or hyphens. Numeric spelling is preserved. Quoted names, repeated
names and empty name fields are read-only.
Unicode names, complex YAML and other uncertain identifiers stay visible with
a read-only reason; use Reasonix to switch those skills. Other skills and
clients remain independently switchable.

### Mistral Vibe setup

Mistral Vibe keeps MCP servers as `[[mcp_servers]]` tables in its user config,
`config.toml` in the Vibe home: `~/.vibe` on every platform, or `VIBE_HOME`
(a leading `~` is expanded; a relative path depends on Vibe's launch directory
and falls back to `~/.vibe` here). Connect adds one `stdio` table named
`toolport`; Disconnect removes just that table. Vibe splits a `command` string
like a shell line, so the gateway path goes in as a one-item `command` list,
which Vibe runs as is. Comments, other settings and your own servers stay as
they are, including their `[mcp_servers.auth]` tables, and a changed server is
edited in place. Vibe's read-only `config.d/` fragments and project
`.vibe/config.toml` files are not changed. Start a new Vibe session after
connecting.

Toolport writes a remote server with the `streamable-http` transport, the one
`vibe mcp add` uses by default, and its headers in a static `auth` table. Vibe
has no SSE transport, so an SSE server is not written to its config. Vibe also
refuses a config with two servers of one name: you can connect the gateway
while those tables stay intact, but resolve the name before moving or replacing
that server. Tables in the `[mcp_servers.<name>]` form and inline lists
(`mcp_servers = [{ ... }]`) are left untouched. Vibe reads every character in a
name other than a letter, digit, `_` or `-` as `_` and trims `_` and `-` from
the ends, so Toolport also refuses a change that leaves two names Vibe would
read as one, such as `my server` and `my_server`.

Import reads the headers in a server's static `auth` table. A token that
`api_key_env` names for `Authorization: Bearer` becomes that server's bearer
token variable in Toolport. Servers that sign in with OAuth, send other headers,
or fill another header from the environment stay in Vibe; the import and
Connect reviews mark each one and list the rest as usual. So does a server that
is turned off in Vibe, or that sets `disabled_tools`, `cwd`, `sampling_enabled`
or its own timeouts, because Toolport can't keep those settings. A moved
server's `prompt` stays behind. Vibe's top-level `enabled_tools` and
`disabled_tools` match tools by server name, so they no longer apply to a server
you move; turn those tools off in Toolport instead.

### Codewhale setup

Codewhale reads MCP servers from `~/.codewhale/mcp.json`. Toolport finds the
same file Codewhale does: `CODEWHALE_MCP_CONFIG` (or the older
`DEEPSEEK_MCP_CONFIG`), then `mcp_config_path` in its `config.toml`, then
`$CODEWHALE_HOME/mcp.json`, and the legacy `~/.deepseek/mcp.json` when that is
the only one. Connect adds a `toolport` server under the key the file already
uses, `servers` or `mcpServers`, since Codewhale refuses a file with both;
Disconnect removes it. Servers you turned off with `disabled` or
`enabled: false` are left alone. Run `/mcp reload` in a running session, or
start a new one. Import and migration refuse native tool filters, working
directories, timeouts and other settings Toolport cannot retain; keep those
servers in Codewhale or configure equivalent behavior in Toolport first.

Codewhale keeps MCP tools in its deferred catalog behind `tool_search`, so
Toolport's Auto mode lists the full catalog. It doesn't pick up catalog changes
during a session; `/mcp reload` picks them up. Codewhale reads one global
instructions file, the first of `~/.codewhale/AGENTS.md`, `~/.agents/AGENTS.md`,
`~/.deepseek/AGENTS.md` and the matching `instructions.md`. It prepends these
instructions to project context, with the project's own instructions taking
precedence. Team rules go into the one it already reads, or
`~/.codewhale/AGENTS.md` when there is none.

### OpenClaw setup

OpenClaw reads MCP servers from `mcp.servers` in its gateway config,
`~/.openclaw/openclaw.json`. Toolport finds the same file OpenClaw does:
`OPENCLAW_CONFIG_PATH` wins; with `OPENCLAW_PROFILE` set (and no state dir) it is
`~/.openclaw-<profile>/openclaw.json`; otherwise existing `openclaw.json` and legacy
`clawdbot.json` files are searched in `OPENCLAW_STATE_DIR`, `~/.openclaw` and
`~/.clawdbot`, in that order. A new file is created only when no candidate exists.
`OPENCLAW_HOME` stands in for your home when resolving these config paths.
Connect adds a `toolport` server and Disconnect removes it. The file is JSON5, and Toolport edits only the `mcp`
section, so comments, unquoted keys and your other settings stay. Servers you
turned off with `enabled: false` are left alone. A config that brings in `mcp`
through `$include` is refused; add the server with `openclaw mcp add` instead.
The Gateway hot-reloads the change, and `openclaw mcp doctor toolport --probe`
checks it.

OpenClaw's Tool Search defers MCP schemas by default, so Toolport's Auto mode
lists the full catalog, and OpenClaw refreshes its catalog when the list
changes. The Skills page shows the skills in the default agent's workspace
(`skills` and `.agents/skills`), `~/.agents/skills`, `~/.openclaw/skills` and
`skills.load.extraDirs`, and turns them off with `enabled: false` under
`skills.entries`, using manifest skill keys or installed source-origin slugs
before the display name. Personal skills use the OS home even with
`OPENCLAW_HOME`; later `extraDirs` win when names repeat. Team rules go to the
workspace's `AGENTS.md`
(`~/.openclaw/workspace` unless `OPENCLAW_WORKSPACE_DIR` or
`agents.defaults.workspace` moves it). An explicit default-agent workspace wins
over `agents.defaults.workspace`, which wins over `OPENCLAW_WORKSPACE_DIR`.
Config paths expand `~`; the workspace environment override accepts an absolute
path only, matching OpenClaw. Empty or ambiguous agent rosters, included agent
settings and cwd-dependent workspace paths have no skills or rules target in
Toolport. A known MCP config can still be managed separately.

Workspace and extra skill roots follow OpenClaw's symlink boundaries. Escaped
skill folders are skipped unless their real targets are covered by
`skills.load.allowSymlinkTargets`. Managed and personal roots accept folder
links; a linked `SKILL.md` must still stay inside its own skill folder.

### Rovo setup

Toolport lists the two Atlassian CLIs separately. [Rovo Dev CLI](https://support.atlassian.com/rovo/docs/connect-to-an-mcp-server-in-rovo-dev-cli/)
(`acli rovodev`) uses `~/.rovodev/mcp.json`. The [standalone Rovo CLI](https://community.atlassian.com/forums/discussion/3315222/introducing-rovo-cli-beta)
(`rovo`) uses `~/.rovo/mcp.json`.

In each directory, Toolport reads `mcp.mcpConfigPath` and
`mcp.disabledMcpServers` from `config.yml` without writing to it. Use an
absolute path or a path starting with `~/`. A relative path depends on where
you start Rovo, so Toolport will not guess. Toolport skips entries that
match a disabled name or signature (`stdio:command:arguments` or
`url:address`). Review the gateway in Rovo’s `/mcp` menu if prompted.

### OpenHands setup

Toolport manages the OpenHands CLI's `mcp.json`, in `~/.openhands` unless
`OPENHANDS_PERSISTENCE_DIR` moves it. OpenHands uses that variable as written,
so a relative value leaves the client unresolved. Connect adds a `toolport`
server under `mcpServers` and Disconnect removes it; the rest of the file keeps
its text. Like OpenHands, Toolport reads servers listed at the top level of a
file with no `mcpServers` key, and Connect moves them under `mcpServers` so they
keep running. Disconnect restores the original bytes if the file is unchanged
since Connect. After native edits, it removes only Toolport and keeps the current
server layout, including servers added under `mcpServers`. Settings set to `null`,
as `openhands mcp add` writes them, count as unset. Servers turned off with `enabled: false` (`openhands mcp disable`) or
another false-like value such as `0` or `null` are left alone, and a Toolport
entry you turn off stays off when Toolport repairs it. Remote servers always get a `transport`. Start a new OpenHands session to
load the change; `openhands mcp list` shows it. The OpenHands web app keeps its
MCP settings in its own settings page, which Toolport doesn't change.

OpenHands puts every MCP tool in the agent's tool list and doesn't re-list
during a session, so Toolport's Auto mode stays Lazy. The Skills page shows the
skills in `~/.agents/skills`, `~/.openhands/skills` and the legacy
`~/.openhands/microagents`, after the same folders in the selected project
directory and its nearest Git root. Project rules also include case-insensitive
`AGENTS.md`, `AGENT.md`, `CLAUDE.md`, `GEMINI.md` and `.cursorrules`; the selected
directory wins name collisions with the Git root. OpenHands
can only turn off skills it installed itself. Toolport shows those installed
skills and their enabled state after user skills, but keeps the OpenHands column
read-only. Ordinary Markdown files with triggers appear as skills; files without
triggers appear as rules. AgentSkills are read from immediate child folders, not
arbitrary nested folders. Like OpenHands, Toolport doesn't look for Markdown
inside linked folders, except for a `SKILL.md` in a linked top-level skill
folder. Toolport bounds recursive Markdown scans to six levels
and 20,000 entries per root. OpenHands has no global `AGENTS.md`; team rules go to
`~/.openhands/microagents/toolport-team-rules.md`, which OpenHands loads as
always-on context.

### nanobot setup

Toolport supports [HKUDS/nanobot](https://github.com/HKUDS/nanobot), installed
as `nanobot-ai`, through `~/.nanobot/config.json` on every platform. Connect
adds the gateway under `tools.mcpServers`; Disconnect removes it and keeps the
rest of the config. This is strict JSON. MCP edits leave configs using the accepted
snake_case `tools.mcp_servers` spelling untouched; rename that key to nanobot's
normal `mcpServers` spelling before connecting or moving servers. Workspace rules
and skill toggles work with either spelling and preserve the MCP map's text. Instances launched with `--home` or
`--config` are not managed. The unrelated Obot nanobot is not this client.

nanobot has no server off switch: `enabled: false` does not stop a server.
Import accepts nanobot's saved defaults (`cwd: ""`, `auth: null`,
`toolTimeout: 30` and `enabledTools: ["*"]`), and refuses non-default settings
Toolport cannot preserve. Incomplete server entries are skipped in the client
inventory and cannot be imported. Remote writes specify
`type: "streamableHttp"` or `"sse"` so a URL ending in `/sse` keeps the intended
transport. Auto uses Lazy because nanobot registers every MCP tool and has no
`tools/list_changed` handler. Restart the session to load changes.

The Skills page reads one level of folders, including hidden folders, under `<workspace>/skills` and
switches them through `agents.defaults.disabledSkills`. nanobot identifies
skills by their folder names. A config using `disabled_skills` is read but
must use the normal `disabledSkills` spelling before switching. Enabled Agent
Plugin package skills appear after workspace skills, with the first package
folder winning name collisions. They use the same native toggle, and package
content is protected from editing and removal. Activation must match the complete
package fingerprint and canonical root; discovery never changes activation markers.
Verification skips packages above 20,000 entries or 128 MiB of file content.
Package metadata follows PyYAML's implicit scalar and merge rules. Toolport
conservatively skips metadata containing explicit standard tags other than
`!!str`, `!!map`, `!!seq` and `!!merge`, including tags on unrelated fields;
nanobot may accept those documents.
Bundled skills are not inventoried. Team rules go to `<workspace>/AGENTS.md`;
the Rules page also reads `SOUL.md` and `USER.md`. The workspace defaults to
`~/.nanobot/workspace`, or follows an absolute or `~/` path in
`agents.defaults.workspace` (also `~\` paths on Windows). Relative workspace
settings remain unresolved. Toolport reads workspace and disabled skill settings
from the file; `NANOBOT_AGENTS__DEFAULTS__WORKSPACE` and
`NANOBOT_AGENTS__DEFAULTS__DISABLED_SKILLS` environment overrides are not managed.
When those fields are omitted from the file, nanobot can use environment values
and load a different workspace or skill state than Toolport shows.

### PicoClaw

Toolport reads [PicoClaw](https://github.com/sipeed/picoclaw)'s `config.json`
from `PICOCLAW_CONFIG` when it is set, else from the `PICOCLAW_HOME` folder,
else from `~/.picoclaw` (`%USERPROFILE%\.picoclaw` on Windows). Set the same
variable for both programs. Toolport leaves PicoClaw unresolved when the
variable holds a relative path, since PicoClaw reads that from its own working
folder. The file holds all of PicoClaw's settings and is strict JSON; Toolport
changes only `tools.mcp` and keeps the rest of the text as it was.

PicoClaw starts a server only when both `tools.mcp.enabled` and the server's
own `enabled` are `true`, and Toolport lists only servers with `enabled: true`,
plus an entry named `toolport` (or the older `conduit`) that you turned off, so
it still counts as connected.
Connect adds the gateway with `enabled: true` and turns `tools.mcp.enabled` on,
as `picoclaw mcp add` does. If MCP is off while another server is enabled,
turning MCP on would start that server too, so Toolport leaves the file
untouched and asks you to turn on MCP in PicoClaw yourself first. Disconnect
removes the gateway and turns MCP off only when no other server is left, as
`picoclaw mcp remove` does; if the file is unchanged since Connect, Disconnect
puts the original file back. If it changed, Disconnect undoes only Toolport's own
edits to `tools.mcp.servers`: an entry Connect replaced comes back, and an entry
you added or changed since stays. If you turn MCP off while the gateway is there,
Toolport leaves it off when it reconnects or repairs the gateway at launch. A
`config.json` that Toolport creates gets PicoClaw's current `version` (3), so
PicoClaw doesn't migrate it. `PICOCLAW_TOOLS_MCP_ENABLED` in PicoClaw's
environment overrides the file's setting; Toolport goes by the file.

PicoClaw refuses a config with fields it doesn't know, so Toolport writes only
`enabled`, `type`, `command`, `args` and `env` (or `url` and `headers`), always
with an explicit `type`. A server that needs a working directory can't be
written. Import refuses a server that uses `env_file` or sets `deferred`, and
Move into gateway refuses turned-off servers.

### ZCode setup

Toolport manages ZCode's user config at `~/.zcode/cli/config.json` on all
platforms. Connect from the **Clients** view, then restart ZCode to load the
gateway entry under `mcp.servers`. Existing servers and other settings are
preserved. Workspace configs are not managed yet.

ZCode's desktop can load servers from `~/.agents/mcp.json` when the native
server list is empty. Toolport refuses to add a gateway while those fallback
servers are active, because doing so would hide them. Move the servers into
ZCode's native user config first; Toolport leaves the shared fallback file
untouched.

Disconnect also refuses to report success if ZCode would still load a Toolport
gateway from the shared fallback file. Remove that gateway from the shared
config manually before disconnecting.

Imports support basic stdio, HTTP, and SSE entries. Imported servers start
disabled for review. Migration and pasted imports refuse disabled ZCode
entries. Settings that the import model cannot preserve, such as a working
directory, custom timeout, protocol version, or OAuth configuration, require
manual setup. Toolport checks these before importing or migrating a ZCode config.

### WorkBuddy setup

WorkBuddy comes as two separate apps, and Toolport lists each as its own client:
WorkBuddy (the China build) keeps its MCP servers in `~/.workbuddy/mcp.json`, and
WorkBuddy AI (the international build) in `~/.workbuddy-ai/mcp.json`, under
`%USERPROFILE%` on Windows. Each is found only when its own folder exists, and
each Connect and Disconnect touches only its own file. Connect adds one `toolport`
entry and keeps your other server definitions and settings; restart the app
afterward. When the file existed before Connect and has not changed since,
Disconnect puts it back byte for byte; edits you made in between are kept and
merged.
Toolport never creates either folder. Per-project `.workbuddy/mcp.json` files are
left alone. WorkBuddy is a separate product from CodeBuddy Code, which Toolport
lists as its own client (see below).

### CodeBuddy Code setup

CodeBuddy Code (the `codebuddy` CLI) keeps its user MCP servers under `mcpServers`
in `~/.codebuddy/.mcp.json`, under `%USERPROFILE%` on Windows. When that file does
not exist, CodeBuddy reads `~/.codebuddy/mcp.json` or else `~/.codebuddy.json`, and
Toolport edits whichever of those you already have instead of starting a second
file. `CODEBUDDY_CONFIG_DIR` moves all three into the folder it names. CodeBuddy
Code is found when its folder or one of these files exists.

The file may contain comments and trailing commas. Connect adds one `toolport`
entry and keeps your comments, other servers and settings, including the
per-project entries in `~/.codebuddy.json`; restart CodeBuddy afterward. When the
file has not changed since Connect, Disconnect puts it back byte for byte.
Project `.mcp.json` files are left alone.

### ForgeCode

[ForgeCode](https://forgecode.dev/docs/mcp/) (`forge`) reads its user MCP servers
from `.mcp.json` in its configuration directory. With `FORGE_CONFIG` unset,
ForgeCode prefers the legacy `~/forge` directory over `~/.forge`, even when the
legacy directory has no MCP file yet. On Windows, `~` means `%USERPROFILE%`.
Toolport leaves the path unresolved if `~/forge` is a regular file.

Set `FORGE_CONFIG` to an absolute directory for a custom location. A blank or
relative value depends on ForgeCode's working directory, so Toolport leaves
the configuration alone. An absolute override selects one directory for both
Connect and Disconnect. To disconnect a previous override, select that directory
with `FORGE_CONFIG` and disconnect again.

Connect writes a local command under `mcpServers`. Existing stdio and HTTP
servers keep their settings. If the configuration directory changes, Toolport
keeps the gateway's `disable` and `timeout` settings when it moves the entry.
Moving servers into Toolport stops if any selected server has `"disable": true`,
so it stays disabled in ForgeCode. Project-level `.mcp.json` files are separate.

### AiderDesk

AiderDesk stores its user-scoped MCP configuration under `mcpServers` in
`~/.aider-desk/mcp-servers.json` across all operating systems.

The location can be overridden with environment variables:

- `AIDER_DESK_HOME_DIR`: an absolute path overriding the complete configuration directory.
- `AIDER_DESK_DIR`: a single directory name relative to the user's home directory.

When connecting, Toolport manages the `toolport` server key inside `mcpServers`
without modifying unrelated servers.

### Snowflake Cortex Code

Cortex Code CLI and Desktop share a user-level MCP file. On Windows the default
is `%USERPROFILE%\.snowflake\cortex\mcp.json`. Toolport uses an absolute
`SNOWFLAKE_HOME` even if the selected directory is missing. It ignores empty or
relative overrides and falls back to the default path.

Toolport writes explicit `stdio`, `http`, and `sse` types and can read entries
that omit `type`. Cortex Code can move credentials from `env` and `headers` into
the OS keychain. File-based imports use the credentials in `mcp.json`.
[Snowflake MCP configuration and credential storage](https://docs.snowflake.com/en/user-guide/cortex-code/cortex-code-mcp#configuration-file)

### NullClaw

Toolport reads `~/.nullclaw/config.json` on macOS and Linux and
`%USERPROFILE%\.nullclaw\config.json` on Windows. To use another directory,
set `NULLCLAW_HOME` to the same absolute path for both programs. Toolport
ignores empty and relative overrides.

NullClaw keeps its MCP servers under `mcp_servers` alongside other settings.
Local servers use `command`, `args`, and `env`. Remote servers use
`"transport": "http"`, `url`, and `headers`. A URL without an explicit transport
also selects HTTP. Use HTTPS for non-local endpoints. NullClaw does not support SSE.
Imports preserve the request timeout for both transports, including NullClaw's
10-second default. If `timeout_ms` is outside Toolport's range of 1 to 86,400,000
milliseconds, keep the server in NullClaw. You can still connect the gateway.
The gateway entry has a separate 10-minute timeout so NullClaw can wait for
approval and a tool response without cutting off the gateway after 10 seconds.

### Tabnine Agent setup

Toolport manages Tabnine's user config at `~/.tabnine/mcp_servers.json` on all
platforms. Project files at `.tabnine/mcp_servers.json` are left alone. Tabnine
only loads MCP servers while a workspace folder is open, so open a folder after
connecting. Imports read remote headers from `requestInit.headers`.

Tabnine's setup page calls the top-level key `mcp_server`, but every example uses
`mcpServers`. Toolport follows the examples.

### Codex setup walkthrough

Use this when Codex has already created its home directory (`$CODEX_HOME`, or `~/.codex/` when that env is unset).

1. In Toolport, add or enable the MCP servers you want Codex to use.
2. Open **Clients**, select **Codex**, choose its Access, and click **Connect to Toolport**.
3. Toolport updates `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`) with a single `[mcp_servers.toolport]` entry. That entry runs the resolved `toolport-gateway` binary; existing Codex TOML keys and other MCP servers are preserved, and an existing config is backed up before the write. (Older installs that still have `[mcp_servers.conduit]` are renamed to `toolport` on the next Toolport launch.)
   The entry also sets three Codex keys, each only when it is absent, so a value you
   wrote is never changed: `supports_parallel_tool_calls = true` (Toolport serves
   overlapping calls), `startup_timeout_sec = 75` (a cold start can elect and wait for
   the shared daemon before the first tool list, up to about 68 seconds, while Codex
   waits 30 seconds, or 10 on builds before 0.118; a `startup_timeout_ms` you set
   counts as set) and `tool_timeout_sec = 600` (a call can wait up to 120 seconds on an
   approval prompt before it runs, and Toolport's adapter ends any request at 600
   seconds, while Codex stops waiting at 300 seconds, 120 on 0.105 to 0.140 and 60
   before that).
   Existing Toolport-managed Codex entries get the missing keys once, on the next
   Toolport launch; a Shared HTTP entry gets the parallel and tool timeout keys, with
   its URL and other keys left as they are. Toolport remembers which keys it has
   handled for the entry, so a key you delete stays deleted. To opt out of one, delete
   it or write your own value. That record lives in Toolport's data directory. If it is
   missing (an install from before this release, or a reset or restored data
   directory), Toolport adds the keys only when the entry has none of them, which is
   what earlier Toolport releases wrote; if the entry already has any of them, the
   others count as removed on purpose and stay out. The same rule applies to every
   other rewrite of the entry: changing Codex's access, and the repair Toolport runs
   when its gateway path changes. An explicit **Connect to Toolport**, or **Reset and
   connect** on a customized entry, writes the defaults again for any key that is
   missing, and lists the keys it will add before you confirm.
4. Start a new Codex session so it re-reads the config. In Toolport, the Codex row changes to **connected to Toolport**; in Codex, Toolport-managed tools are served through the one `toolport` MCP server. With lazy discovery enabled, Codex gets Toolport's compact search tools instead of every downstream tool up front.

Gotcha: when running Toolport from source, build the gateway first with `npm run build:gateway`. The desktop dev server does not build the separate binary that Codex spawns, so Codex will report the gateway as missing until that binary exists.

### Open WebUI and other HTTP/OpenAPI consumers

The gateway speaks HTTP/OpenAPI natively, so Open WebUI (and any OpenAPI tool
client) connects straight to Toolport, no bridge or proxy. Flip on **Settings ->
Connections -> Open WebUI / HTTP endpoint** in the app (or run
`toolport-gateway --http 8765` after setting `TOOLPORT_HTTP_TOKEN`), then add
`http://localhost:8765` as an OpenAPI tool server. See
[docs/openwebui.md](openwebui.md). The same endpoint serves
any HTTP/OpenAPI MCP consumer (n8n, LibreChat, custom agents).

### Agent plugin (Agent Plugins 1.0 and Claude Code)

Clients that install [Agent Plugins 1.0](https://agent-plugins.org) packages
(VS Code, GitHub Copilot CLI, the Copilot app, and other conformant agents) can
connect to Toolport by installing one plugin instead of editing MCP config.
Point your client's plugin install flow at
[packaging/agent-plugin/toolport/](../packaging/agent-plugin/toolport) from a
checkout (the folder that contains `plugin.json`). The same folder also ships
as `toolport-agent-plugin.zip` on the
[releases page](https://github.com/btsouth/toolport/releases). The plugin
bundles the gateway's MCP server entry plus a skill that teaches the agent
Toolport's search → call workflow, and the same folder also carries the Claude
Code plugin layout. It launches the gateway already installed by the desktop
app, so every plugin install shares your existing servers, credentials, and
profiles.

If you already connected that client in the app's Clients view, disconnect it
there first. VS Code, Claude Code, and GitHub Copilot CLI are all managed there,
and leaving both in place connects the gateway twice and shows every meta-tool
in duplicate. Details
in [packaging/agent-plugin/toolport/README.md](../packaging/agent-plugin/toolport/README.md).

## Headless gateway

For Docker and MCP over HTTP, see [Headless gateway](headless.md).

## Client access in 2.0

Servers have one on/off switch. An off server is hidden from every client. On the
Clients page, Access can select **All enabled servers** or a named **access set**.
Access sets narrow server and tool access; manage them and project folder routing
under **Settings > Access**. Folder routing takes precedence over client access,
then `TOOLPORT_PROFILE`, then the default access. Unknown access sets fail closed.

The v3 registry migration backs up the original document and turns on the union
of servers included in existing profiles. If the old active profile was narrower,
it pins that profile as the default. Existing client bindings, folder mappings,
tool scopes and integrity stores keep their stable profile IDs. When the server
sets match, the old default tool policy is retained until you explicitly choose
All enabled servers in Settings. The default integrity store remains the same.

Shared HTTP tokens keep their existing full connected set when no access set is
selected. Named access sets narrow their servers; tool restrictions apply to
stdio clients. This preserves HTTP access during the upgrade.

### Disconnect and original configs

Before its first edit, Toolport saves exact original bytes or a file-absent record
under its data directory's `backups/<client>/original-<path hash>.json`. The record
includes the path, content hash, capture time and Toolport version. It is separate
from the rotating backups and uses owner-only permissions (Unix modes or a
private Windows ACL). Original provenance is retained after disconnect, so
repeated removal and a later uninstaller preserve the restored config. Reconnecting
captures a fresh original and replaces the completed snapshot payloads. Client
config writes and restoration preserve the existing file mode.

Disconnect restores exact original bytes when the config still matches Toolport's
last write and no intervening native edits were observed. Otherwise it preserves
your edits and reverses Toolport's changes, restoring moved entries without
replacing entries you re-added. A snapshot first captured after an older Toolport
install uses this merge path and the existing move record. The original pre-install
bytes of that older installation may be unavailable.

Settings offers **Remove Toolport from all clients**, with confirmation and
per-client results. The same operation is available through the gateway CLI; see
[headless usage](headless.md#remove-client-connections). Package uninstall hooks
are separate from this command.
