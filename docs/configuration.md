# Configuration

Discovery defaults to Auto per identified client, based on native search and
late tool-list refresh support. Choose an override in Clients. See
[client capabilities and permission limits](client-discovery.md). Safety is a
separate global policy, enforced in every discovery mode. Client identity is
written automatically when you connect:

- `TOOLPORT_CLIENT_ID=<id>` - identifies this client for live profile resolution
  (written automatically when you Connect a client).
- `TOOLPORT_ATTRIBUTION_ID=<id>` - display-only identity added by repairs and
  plugin launches. It never selects access, profile, or discovery policy.
- `TOOLPORT_PROFILE=<name>` - initial profile scope for a scoped install. Unset =
  follow Default access (resolved live via `TOOLPORT_CLIENT_ID`).
- `TOOLPORT_DISCOVERY=lazy|full|grouped` - optional process default for a standalone
  gateway. Shared daemon sessions use their per-client choice or Auto.
- `TOOLPORT_REGISTRY=<path>` - override the registry file location. Defaults to a
  stable per-user path so packaged and unpackaged clients agree.
- `TOOLPORT_DATA_DIR=<path>` - override the full Toolport data directory. A desktop
  launch with this override keeps its startup migration within that instance:
  it does not rewrite client configs or agent hooks in the user's normal home.
  On Linux, Toolport also writes it into the entry of every row that is not a
  client's main config (a T3 Code home or a location you added), because such a
  client may set its own `XDG_CONFIG_HOME` and the gateway would otherwise look
  for its data there. macOS and Windows entries never get it. Toolport changes
  that value later only if it wrote it itself, so a folder you set by hand, or
  one another Toolport on its own data folder wrote, stays. See
  [T3 Code](t3-code.md#the-data-folder-in-a-rows-entry) for the limits.
- `TOOLPORT_RESULT_BUDGET=<bytes>` - cap oversized tool results at this many bytes
  (0 disables it). Optional; default budget applies when unset.
- `TOOLPORT_HTTP=<port>` (with optional `TOOLPORT_HTTP_HOST`, default `127.0.0.1`,
  and `TOOLPORT_HTTP_TOKEN` for the required bearer token) - run the gateway in
  HTTP/OpenAPI mode instead of stdio, for Open WebUI and other OpenAPI clients (see [Open WebUI](openwebui.md)). The in-app Settings -> Connections toggle sets these for you, and the
  gateway refuses to bind without a token or registered HTTP client. For isolated
  local development only, `--insecure-loopback` explicitly permits an unauthenticated
  loopback listener; it never permits an open non-loopback bind.
- `TOOLPORT_METRICS=1` - opt-in Prometheus `GET /metrics` on the HTTP surface.
- `TOOLPORT_DEBUG=1` - per-request gateway trace logging.
- `TOOLPORT_GATEWAY_TOPOLOGY` - retired in 2.0. A `legacy` value is ignored and
  recorded once at gateway startup.
- `TOOLPORT_CODE_MODE=1` - force-enable code mode (`toolport_run_script`) even if Settings
  has it off. Code mode is **on by default**; turn it off under Settings > Tools or with
  `"codeMode": false` in the registry. Each
  in-script tool call still respects profile scope and human approval; code mode is not a
  security boundary.

Every `TOOLPORT_*` name still accepts the pre-rename `CONDUIT_*` alias (for example
`CONDUIT_HTTP_TOKEN` continues to work). Prefer `TOOLPORT_*` in new configs.

**One gateway per host.** Client-spawned stdio gateways use a small adapter by
default; one host daemon owns the router and shares ordinary downstream
connections. The 2.0 upgrade drops a stored `gatewayTopology: "legacy"`, and the
legacy environment override is ignored, with a notice in the gateway log. Existing Shared HTTP client entries
and their authentication remain unchanged at startup. Connecting, resetting or
migrating a client explicitly writes the stdio adapter entry. Settings > Connections
still provides the HTTP/OpenAPI bridge.
The adapter retains its in-process fallback when daemon spawning fails and its
private gateway fallback when the shared daemon is unhealthy. Ambiguous startup
failures still refuse to start a competing gateway.

**Discovery mode per HTTP client.** The stdio gateway resolves its client's
per-client override or Auto. The HTTP/OpenAPI bridge honors all three explicit
`clientDiscovery[<http-client-id>]` values for the bearer identity, including
Grouped. An absent entry uses Auto. Anonymous connections use the global mode.

**Server instructions per profile.** The gateway sends a block of instructions to every
client when it connects. Some clients, including Claude Code, add each server's
instructions to the model's context, so connecting one gateway several times (one entry
per profile) repeats the same text. Set `instructions` on a profile in `registry.json`
to replace what connections scoped to it receive, or set it to `""` to send none. This
keeps the built-in text on `infrastructure` and sends nothing for `postgres`:

```json
{
  "profiles": [
    { "id": "infrastructure", "name": "Infrastructure", "enabledServerIds": ["proxmox"] },
    {
      "id": "postgres",
      "name": "Postgres",
      "enabledServerIds": ["postgres"],
      "instructions": ""
    }
  ]
}
```

A top-level `gatewayInstructions` works the same way for every profile that doesn't set
its own. Leave both out to keep the built-in text everywhere.

The profile is the one the connection is scoped to: a registered HTTP client's
`profile`, or the stdio client's profile. A connection without one uses the gateway's
own access set, which is Default access unless `TOOLPORT_PROFILE` sets another.
Changes apply the next time a client connects and don't restart any servers.

**Code mode limits.** Execution and validation run Boa in a separate
worker process. The parent enforces the 60-second wall-clock budget even during pure
JavaScript and permits at most four simultaneous runs. Each worker has a 512 MiB allocation budget: Linux uses `RLIMIT_AS`
before exec, Windows assigns the suspended child to a memory-limited Job Object, and
macOS uses a worker-only Rust allocator cap because Darwin's `RLIMIT_AS` is advisory.
The macOS cap covers Boa's Rust heap, not the process's total resident memory. Allocation
refusal terminates the worker and returns a script error; the gateway stays available.
On all supported platforms, a worker allocation guard uses a dedicated exit code even
for fallible buffer allocations. Memory-budget audit attribution comes from the
worker's exit status, not error text thrown by JavaScript.

Source is capped at 256 KiB, `data` or `input` at 4 MiB of JSON, and `inputSchema` at
64 KiB on both stdio and HTTP. HTTP's 4 MiB whole-request cap still applies. Worker
messages, including host results and the final aggregate, are capped at 16 MiB per
frame. Oversized messages fail explicitly. Host calls still run through the parent's
scope, approval, content-defense, and rate-limit checks. On failure, completed calls
and the last checkpoint remain available; calls already in flight are cancelled where
supported and must not be automatically retried.

**Code mode signatures.** While code mode is on, each `toolport_search_tools` hit ends
with a TypeScript-style signature for its script call, for example
`servers.github.create_issue(args: {body?: string; owner: string; repo: string; title: string}): ToolResult`.
A menu row gains it as a trailing string; an exact-name definition gains a `signature`
field. A script written from a signature is valid against the tool's schema: types may
be wider than the schema (`string` for a pattern, `unknown` for what TypeScript cannot
spell), but a required argument is never shown as optional. `allOf` branches are
merged, `anyOf` and `oneOf` become unions of the merged shapes, and `args?` appears
only when the schema accepts `{}`. Signatures are capped at 240 characters. A longer
one is shortened in steps: nested objects become `object`, the typed return becomes
plain `ToolResult`, optional parameters fold into `...+N optional`, enums become their
base type, and required parameters keep their names with an `unknown` type or fold
into `...+N required`. When the upstream tool declares an `outputSchema`, the return
reads `ToolResult<...>` and types `structuredContent`, because calls inside a script
are not shaped. The schema itself stays out of `tools/list` and search results. Names
without a `__` separator, such as Grok's dashed `server-tool` spelling, get `servers.*`
stubs too; a name with no server part is shown as `toolport.call("name", args)`, and
one too long for the cap as `toolport.call(name, args)`, where `name` is the hit's
name. A recursive type is named in the hit, with a note that `toolport.describe` has
its definition. In a script, `toolport.describe(name)` (or
`toolport.describe(servers.s.tool)`) returns `{name, signature, inputSchema, truncated}`
with the complete signature, recursive types written as `type Name = ...;` lines ahead
of it, or `null` for a name outside your scope. `truncated` is true, with a
`truncatedReason`, only when a schema is past the renderer's guards. A description too
large for the code mode frame comes back as `{name, error, size, limit}` for that call
only. Describe sees exactly the tools search can return. It costs no call budget and
works in `validate` dry runs. With code mode off, search output is unchanged.

**Semantic search (optional).** Lazy discovery ranks tools lexically by default. Point it
at any `/v1/embeddings` endpoint (LM Studio, Ollama, or a cloud provider) to blend in
embedding similarity for paraphrased queries: `TOOLPORT_SEMANTIC=on`,
`TOOLPORT_EMBED_ENDPOINT`, `TOOLPORT_EMBED_MODEL`, plus optional `TOOLPORT_EMBED_KEY`
(endpoint auth) and `TOOLPORT_EMBED_BLEND`.

**Multiple accounts for the same service.** Credentials belong to a server, not an
access set. To use, say, a work and a personal GitHub, add GitHub twice as two
servers ("GitHub (work)", "GitHub (personal)"), authenticate each with its own
account, and include one in each access set. A client using the work access set
(chosen in Clients, or `TOOLPORT_PROFILE`) then only ever sees the work account.
Tool names are namespaced per server, so the two never collide even in the same
access set. In `registry.json`, access sets are stored as `profiles`.

**Upgrading from 1.x.** The first 2.0 start upgrades `registry.json` through schema v2 to v3.
Before changing it, Toolport saves the 1.x file next to it as
`registry.json.v1-<time>.bak`. User data from features 2.0 removed is copied to
`exports/` in the data directory, never overwriting a file there: personal agent
rules as `rules-<date>.md`, saved routines as `routines-<date>.json` (the original
`routines.json` stays), and agent permission rules as `agent-permissions-<date>.json`.
The schema migration does not edit client files. Safety, Code Mode and server
environment choices carry over. Discovery stays as it was: clients on the old
Lazy default keep Lazy. See [Upgrading from 1.x](migration.md).
Released 1.x builds do not check the schema version. 2.0 keeps legacy safety
toggles as a compatibility mirror, but a rollback still needs the original
v1 backup. Follow the guide before starting 1.24 again.

### Downstream lifecycle

Toolport starts downstream servers when a client first uses them. A saved tool
catalog answers tool discovery without starting the server. If no catalog exists,
the first discovery request starts the visible servers to learn their tools.
The first prompt or resource list waits for the server's complete catalog.
Every dispatch to a stopped server waits up to 30 seconds for startup, including
resource reads, prompts, completions and tools approved after a long hold.
Uncertain failed operations are never replayed automatically.

A server stays warm for five minutes after its last completed use. Active calls,
suspended requests and resource subscriptions keep it running. After that idle
period, Toolport stops the connection and keeps its catalog; the next use starts
it again. The idle period is a constant, not a setting. An idle connection loses
process-local sessions.

A connection failure retries in the background with exponential backoff from
two seconds to five minutes, with jitter. A demand call can retry once 15 seconds
have passed since the last attempt. Reaching Ready resets the failure count.
Sign-in failures wait for credentials to change. Registry edits reuse servers
whose effective connection spec is unchanged, preserving their processes and
calls in flight. Changed servers get a new supervisor and start on their next
use, or immediately when they have active resource subscriptions. The new
connection restores those subscriptions. Policy-only edits do not restart
connections. Fresh catalogs pass the integrity gate before calls can use them.

### Hiding a server's prompts

Some clients, including Claude Code, show MCP prompts as slash commands. A server
that ships prompts you never use can crowd that menu. To keep a server's tools
but drop its prompts, turn on **Hide prompts** when you edit the server, or set
`hidePrompts` on its entry in `registry.json`:

```json
{
  "id": "docs",
  "name": "Docs",
  "transport": "stdio",
  "command": "npx",
  "args": ["-y", "example-docs-mcp"],
  "hidePrompts": true
}
```

Hidden prompts are left out of `prompts/list`, and `prompts/get` and prompt
completion refuse them. The server's tools and resources are unaffected. The
setting is a policy edit, so it applies to connected clients without restarting
the server, and Toolport sends `notifications/prompts/list_changed` so clients
that support it refresh their list. It is off by default and stays on this
machine: team and personal sync neither share it nor reset it.
