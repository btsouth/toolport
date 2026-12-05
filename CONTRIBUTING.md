# Contributing to Toolport

Thanks for your interest. Toolport checks and sets up every coding agent on a machine.
It has three parts: the `toolport` CLI (Rust, published to npm as `@toolport/cli`), a
Tauri desktop app (Rust backend, React and TypeScript frontend, plus a native GTK shell
on Linux), and the `toolport-gateway` binary that agents spawn for MCP.

Want to ask a question, float an idea, or talk through a change before you build
it? Join the [Discord](https://discord.gg/Xsn27MxdBA). New contributors welcome,
and we merge community PRs regularly.

## Which branch

Open pull requests against `main`, which is Toolport 2.x. The 1.24 line gets
security and breakage fixes only, on `release/1.x`. Target that branch only when
the fix is for 1.24.

## Localization

The desktop app and the Linux GTK app are available in English, Japanese,
Simplified and Traditional Chinese, Korean, Spanish, French, German, and
Brazilian Portuguese. People choose a language in Settings → General → Language.

**You don't need to translate anything to contribute.** Write new UI text in
English and wrap it: `useI18n().t("English sentence", { name })` in components,
`translate(...)` in helpers, `crate::i18n::tr(...)` or `trf(...)` in Rust. If you
can, also add the sentence to `src/locales/<group>/en.json` (key and value both
the English text). Anything without a translation shows in English, CI only
warns about it, and maintainers fill in the other languages before a stable
release. Fluent speakers are very welcome to fix or add translations; product
terms for each language are in `src/locales/GLOSSARY.md`.

A few rules CI does enforce, because breaking them breaks the app:

- Use complete sentences with named `{placeholders}`, and keep the same
  placeholders in every translation.
- Don't translate identifiers, commands, URLs, or text that comes from users or
  MCP servers.
- Never compare, key or store translated text. Translate only what is shown.
- For links or emphasis inside a sentence, use `Trans` with React elements as
  values, never HTML strings.

`npm run check:locales` runs these checks and lists untranslated text as
warnings. `npm run check:locales:complete` treats those warnings as errors; stable
releases run it. `npm run smoke:localization` runs the browser fixture through
every language. Both `check:locales` and the smoke run in `verify:frontend` and CI.
Translations ship with the application; the running app never contacts a
translation service. Language catalogs are loaded on demand with English as
the fallback if a dictionary cannot be loaded. The GTK interface, tray menus and native notifications use the same embedded
JSON catalogs and machine-local language setting. Raw backend and MCP diagnostics
retain their original wording.

Each English message belongs to exactly one group. Never duplicate keys across
groups. Mark deferred labels with `msg("English source message")`. Translate UI labels at rendering
time, keeping keyboard keys, comparison values, lookup identifiers, and React
keys unchanged. Notification-only callbacks should use `translate` so changing
language does not restart data-loading effects.

Native code uses `crate::i18n::tr("Source")` or `trf("Source {name}", ... )`.
Mark deferred native source labels with `msg("Source")`. GTK source bindings under
`linux_native::i18n` retain explicit source keys and owned interpolation values,
so language changes update text without replacing open forms. Never translate
commands, identifiers, paths, or other user data as catalog keys.

Set `TOOLPORT_VERIFY_DIR` to store verification logs/screenshots outside the
checkout, and `TOOLPORT_BUILD_DIR` to use an external frontend build directory
(also respected by `bench:bundle`).

## Quick start

Requires Node 20+ and the Rust toolchain.

```bash
npm install
npm run build:gateway   # build the gateway binary (clients spawn it; needed when running from source)
                       # uses --no-default-features to skip Tauri/WebKit for a fast compile
npm run tauri dev       # run the desktop app
```

**Dev data directory:** debug builds (`tauri dev`, `cargo build` without `--release`)
use a separate data dir — `%APPDATA%\\Roaming\\Toolport-dev` on Windows,
`~/.config/Toolport-dev` on Linux/macOS — so development never touches your
installed release data. Override with `TOOLPORT_DATA_DIR` (legacy: `CONDUIT_DATA_DIR`)
for headless tests.

On macOS/Linux, see the platform notes in the [troubleshooting guide](docs/troubleshooting.md).

## Development workflow

### What hot-reloads vs what needs a rebuild

| You changed                                              | What happens                                                                                                                                |
| -------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| React/TS frontend (`src/`)                               | Vite hot-reloads instantly — no restart needed                                                                                              |
| Rust backend (`src-tauri/src/`)                          | `npm run tauri dev` recompiles and restarts the app automatically                                                                           |
| Gateway binary (`src-tauri/src/bin/toolport-gateway.rs`) | **Not rebuilt by `tauri dev`.** Run `npm run build:gateway` after changes, then restart any connected clients so they re-spawn the gateway. |

The gateway is a separate binary that AI clients spawn as a subprocess. Packaged
releases bundle it, but when running from source you must build it manually:

```bash
npm run build:gateway   # one-time, or after gateway code changes (--no-default-features)
```

If a client reports the gateway "was not found," you forgot this step.

### Running tests

```bash
# Backend (Rust: library, binaries, and integration tests)
npm run test:rust

# Headless gateway security smoke (Node source of truth; build gateway first)
npm run build:gateway
npm run smoke:headless

# Windows PowerShell mirror
powershell -ExecutionPolicy Bypass -File scripts/smoke-headless.ps1

# Frontend unit tests (Vitest)
npm run test

# Windows installer script (Pester 5, Windows only)
npm run test:install-script

# Frontend type-check + build
npx tsc --noEmit && npm run build
```

The Rust suite includes unit tests in each module (`clients`, `catalog`,
`registry`, `router`, `oauth`, etc.), binary-target tests, and integration tests
in `src-tauri/tests/`. Use the npm script above so your local target selection
matches CI. Frontend tests use [Vitest](https://vitest.dev) and live alongside
the code as `*.test.ts` or `*.test.tsx` files inside `src/`, depending on whether
the test contains JSX.

### Run the smallest loop your change needs

`npm run test:rust` builds with the `desktop` feature, which pulls Tauri and
(on Linux) WebKitGTK: **528 crates against 288 without it**. On a laptop or a
default 32G Codespace that is the difference between a build that finishes and
one that fills the disk. Most changes do not need it.

**Frontend only** (anything under `src/`, including every panel in
`ActivityView.tsx` and `SettingsView.tsx`) needs no Rust build at all:

```bash
npm run test          # vitest
npm run lint
npx tsc --noEmit
```

**Rust outside `src-tauri/src/desktop.rs`** runs with the desktop feature off,
which is also exactly what CI runs:

```bash
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib clients
```

A filter runs a different subset than the full suite does, which can expose test
interference the whole run happens to avoid. If a filtered run fails, re-run the
named test on its own before assuming your change caused it, and check whether
it also fails on `main` (SBS-904 is one such case).

**Only `desktop.rs` itself needs the full build.** That module is
`#[cfg(feature = "desktop")]`, so a test you add there does not run under
`--no-default-features` and therefore **does not run in CI either**, since every
Rust job there passes that flag. If the logic you are fixing has no Tauri
dependency (file reads, string formatting, path resolution), prefer moving the
core into the module that owns it (`gatewaylog`, `registry`, `clients`, ...) and
leaving a thin caller in `desktop.rs`. That makes it testable in the light loop
and gets it CI coverage it would otherwise never have.

If `target/` is still too large, `--lib` alone beats `--lib --bins --tests`,
`cargo clean -p conduit` drops just this crate's artifacts, and
`CARGO_TARGET_DIR=/some/other/volume` moves the whole thing off a full disk.

### Let CI do the verifying

CI runs frontend and installer checks on every pull request. PRs limited to
`src/`, `public/`, `index.html`, or Vite/TypeScript configuration skip unchanged
native code. Rust, dependency, script, workflow, and unknown-file changes run the
full native matrix, including the platforms most contributors do not have.
Pushes to `main` always run the full matrix. You do not need a clean local run before opening one:
push a draft PR and iterate on what CI reports. That is the intended path when
your machine cannot build the whole project, and it is never treated as a lower
grade of contribution.

The GitHub required check is still named **Build + test**. That name is a
merge gate over frontend checks, the selected Linux and headless Rust suites
(the Windows keyring tests live on `windows-latest`), both installer suites,
and pinned install URLs (SBS-874). Failed or cancelled checks and unexpected
skips block this gate. ESLint warnings, all three Linux Clippy feature sets,
and changed-line Rust formatting also block it.
Adding the individual job names as separate required contexts is a GitHub
settings click; it is not something a workflow file can do.

`scripts/install.ps1` is the `irm ... | iex` one-liner, so a regression in asset
selection, checksum enforcement, or the silent-install flag reaches users with no
build step in between. `scripts/install.Tests.ps1` drives the real script end to
end with the GitHub API, the download, and the installer mocked. It needs
[Pester](https://pester.dev) 5.5 or newer, which is not the version bundled with
Windows PowerShell 5.1:

```powershell
Install-Module Pester -MinimumVersion 5.5.0 -Force -Scope CurrentUser -SkipPublisherCheck
```

`Get-FileHash` is deliberately left unmocked there: the download mock writes known
bytes and the fake release advertises their real digest, so a checksum test fails
if verification is ever skipped or inverted. Keep it that way when adding cases.

### Formatting

Prettier enforces consistent formatting across the frontend and docs. The CI
checks this on every PR, but you can fix issues locally before pushing:

```bash
npm run format        # format all files in place
npm run format:check  # check only (fails without writing — same as CI)
```

**Do not run `cargo fmt` on the whole crate.** CI checks only changed Rust lines
with Rust 1.99.0, without following child modules. Legacy formatting elsewhere
stays untouched. PRs compare against their base, pushes against the previous
commit, and manual runs against the checked commit's parent. Compare against
your target branch, and format only affected hunks when needed:

```bash
RUSTUP_TOOLCHAIN=1.99.0 python3 scripts/check-rustfmt.py --base origin/main
RUSTUP_TOOLCHAIN=1.99.0 python3 scripts/check-rustfmt.py --base origin/main --fix
```

If your editor formats Rust on save, turn it off for this repo:

```jsonc
// .vscode/settings.json
{ "[rust]": { "editor.formatOnSave": false } }
```

If a review asks you to drop a formatter run, `git checkout main -- <file>` and
re-applying your change by hand is usually faster than unpicking the diff.

### Linting

ESLint catches code-quality issues and React anti-patterns. The CI runs it on
every PR:

```bash
npm run lint        # check
npm run lint:fix    # auto-fix what it can
```

ESLint uses `--max-warnings 0`, so warnings block the frontend job. Fix the
cause first. If changing an existing effect or event callback would change
behavior, a local exception needs a specific reason beside that expression.

### Rust linting

CI requires Clippy with `-D warnings` for all targets, including tests, in
three Linux feature sets: `search-static,test-support`,
`search-static,test-support,desktop`, and `search-static,test-support,gtk-desktop`.
Run each with the pinned toolchain:

```bash
cargo +1.99.0 clippy --manifest-path src-tauri/Cargo.toml --no-default-features --features search-static,test-support --all-targets -- -D warnings
```

Clippy and rustfmt jobs pin Rust 1.99.0 in `.github/workflows/ci.yml`; other
build jobs keep stable Rust. To bump the lint toolchain, update both job pins,
review new diagnostics, run all three feature sets and the changed-line check,
and keep any formatting fixes scoped to affected hunks.

### Git hooks (pre-commit)

When you run `npm install`, Husky installs a pre-commit hook that automatically
formats staged files with Prettier and auto-fixes lint errors with ESLint. This
catches formatting and lint issues before they reach CI.

If you need to bypass hooks for a specific commit (e.g., a work-in-progress
snapshot), use `git commit --no-verify` — but CI will still enforce all checks.

### Debugging

**Gateway verbose logging:** the gateway writes an always-on log (connection
lifecycle events) to a file in Toolport's data directory. Set `TOOLPORT_DEBUG=1`
(legacy: `CONDUIT_DEBUG=1`) to also capture per-request traces (tool-call arguments,
routing decisions, downstream responses). "Copy diagnostics" in the app bundles
this log with version info and a registry summary for bug reports.

```bash
TOOLPORT_DEBUG=1 npm run tauri dev
```

**Registry file:** stored at a stable per-user path (visible via "Open data dir"
in the app). The gateway watches this file and rebuilds live, so toggling a
server in the UI takes effect without restarting the client.

### Common gotchas

- **Gateway "not found" when running from source.** `npm run tauri dev` builds
  the app but not the gateway sidecar. Run `npm run build:gateway` once (and
  again after any change to `toolport-gateway.rs`).

- **macOS keychain prompts in dev.** An unsigned dev build gets an unstable
  code-signing identity, so the keychain re-prompts or denies reads. A signed
  release fixes this.

- **Linux: secrets fail without a keyring.** Secret storage uses the freedesktop
  Secret Service (libsecret). A headless box or a session without a running
  keyring daemon has nowhere to store secrets. Run in a desktop session with
  GNOME Keyring or KWallet unlocked.

For end-user troubleshooting (OAuth, AppImage, VS Code), see the
[troubleshooting guide](docs/troubleshooting.md).

## Layout

- `src/` - React/TypeScript frontend (the app UI).
- `src-tauri/src/` - Rust backend:
  - `lib.rs` - Tauri commands (the bridge between UI and backend).
  - `registry.rs` - the server/profile registry (Toolport's source of truth).
  - `clients.rs` - detecting and editing AI client configs.
  - `downstream.rs` - talking to MCP servers (stdio + http transports).
  - `router.rs` - aggregating tools/resources and routing calls.
  - `oauth.rs` / `secrets.rs` / `remote.rs` - auth and the OS keychain.
  - `catalog.rs` - the curated + registry server catalog.
  - `bin/toolport-gateway.rs` - the gateway binary clients connect to.

## Before you open a PR

Run the [tests described above](#running-tests). Please match the surrounding
style: the code favors small, well-commented functions that explain the _why_.
Keep comments at the density of the file you're editing.

## Good places to start

- **Support for a new agent**, or a fix to how Toolport reads one. New agents ship every
  month, and most need only a path, a definition and a test. See
  [Adding a new agent](#adding-a-new-agent) and the
  [good first issues](https://github.com/btsouth/toolport/labels/good%20first%20issue).
- New curated catalog entries (real, verified MCP servers) in `catalog.rs`.
- Frontend polish: empty states and error messages.
- Tests for any of the above.

## Adding a curated catalog entry

The catalog is a hand-verified list of popular MCP servers in
`src-tauri/src/catalog.rs`. Each entry becomes a one-click "Add" button in the
browse view. Two helpers cover every case:

### Remote (HTTP/SSE) servers

Use the `http()` helper inside `curated()`:

```rust
http("My Service", "What it does, in one line.", "https://mcp.example.com/mcp", "https://example.com/docs"),
```

That's it — the URL is the server endpoint. Most hosted MCPs use streamable-http.

### Local (stdio) servers

Use the `cmd()` helper:

```rust
cmd("My Tool", "What it does.", "npx", &["-y", "@scope/package-name"], &["API_KEY"], "https://github.com/org/repo"),
```

- `command` — the executable (`npx`, `uvx`, `node`, etc.)
- `args` — passed as-is to the command
- `env` — **names only** (e.g. `&["API_KEY"]`). Values are vaulted in the OS
  keychain at runtime; never hardcode them here. An empty `&[]` means no auth.
- `homepage` — link to docs/source so users can learn more

### After adding the entry

1. **Add a category** in `category_for()` so the entry groups correctly in the
   browse view (e.g. `"Databases"`, `"Search & knowledge"`). Entries without a
   category appear flat in search.

2. **Add credential guidance** (optional) in `credentials_for()`. This powers the
   guided "go get your creds" step. Return `(url, hint)` where `url` is a direct
   link to the provider's token page, or `""` if there's no single page (OAuth,
   connection strings, or no auth). Return `None` if you have no guidance.

3. **Verify it runs.** Add the server in the app (or via the catalog search) and
   confirm it connects and exposes tools. If it needs an API key, enter one and
   check the probe succeeds.

4. **Run the tests:**

```bash
cargo test --manifest-path src-tauri/Cargo.toml catalog
```

The catalog tests verify every curated entry has a non-empty name, a valid
target (URL or command), and a browse-view category — your new entry will be
checked automatically.

**Reference PR:** [#19](https://github.com/btsouth/toolport/pull/19) (Firecrawl
catalog entry — a single `cmd()` line + category).

<a id="adding-a-new-client"></a>

## Adding a new agent

Agents (called clients in the code) are AI tools that keep their MCP servers in a
config file on disk. Toolport finds each one, reads its servers, checks it in
`toolport scan`, and can write its gateway entry into the file. Most new agents use a
file shape Toolport already knows, so the change is a path, a definition, a test row, a
conformance profile and a docs row. A PR with just those is welcome. The logo and the
optional extras can come later, and we can finish them for you.

### Before you start

1. **Check that the agent reads a file.** It must read its user-level MCP servers from a
   plain JSON, JSONC, JSON5, TOML or YAML file when it starts. Some apps keep servers in a
   database instead (Cherry Studio and 5ire, for example), and a file Toolport writes
   never reaches them.
2. **Collect the evidence.** From the agent's own docs or source, find the file path on
   macOS, Linux and Windows, any environment variable that moves it, and what one local
   (stdio) and one remote server look like. Link these in your PR.
3. **Claim it.** Comment on the agent's issue, or open one, so two people don't build the
   same agent.

### 1. Pick the format

Match the file to a `Format` variant in `src-tauri/src/clients.rs`:

| Format                  | Shape                                                                | Used by                                                       |
| ----------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------- |
| `JsonMcpServers`        | `{"mcpServers": {...}}`                                              | Claude Code, Claude Desktop, Gemini CLI, Cline, Kiro and more |
| `JsonCursorMcpServers`  | `mcpServers`, with `"type": "stdio"` on local entries                | Cursor                                                        |
| `JsonCopilotMcpServers` | `mcpServers`, each entry needs `tools`, local ones `"type": "local"` | Copilot CLI                                                   |
| `JsonDroidMcpServers`   | `mcpServers`, every entry needs a `type`                             | Factory Droid                                                 |
| `JsonAmpMcpServers`     | the literal dotted key `amp.mcpServers`                              | Amp                                                           |
| `JsonQwenMcpServers`    | `mcpServers`, remote servers use `httpUrl` (HTTP) or `url` (SSE)     | Qwen Code                                                     |
| `JsonKimiMcpServers`    | `mcpServers`, remote servers set `transport: "sse"` for SSE          | Kimi Code                                                     |
| `JsonAuggieMcpServers`  | `mcpServers` in a settings file that must stay an object             | Auggie CLI                                                    |
| `JsonZCodeMcp`          | nested `mcp.servers`                                                 | ZCode                                                         |
| `JsonServers`           | `{"servers": {...}}`, every entry needs a `type`                     | VS Code                                                       |
| `JsonMcp`               | top-level `mcp` object, every entry needs a transport `type`         | Crush                                                         |
| `JsonOpenCodeMcp`       | `mcp` (or 2.x `mcp.servers`), `command` holds the full argv          | OpenCode, Kilo Code                                           |
| `JsonContextServers`    | `{"context_servers": {...}}` (JSONC)                                 | Zed                                                           |
| `TomlMcpServers`        | `[mcp_servers.name]` tables                                          | Codex, Grok Build                                             |
| `YamlExtensions`        | `extensions:` map with `cmd` and `envs`                              | Goose                                                         |
| `YamlMcpServers`        | `mcp_servers:` map with `command` and `env`                          | Hermes                                                        |
| `YamlMcpServersList`    | `mcpServers:` list                                                   | Continue                                                      |

Six more formats belong to one agent each and live in their own module under
`src-tauri/src/clients/` (`dsh.rs`, `reasonix.rs`, `codewhale.rs`, `openclaw.rs`,
`openhands.rs`, `nanobot.rs`). If your agent needs a new format, follow one of those and
say so in the issue first, since it is a bigger change.

### 2. Add the path

Add a match arm for your agent's id to both `resolve_client_config_path()` and
`resolve_client_config_path_linux_in()` in `src-tauri/src/clients.rs`. The Linux one is
separate so it can honor `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.

```rust
"my-agent" => home.join(".my-agent").join("mcp.json"),
```

Keep those two arms even when the real path needs more logic, because the path test
checks the default location through them. If an environment variable moves the file,
or the agent falls back between several files, also write a small resolver and a
wrapper for `ClientDef.path` to call. CodeBuddy Code is a good model:
`resolve_codebuddy_path()` picks the file and `codebuddy_path()` calls it with
`client_path_env`. Add the variable to `is_client_path_key()` in
`src-tauri/src/clients/test_paths.rs` and to `isolated_client_env()` in `clients.rs`,
so tests never read the value on your machine.

When the agent falls back between files, a higher priority file can appear after
Toolport has connected, leaving the gateway entry in the old one. List every candidate
in `resolve_legacy_config_paths()` in `src-tauri/src/clients/relocate.rs` so Disconnect
cleans them all up.

Toolport treats the config file's parent folder as the sign that the agent is
installed. If that folder is too broad (your home folder) or only appears after the
first MCP server is added, add an arm to `install_override()` that points at a folder
the agent creates on first run.

### 3. Register it

Add a `ClientDef` to `defs()`:

```rust
ClientDef {
    location: None,
    id: "my-agent",                 // stable, lowercase-kebab
    discovery: discovery::capabilities("my-agent"),
    tool_names: None,
    name: "My Agent",               // shown in the app and the CLI
    format: Format::JsonMcpServers, // from step 1
    uses_connectors: false,         // true only for agents managed through their own UI
    // Say where the file is and which docs or source show it.
    path: || client_config_path("my-agent"), // or your wrapper, like codebuddy_path
    plugin_scan: None,
},
```

Two lists describe the file:

- If the file holds the agent's other settings too, add the id to
  `config_is_whole_app_state()`. This records intent. Toolport already refuses to
  overwrite any config that has content it can't parse.
- If the agent reads a `.json` file as JSONC (comments and trailing commas), add the id
  to the list in `run_inner()` in `src-tauri/src/clients/mutation.rs`, so Toolport
  doesn't reject the file as invalid JSON. A file named `.jsonc` is exempt already.

### 4. Add tests

- Add a row to `CLIENT_PATHS` in `src-tauri/src/clients/paths_tests.rs`, in the same
  position as your `ClientDef` in `defs()`. It checks the path and format on all three
  operating systems.
- For a `JsonMcpServers` agent, add the id to `new_json_clients_are_registered` in
  `clients.rs`.
- Test what is specific to the agent, even when it reuses a format: read its documented
  local and remote examples, and check that Connect and Disconnect keep the user's other
  servers. `tabnine_reads_its_documented_examples` and
  `tabnine_connect_and_disconnect_keep_other_servers` in `clients.rs` show the pattern.
  `scan --all` only shows that Toolport finds and reads the file, so it doesn't replace
  these tests.
- If you wrote a resolver, test its environment variable and fallback files the way
  `codebuddy_code_follows_its_config_dir_and_legacy_files` does. If the agent falls back
  between files, also test that Disconnect cleans up after the active file changes, like
  `codebuddy_code_disconnect_cleans_earlier_candidate_after_switch`. For JSONC, check
  that Disconnect restores the file exactly, like
  `codebuddy_code_connects_its_jsonc_file_and_restores_it_exactly`.
- A new `Format` needs a round trip test (write servers, read them back, compare). See
  `json_mcpservers_round_trips`.

### 5. Add a conformance profile

Every agent needs an entry in the `profiles` array in
`test/client-conformance/profiles.json`, and the client conformance checks fail until
it has one. Without a captured handshake, add a documentation-only entry:

```json
{
  "id": "my-agent",
  "evidence": "documentation only",
  "initialize": null,
  "initialMethods": [],
  "listChanged": { "supported": null, "detail": "unverified" },
  "source": "https://my-agent.dev/docs/mcp",
  "observedSessionKind": null
}
```

### 6. Update the docs

- `docs/clients.md`: a row in the table, plus a short setup section if the agent has
  quirks worth knowing.
- `docs/client-discovery.md`: a row for the id. Copy one of the `Unknown` rows.
- `CHANGELOG.md`: one line under `[Unreleased]`, in an `### Added` section.

### 7. Optional extras

- **Logo.** An SVG in `src/assets/client-logos/` mapped in
  `src/components/ClientLogo.tsx`, and a PNG in `src-tauri/icons/client-logos/` mapped in
  `src-tauri/src/linux_native/branding.rs` for the Linux app. Use a mark the vendor
  publishes or one under an open license, and credit it in `THIRD_PARTY_NOTICES.md`.
  Without one, the app shows the agent's initials and the Linux app a generic icon.
- **Skills and rules.** If the agent loads skills or rules files, describe where it looks
  in `src-tauri/src/skills.rs` (the `docs_agent` entries are the pattern) and in
  `docs/skills-and-rules.md`.
- **`toolport up`.** Coding agents that `up` sets up by default are listed in
  `CODING_AGENTS` in `src-tauri/src/cli/manifest.rs`.

### 8. Verify

```bash
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib clients
node --test scripts/client-conformance-support.test.mjs  # every agent has a profile
npm run test:client-conformance                          # full replay, Linux, slower
```

With the agent installed, check that the CLI finds it:

```bash
cargo run --manifest-path src-tauri/Cargo.toml --no-default-features --features cli --bin toolport -- scan --all
```

**Reference PRs:** [#1211](https://github.com/btsouth/toolport/pull/1211) (Tabnine Agent:
a path, one `ClientDef`, a profile and docs) and
[#1453](https://github.com/btsouth/toolport/pull/1453) (CodeBuddy Code: an environment
variable, fallback files, JSONC and a logo).

## Reporting issues

Bugs and ideas are welcome in [Issues](https://github.com/btsouth/toolport/issues).
For security problems, see [SECURITY.md](SECURITY.md) (report privately, please).

## License

By contributing you agree your contributions are licensed under the repository's
[MIT license](LICENSE), which is and will remain the license for this repo (the
app and gateway). Toolport is open-core: the separate commercial Toolport Teams
server, under its own license, is what funds this free and open core.
