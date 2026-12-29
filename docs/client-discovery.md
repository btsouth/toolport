# Client discovery defaults

Auto is the default in Clients. Each client's measured default comes from
`src-tauri/src/clients/discovery.rs` and travels with the detected client to both
shells. opencode uses Lazy; Codex and Cursor use Full; Claude Code uses Full up
to 800 tools and Lazy above that, as described below. The 2026-10-09 live CLI
benchmark found Claude Code Lazy matched Full's 27/30 strict fixture successes at
1,707 tools with 78.7% less mean input. These are fixture results for those
builds and models, not production-service acceptance. Other defaults retain the
capability-based choice below. Unknown means unverified.

Claude Code's Auto lists the catalog in Full up to 800 downstream tools in its
scope. Full gives Claude Code the same tools it would see without Toolport, and
Claude Code's own tool search defers them, so Toolport adds no input. Lazy is
used only above the limit, where both measured workloads favor it:

- 2026-10-15 (Claude Code 2.1.300, Haiku 5.5, 30 one-call dev tasks per cell):
  Lazy used 31.5% more mean input than Full at 50 tools, 5.0% less at 150,
  42.0% less at 400 and 80.8% less at 1,707, with equal success.
- 2026-10-18 (Claude Code 2.1.286, Sonnet 5.5, REA crackme tasks with 5 to 10 tool
  calls, 10 runs per cell): against Claude Code's own search, Lazy used 33% to 46%
  more input at 207 and 375 tools, 3% more at 707 and 22% less at 1,207.
  Toolport in Full matched Claude Code alone within 4%. See
  [the benchmarks](../BENCHMARK.md#rea-reverse-engineer-anything-2026-10-18).

The longer tasks move the crossover from about 130 tools to somewhere between
707 and 1,207, so the limit sits above the last point where Lazy still cost
more. Lazy's cost is mostly per search and grows with the number of steps, while
Full's deferred tool names cost a little on every request.
The limit applies once every server in the client's scope has finished starting.
If the catalog grows past the limit, the next list answers Lazy and clients are
told the list changed. An explicit per-client or global mode, or
`TOOLPORT_DISCOVERY`, always wins.

Codex 0.162.1 shows no tools at all from a server that lists more than 2,048.
When a Full list for Codex would pass that limit, Toolport answers with the Lazy
search tools instead, so Codex keeps a working search.

Auto is resolved at request time. Existing installs receive updated defaults
without a migration or config rewrite; explicit Full, Lazy and Grouped choices
remain unchanged.

A cold Full `tools/list` waits for the first catalogs within the client's budget
below, including startup and rooted servers in one deadline. It then answers
with whatever has loaded and still sends `notifications/tools/list_changed`
for later arrivals. Codex and Cursor do not re-list on the measured builds, so
Full also exposes the compact scoped search and call helpers. Use search when a
tool is not in the client list or the catalog changed; dispatch keeps the same
authorization, scope and result isolation as Lazy. Clients not marked as ignoring
refresh do not get these extra Full helpers. No new setting is added.
Clients with verified refresh retain the two-second bound
from #1052. Warm lists with cached tools for the client's view answer immediately.
The longer budget applies only to Full mode; Lazy, Grouped, prompts and resources
retain the two-second catalog bound. This adds no setting or registry version.

Codex uses eight seconds, leaving two seconds below its documented default
`startup_timeout_sec` of ten seconds for protocol overhead. Cursor, API hosts and
unknown clients use five seconds: half that known startup window, allowing more
first catalogs while limiting latency when the host timeout is unknown. This is
a conservative fallback, not a verified timeout guarantee for those hosts or for
customized shorter client timeouts. API identifiers describe custom HTTP hosts,
not new file-based adapters.

| Client ID            | Native search / deferral | Tool-list refresh   | Auto                | Cold Full budget | Evidence                                                                                                                                                                                                                                                                                 |
| -------------------- | ------------------------ | ------------------- | ------------------- | ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `claude-desktop`     | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `cursor`             | Yes                      | No (live CLI)       | Full                | 5 s              | [Cursor dynamic discovery](https://cursor.com/blog/dynamic-context-discovery); [MCP docs](https://cursor.com/docs/mcp) and [current changelog](https://cursor.com/changelog) do not document list-changed refresh                                                                        |
| `droid`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `crush`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `anythingllm`        | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `vscode`             | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `vscode-insiders`    | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `visual-studio`      | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); Windows only, search and notification behavior unverified                                                                                                                                                                                            |
| `copilot-xcode`      | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); macOS only, search and notification behavior unverified                                                                                                                                                                                              |
| `amp`                | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `windsurf`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `devin-cli`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `opencode`           | 2.x: Code Mode catalog   | Yes                 | Lazy                | 5 s              | [Client conformance source evidence](client-conformance.md#verified-notification-evidence), checked 2026-10-09; 2.x deferral measured in [the REA benchmark](../BENCHMARK.md#rea-reverse-engineer-anything-2026-10-18)                                                                   |
| `kilo-code`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `grok`               | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `codex`              | Yes                      | No (source checked) | Full                | 8 s              | [Codex config reference](https://developers.openai.com/codex/config-reference); [notification handler at 2351d9e1](https://github.com/openai/codex/blob/2351d9e1b608e6f9d9a3699b71d7eb39ee41cfa4/codex-rs/rmcp-client/src/logging_client_handler.rs#L78-L80) only logs tool-list changes |
| `github-copilot-cli` | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `antigravity`        | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `claude-code`        | Yes                      | Yes                 | Full, Lazy over 800 | 2 s              | [Claude Code: tool search and dynamic updates](https://code.claude.com/docs/en/mcp)                                                                                                                                                                                                      |
| `dcode`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `gemini-cli`         | Unknown                  | Yes                 | Lazy                | 5 s              | [Client conformance source evidence](client-conformance.md#verified-notification-evidence), checked 2026-10-09                                                                                                                                                                           |
| `qwen-code`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `junie`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `cline`              | Unknown                  | Yes                 | Lazy                | 5 s              | [Client conformance source evidence](client-conformance.md#verified-notification-evidence), checked 2026-10-09                                                                                                                                                                           |
| `roo-code`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `warp`               | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `amazon-q`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `kiro`               | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `auggie`             | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `qoder-cli`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `kimi-code`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `deepseek-harness`   | Unknown                  | Yes                 | Lazy                | 5 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `reasonix`           | Yes                      | No (captured)       | Full                | 5 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `mistral-vibe`       | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `codewhale`          | Yes                      | No (source checked) | Full                | 5 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `openclaw`           | Yes                      | Yes (checked)       | Full                | 2 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `rovo-dev`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `rovo`               | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `openhands`          | No                       | No (captured)       | Lazy                | 5 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `nanobot`            | No                       | No (captured)       | Lazy                | 5 s              | [Client conformance captured startup](client-conformance.md#verified-notification-evidence), checked 2026-10-18                                                                                                                                                                          |
| `picoclaw`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md#picoclaw). Search and notification behavior unverified                                                                                                                                                                                                 |
| `zcode`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `command-code`       | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `workbuddy`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `workbuddy-ai`       | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `codebuddy-code`     | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `forgecode`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `aiderdesk`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `cortex-code`        | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md#snowflake-cortex-code); search and notification behavior unverified                                                                                                                                                                                    |
| `nullclaw`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md#nullclaw). Search and notification behavior unverified                                                                                                                                                                                                 |
| `tabnine`            | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `zed`                | Unknown                  | Yes                 | Lazy                | 5 s              | [Client conformance source evidence](client-conformance.md#verified-notification-evidence), checked 2026-10-09                                                                                                                                                                           |
| `lm-studio`          | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `jan`                | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `boltai`             | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `pi`                 | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `omp`                | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `goose`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `hermes`             | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `continue`           | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `witsy`              | Unknown                  | Unknown             | Lazy                | 5 s              | [Client adapter notes](clients.md); search and notification behavior unverified                                                                                                                                                                                                          |
| `anthropic-api`      | Yes                      | Unknown             | Full                | 5 s              | [Anthropic tool search](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool); host notification behavior unverified                                                                                                                                           |
| `openai-api`         | Yes                      | Unknown             | Full                | 5 s              | [OpenAI tool search](https://developers.openai.com/api/docs/guides/tools-tool-search); host notification behavior unverified                                                                                                                                                             |

Verification: a bounded GitHub code search for `list_changed repo:openai/codex`
and a shallow source checkout found `on_tool_list_changed` in the RMCP handler.
At revision `2351d9e1b608e6f9d9a3699b71d7eb39ee41cfa4`, that callback logs only;
the elicitation service delegates notifications to it. This verifies receipt,
but not automatic catalog refresh. Cursor's MCP docs and current changelog were
searched for list-changed support without finding a documented refresh contract;
the 2026-10-09 live CLI probe then delivered a notification without a re-list.
Claude Code and opencode re-listed; Codex and Cursor did not on the tested builds.
These observations do not establish refresh behavior for every client version.

Choose Full, Lazy or Grouped in the existing per-client control to override Auto.
Existing `clientDiscovery` entries are preserved, including Grouped. Clearing an
entry restores Auto; this needs no schema migration (registry v3 stays v3).
`client:<adapter-id>` HTTP identities use the same table and adapter override
unless an override exists for the bearer ID itself. Arbitrary bearer IDs
stay conservative; Toolport does not guess capabilities from a display label.
Identified connections use Auto instead of the global discovery default; the
global mode and legacy boolean still apply to anonymous connections, including
stdio adapters with generated PID identities and no stable client ID. An explicit
`TOOLPORT_DISCOVERY` on a standalone stdio gateway still wins; shared daemon
sessions resolve their per-client choice or Auto.

Full exposes Toolport's downstream names and schemas for the client's own search.
Lazy and Grouped dispatch through `toolport_call_tool`, so client-side rules
cannot target individual downstream tools. Client per-tool permission rules need
Full mode. Gateway prefixes and renamed tools can also require updating rule
names; vendor-specific allow/deny matching has not been verified end to end.
Toolport access sets, tool restrictions, Safety and quarantine apply in every
mode, even to direct calls for tools that were not advertised.

The regression `discovery_surface_token_measurement` reports `cl100k_base` counts
for the exact serialized tool arrays with Code Mode off and a fixed 14-tool
fixture. It also checks that the lazy floor is independent of catalog size.
These are MCP catalog costs, not vendor prompt usage or billed savings after
native deferral and caching. Small catalogs can cost less than the lazy floor.

Stdio downstream initialize retains its 10-second bound (with the existing launcher
exception). The first tool catalog has a separate 30-second deadline shared by
all pages. This covers the observed legitimate 15-second catalogs plus catalog
work, matches the existing live-call/traversal cap, and still fails hung servers
cleanly. Existing supervisor retry backoff is unchanged. Adapter prefixes are
normalized only for capability lookup, never for session ownership or scope.
