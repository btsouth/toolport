import { invoke } from "@tauri-apps/api/core";
import type { EditorSnapshot } from "./secretKeyChanges";
import { listen } from "@tauri-apps/api/event";
import type {
  AuditEntry,
  ClientActivity,
  AuditStats,
  AuthInfo,
  CatalogEntry,
  CatalogSearch,
  DetectedClient,
  FolderProfile,
  ImportItem,
  InspectEntry,
  InstructionsStatusView,
  McpPrompt,
  McpResource,
  McpTool,
  MigrateResult,
  ParsedSnippetServer,
  AllowedTool,
  PendingApproval,
  ProbeResult,
  Registry,
  SavingsSummary,
  SearchTrace,
  SkillsInventory,
  SkillOpenApp,
  RemovedSkill,
  SkillWanted,
  ToolIdentity,
  ServerEntry,
  ToolCallResult,
  WriteOutcome,
} from "./types";

/** The hand-verified popular catalog (offline, instant). */
export function popularCatalog(): Promise<CatalogEntry[]> {
  return invoke<CatalogEntry[]>("popular_catalog");
}

/** Search the catalog (your picks + curated, then the MCP Registry). */
export function searchCatalog(query: string): Promise<CatalogSearch> {
  return invoke<CatalogSearch>("search_catalog", { query });
}

/** Content revision of Activity stores, cached behind notifications where supported. */
export function getActivityRevision(): Promise<string> {
  return invoke<string>("activity_revision");
}

/** Release the cached revision and native watch when Activity hides. */
export function releaseActivityRevision(): Promise<void> {
  return invoke("release_activity_revision");
}

/** Bounded live health probe, independent of retained Activity stores. */
export function getActivityHealth(): Promise<
  Pick<AuditStats, "telemetry" | "gatewayNotes">
> {
  return invoke("activity_health");
}

/** Recent tool-call audit entries (newest first). */
export function getAuditLog(limit = 200): Promise<AuditEntry[]> {
  return invoke<AuditEntry[]>("get_audit_log", { limit });
}

/** Aggregated per-server stats (calls, error rate, latency) from the audit log. */
export function getAuditStats(): Promise<AuditStats> {
  return invoke<AuditStats>("audit_stats", {});
}

/** A tool-definition integrity event: a previously-approved tool changed
 * (rug-pull signal) or a known server added a tool. */
export interface SecurityEvent {
  ts: number;
  /** "tool_drift" (definition changed/added) or "tool_poison_flag" (injection in a definition). */
  type: string;
  /** Absent for events not tied to a specific tool (e.g. pins_load_failed). */
  server?: string;
  /** Stable profile id; empty for the HTTP union. Older events may omit it. */
  profile?: string;
  /** Profiles that reported this shared definition change. */
  profiles?: string[];
  tool?: string;
  change: string;
  changed_fields?: string[];
  new_fp?: string;
  /** Captured definition requires review in Settings before bound approval. */
  review_required?: boolean;
  /** Held by a pending pin whose new definition is not captured yet. */
  pending_capture?: boolean;
  /** Older unblocked records without a captured fingerprint, shown in history. */
  historical?: boolean;
  parameters?: { added: string[]; removed: string[]; changed: string[] };
  /** Current quarantine status; absent/null means unavailable. */
  blocked?: boolean | null;
  blocked_profiles?: string[];
  /** For tool_poison_flag: which heuristic signatures matched. */
  signatures?: string[];
  /** For tool_poison_flag: a short de-obfuscated excerpt of the matched text, so the
   * flag is verifiable instead of an opaque label. Absent when no direct phrase matched
   * (e.g. an encoded payload) or on events written before evidence was captured. */
  evidence?: string;
  /** For sync_change_refused: the full explanation shown to the user. */
  detail?: string;
  /** "high" = loud/actionable (poison, destructive-tool change, safety-annotation
   * downgrade); "warn" = a read-only/definition-content change that the app shows on
   * the actionable tier and quarantine-on-drift blocks; "info" = cosmetic churn for
   * the quiet history. Absent on events written before severity tiering; classified
   * by type on read. */
  severity?: "high" | "warn" | "info";
}

/** Current profile's most recent unresolved baseline warning, with current policy. */
export function getBaselineNotice(): Promise<{ ts: number; detail: string } | null> {
  return invoke("get_baseline_notice");
}

/** Recent tool-definition integrity events (newest first). */
export function getSecurityEvents(limit = 100): Promise<SecurityEvent[]> {
  return invoke<SecurityEvent[]>("get_security_events", { limit });
}

/** What Activity says about Safety (`integrity::activity_safety`): whether tool
 * changes ask for review (true when the registry cannot be read) and whether Safety
 * Off holds nothing. */
export interface ActivitySafety {
  toolChangeReviews: boolean;
  blocksNothing: boolean;
  /** An authoritative registry read found reviews on: Activity may say protection is active. */
  reviewsConfirmed: boolean;
}
export function getActivitySafety(): Promise<ActivitySafety> {
  return invoke<ActivitySafety>("activity_safety");
}

/** Net cl100k_base savings, exact MCP bytes, and separate historical estimates. */
export function getSavingsSummary(): Promise<SavingsSummary> {
  return invoke<SavingsSummary>("savings_summary");
}

/** A shareable diagnostics blob (version, registry summary, gateway log tail) for bug reports. */
export function gatherDiagnostics(): Promise<string> {
  return invoke<string>("gather_diagnostics");
}

/** Connect to each enabled server and report health + tool count. Only an
 * `interactive` check (a Refresh or Retry the user chose) may ask to unlock the
 * keyring; otherwise a server that keeps values in a locked one says so. */
export function probeServers(interactive = false): Promise<ProbeResult[]> {
  return invoke<ProbeResult[]>("probe_servers", { interactive });
}

/** Connect to a (possibly unsaved) server entry to verify it works before
 * saving. Typed secret values ride in on `entry.env`; nothing is persisted. */
export function testServer(
  entry: ServerEntry,
  snapshot?: EditorSnapshot,
): Promise<ProbeResult> {
  return invoke<ProbeResult>("test_server", { entry, snapshot });
}

/** Test a saved server from its saved definition, bounded by the probe timeout
 * (the GTK row menu's check). Unsaved entries use `testServer`. */
export function probeRegistered(serverId: string): Promise<ProbeResult> {
  return invoke<ProbeResult>("probe_registered", { serverId });
}

/** Result of registering an HTTP-bridge client: the updated registry plus the
 * plaintext bearer token, shown once and never returned again. */
export interface AddedHttpClient {
  registry: Registry;
  token: string;
}

/** Register an HTTP-bridge client scoped to a profile (empty = all servers).
 * Returns the one-time plaintext token to paste into the client. */
export function addHttpClient(label: string, profile?: string): Promise<AddedHttpClient> {
  return invoke<AddedHttpClient>("add_http_client", { label, profile });
}

/** Revoke a registered HTTP-bridge client by id. */
export function removeHttpClient(id: string): Promise<Registry> {
  return invoke<Registry>("remove_http_client", { id });
}

/** List the tools one server exposes (connects on demand). Server detail Tools tab. */
export function listServerTools(serverId: string): Promise<McpTool[]> {
  return invoke<McpTool[]>("list_server_tools", { serverId });
}

/**
 * Invoke one tool on a server and return its raw MCP result. With a `runId`,
 * the Run can be cancelled with {@link cancelToolCall} and reports its phases
 * through {@link onToolRunProgress}.
 */
export function callTool(
  serverId: string,
  tool: string,
  args: Record<string, unknown>,
  runId?: string,
): Promise<ToolCallResult> {
  return invoke<ToolCallResult>("call_tool", { serverId, tool, arguments: args, runId });
}

/** Cancel a Tools tab Run, including one still waiting for its server to start. */
export function cancelToolCall(runId: string): Promise<void> {
  return invoke<void>("cancel_tool_call", { runId });
}

/** A Tools tab Run's phase: the gateway is starting its server, or has started it. */
export interface ToolRunProgress {
  runId: string;
  phase: "starting" | "started";
}

/** Listen for Tools tab Run phases. Resolves to the unlisten function. */
export function onToolRunProgress(
  handler: (progress: ToolRunProgress) => void,
): Promise<() => void> {
  return listen<ToolRunProgress>("tool-run-progress", (event) => handler(event.payload));
}

/** List the resources one server advertises (connects on demand). Server > Tools. */
export function listServerResources(serverId: string): Promise<McpResource[]> {
  return invoke<McpResource[]>("list_server_resources", { serverId });
}

/** List the prompts one server advertises (connects on demand). Server > Tools. */
export function listServerPrompts(serverId: string): Promise<McpPrompt[]> {
  return invoke<McpPrompt[]>("list_server_prompts", { serverId });
}

/** Read one resource by uri; returns the raw MCP result (`{ contents }`). */
export function readResource(serverId: string, uri: string): Promise<unknown> {
  return invoke("read_resource", { serverId, uri });
}

/** Get one prompt by name with arguments; returns the raw MCP result. */
export function getPrompt(
  serverId: string,
  name: string,
  args: Record<string, unknown>,
): Promise<unknown> {
  return invoke("get_prompt", { serverId, name, arguments: args });
}

/** Enable/disable one tool on a server (gateway hides+blocks disabled tools). */
export function setToolEnabled(
  serverId: string,
  tool: string,
  enabled: boolean,
): Promise<Registry> {
  return invoke<Registry>("set_tool_enabled", { serverId, tool, enabled });
}

/** Pin/unpin a tool as a lazy-discovery prerequisite (search always surfaces it). */
export function setToolPinned(
  serverId: string,
  tool: string,
  pinned: boolean,
): Promise<Registry> {
  return invoke<Registry>("set_tool_pinned", { serverId, tool, pinned });
}

/** Tool calls currently held awaiting a human decision (the approval queue). */
export function listPendingApprovals(): Promise<PendingApproval[]> {
  return invoke<PendingApproval[]>("list_pending_approvals");
}

/** How long an approval sticks: `once` (this call only), `session` (until the app
 * restarts), or `always` (persisted, skips the prompt for this tool from now on). */
export type ApprovalScope = "once" | "session" | "always";

/** Approve or deny a held tool call by id; the parked gateway call then runs or is refused.
 * On approve, `scope` controls whether future calls to the same tool skip the prompt. */
export function decideApproval(
  id: string,
  approved: boolean,
  scope: ApprovalScope = "once",
): Promise<void> {
  return invoke<void>("decide_approval", { id, approved, scope });
}

/** Tools currently allowed to skip human approval (persistent "always" + this session). */
export function listAllowedTools(): Promise<AllowedTool[]> {
  return invoke<AllowedTool[]>("list_allowed_tools");
}

/** Revoke an allowed tool so it requires approval again. */
export function revokeAllowedTool(key: string): Promise<void> {
  return invoke<void>("revoke_allowed_tool", { key });
}

/** Set (or clear) a per-tool exposure override, keyed by `(server, original tool)`:
 * rename and/or replace the description clients see. Blank name + description clears it.
 * The call still routes to the original downstream tool. */
export function setToolOverride(
  server: string,
  tool: string,
  name: string | null,
  description: string | null,
): Promise<Registry> {
  return invoke<Registry>("set_tool_override", { server, tool, name, description });
}

/** Remove a tool's exposure override, restoring the server's own name + description. */
export function clearToolOverride(server: string, tool: string): Promise<Registry> {
  return invoke<Registry>("clear_tool_override", { server, tool });
}

/** Toggle live request/response inspection (opt-in, off by default). When on, the
 * gateway captures each tool call's args + result into a small ephemeral local ring. */
export function setLiveInspect(enabled: boolean): Promise<Registry> {
  return invoke<Registry>("set_live_inspect", { enabled });
}

/** Recent live-inspection captures (newest first): each call's args + result. Empty
 * unless live inspection has been on. */
export function getInspectLog(limit = 50): Promise<InspectEntry[]> {
  return invoke<InspectEntry[]>("get_inspect_log", { limit });
}

/** Clear the live-inspection ring so no captured args/results linger. */
export function clearInspectLog(): Promise<void> {
  return invoke<void>("clear_inspect_log");
}

/** Recent discovery searches, including exact returned UTF-8 content bytes on v2
 * traces. Older token fields are schema-only estimates. */
export function getSearchTraces(limit = 100): Promise<SearchTrace[]> {
  return invoke<SearchTrace[]>("get_search_traces", { limit });
}

/** Clear all retained local activity at once: audit log, discovery traces,
 * live-inspection captures, and the savings tally (incl. its carry-forward total).
 * Local, irreversible deletes; each log re-creates itself on the next event. */
export function clearActivityLogs(): Promise<void> {
  return invoke<void>("clear_activity_logs");
}

/** Every pinned tool's verifiable identity (alias -> server/profiles + fingerprint +
 * first-seen/last-changed) for the default access. Empty until a baseline is pinned. */
export function getToolIdentities(): Promise<ToolIdentity[]> {
  return invoke<ToolIdentity[]>("list_tool_identities");
}

/** Toggle PII pseudonymization: replace emails, cards and keys in tool results with
 * stable pseudonyms before the model sees them, re-hydrating them on the way out.
 * Rehydration is scoped to the server that produced the value, and a call carrying
 * another server's token is refused (SBS-605). Off by default. A value no detector
 * recognises passes through, so this reduces what reaches the model rather than
 * guaranteeing anything. */
export function setPiiRedaction(on: boolean): Promise<Registry> {
  return invoke<Registry>("set_pii_redaction", { on });
}

/** A tool blocked after high-risk drift or loss of the integrity baseline,
 * awaiting re-approval. */
export interface QuarantinedTool {
  record_id: string;
  server: string;
  tool: string;
  reason: string;
  ts: number;
  profile: string;
  /** Concrete annotation delta when known, e.g. `readOnlyHint: true → false` (SOU-305). */
  detail?: string | null;
  /** Definition captured with this blocked record, including schemas and annotations. */
  definition?: Record<string, unknown> | null;
  /** The list omits schemas; fetch a captured definition only when expanded. */
  has_definition?: boolean;
  prev_ro?: boolean | null;
  new_ro?: boolean | null;
  prev_dh?: boolean | null;
  new_dh?: boolean | null;
}

/** Tools currently quarantined after high-risk drift or baseline loss,
 * across profiles. */
export function listQuarantined(): Promise<QuarantinedTool[]> {
  return invoke<QuarantinedTool[]>("list_quarantined");
}

export function getQuarantineDefinition(
  profile: string,
  tool: string,
  expectedRecordId: string,
): Promise<Record<string, unknown>> {
  return invoke<Record<string, unknown>>("get_quarantine_definition", {
    profile,
    tool,
    expectedRecordId,
  });
}

/** Re-approve a quarantined tool so the gateway re-exposes it on its next rebuild. */
export function releaseQuarantine(
  profile: string,
  tool: string,
  expectedFingerprint?: string,
  expectedRecordId?: string,
): Promise<void> {
  return invoke<void>("release_quarantine", {
    profile,
    tool,
    expectedFingerprint,
    expectedRecordId,
  });
}

/** Outcome of a bulk re-approval. `skipped` names tools that stay blocked. */
export type ReleaseAllOutcome = {
  released: number;
  skipped: string[];
  changed?: string[];
};

/**
 * Re-approve every blocked tool for a profile in one pass. A lost integrity
 * baseline blocks the whole catalog at once, which is far too many to clear one
 * at a time. Tools whose captured definition could not be read stay blocked and
 * are returned in `skipped`.
 */
export function releaseAllQuarantine(
  profile: string,
  expectedRecords?: Record<string, string>,
): Promise<ReleaseAllOutcome> {
  return invoke<ReleaseAllOutcome>("release_all_quarantine", {
    profile,
    expectedRecords,
  });
}

/** Toggle global lazy discovery (meta-tools vs full catalog) for all clients. */
export function setLazyDiscovery(lazy: boolean): Promise<Registry> {
  return invoke<Registry>("set_lazy_discovery", { lazy });
}

/** Toggle server-side code mode (the toolport_run_script meta-tool) for all clients. */
export function setCodeMode(enabled: boolean): Promise<Registry> {
  return invoke<Registry>("set_code_mode", { enabled });
}

/** Override one client's discovery mode ("full" | "lazy" | "grouped" | "code-mode"), or clear it
 * (`null`) so the client inherits the global mode. Applies live via the gateway's
 * per-client resolution, no reconnect needed. */
export function setClientDiscovery(
  clientId: string,
  mode: string | null,
): Promise<Registry> {
  return invoke<Registry>("set_client_discovery", { clientId, mode });
}

export interface HttpBridgeStatus {
  running: boolean;
  port: number | null;
  url: string | null;
  token: string | null;
  /** Left on, and waiting for the keyring to unlock before it starts. */
  keyringLocked?: boolean;
}

/** Start the supervised toolport-gateway HTTP/OpenAPI server (Open WebUI etc.). */
export function startHttpBridge(port?: number): Promise<HttpBridgeStatus> {
  return invoke<HttpBridgeStatus>("start_http_bridge", { port: port ?? null });
}

/** Stop the supervised HTTP/OpenAPI server. */
export function stopHttpBridge(): Promise<HttpBridgeStatus> {
  return invoke<HttpBridgeStatus>("stop_http_bridge");
}

/** The user's Retry on an endpoint waiting for the keyring; may ask to unlock it. */
export function retryHttpBridge(): Promise<HttpBridgeStatus> {
  return invoke<HttpBridgeStatus>("retry_http_bridge");
}

/** Current HTTP/OpenAPI bridge status (reaps the child if it exited). */
export function httpBridgeStatus(): Promise<HttpBridgeStatus> {
  return invoke<HttpBridgeStatus>("http_bridge_status");
}

/**
 * An application that keeps relaunching an obsolete gateway, so only restarting
 * that application delivers the new gateway code (SOU-435).
 */
export type ClientNeedingRestart = {
  /** Application basename, e.g. `claude.exe`. */
  client: string;
  /** Its pid. The entry disappears once that process is gone. */
  clientPid: number;
  /** The obsolete gateway image it relaunched. */
  gateway: string;
};

/** What a reaper run did, and what the user still has to do about it. */
export type ReapOutcome = {
  /** Human-readable labels of processes that were stopped. */
  killed: string[];
  /** Matched but could not be stopped. Distinct from "nothing was stale". */
  failed: string[];
  /** Apps needing a manual restart, accumulated across passes this session. */
  needsRestart: ClientNeedingRestart[];
};

/**
 * Stop obsolete Toolport gateway processes (older versions / stale paths).
 * Keeps the current resolved binary and the supervised HTTP bridge when they
 * match.
 *
 * Reaping alone does not always deliver new gateway code: a client caches its
 * spawn command at its own startup, so one pinned to a path an upgrade never
 * rewrites relaunches the same obsolete binary. Those apps come back in
 * `needsRestart`, which is why this returns an outcome rather than a killed list.
 */
export function stopStaleGateways(): Promise<ReapOutcome> {
  return invoke<ReapOutcome>("stop_stale_gateways");
}

/**
 * Apps needing a restart, without running a reaper pass.
 *
 * Read from stored state rather than recomputed: the advice is only visible in a
 * pre-kill process table, so asking after a reap would always come back emptier
 * than the truth.
 */
export function clientsNeedingRestart(): Promise<ClientNeedingRestart[]> {
  return invoke<ClientNeedingRestart[]>("clients_needing_restart");
}

/**
 * Result of {@link teamConnect} / {@link teamJoinPoll}. `status` is:
 * - `connected` — joined; `registry` is the fresh merged state.
 * - `pending` — the link requires admin approval; poll `requestToken` via {@link teamJoinPoll}.
 * - `denied` — an admin declined the request.
 * - `unknown` — the request expired or is invalid; start over.
 */
export interface TeamConnectResult {
  status: "connected" | "pending" | "denied" | "unknown";
  registry?: Registry;
  requestToken?: string;
}

/** Join a Toolport Teams server with an invite or join-link code; merges the team's servers in. */
export function teamAccountLink(): Promise<string> {
  return invoke<string>("team_account_link");
}

export function teamConnect(
  serverUrl: string,
  inviteCode: string,
  memberName?: string,
): Promise<TeamConnectResult> {
  return invoke<TeamConnectResult>("team_connect", {
    serverUrl,
    inviteCode,
    memberName: memberName ?? null,
  });
}

/**
 * Poll a pending, approval-gated join. Call on an interval after {@link teamConnect} returns
 * `status: "pending"`, passing back the `requestToken` and the same `memberName`. Resolves to
 * `connected` once an admin approves, or `pending` / `denied` / `unknown`.
 */
export function teamJoinPoll(
  serverUrl: string,
  requestToken: string,
  memberName?: string,
): Promise<TeamConnectResult> {
  return invoke<TeamConnectResult>("team_join_poll", {
    serverUrl,
    requestToken,
    memberName: memberName ?? null,
  });
}

/** Pull the latest team config and re-merge it (no-op if unchanged). */
/** Pair this machine again with its own sync account after its sign-in went missing. */
export function reconnectSync(): Promise<void> {
  return invoke<void>("reconnect_sync");
}

export function teamSync(): Promise<Registry> {
  return invoke<Registry>("team_sync");
}

/**
 * Long-polling sync: parks on the server for up to `waitSecs` and returns the instant the
 * team config view changes (or the wait elapses), so a dashboard policy edit enforces in
 * ~1s. Drive it in a loop; it returns like {@link teamSync}.
 */
export function teamSyncWait(waitSecs: number): Promise<Registry> {
  return invoke<Registry>("team_sync_wait", { waitSecs });
}

/**
 * Whether the main window is currently shown (vs hidden to the tray). Used to seed the
 * team-sync loop's visibility gate on mount, for the case where the app launched straight to
 * the tray; live changes arrive via the `team-window-visible` event. Defaults to visible on
 * any error so sync never wedges off.
 */
export function mainWindowVisible(): Promise<boolean> {
  return invoke<boolean>("main_window_visible");
}

/**
 * The member-facing Team Instructions status on this machine: the org content, its version, and
 * each installed client's on-disk state. `null` when the team has no active instructions.
 */
export function teamInstructionsStatus(): Promise<InstructionsStatusView | null> {
  return invoke<InstructionsStatusView | null>("team_instructions_status");
}

export interface TeamDisconnected {
  registry: Registry;
  /** The team is gone, but its keychain token could not be removed. */
  warning: string | null;
}

/** Leave the team: remove its merged servers and clear the saved token. */
export function teamDisconnect(): Promise<TeamDisconnected> {
  return invoke<TeamDisconnected>("team_disconnect");
}

export interface ShareDefinitionPreview {
  id: string;
  name: string;
  change: "Added" | "Changed";
  transport: string;
  fields: { label: string; value: string }[];
}

/** What sharing does, or did, to one selected server in the local access context. */
export interface LocalHandoff {
  id: string;
  name: string;
  outcome: "switched" | "kept" | "notEnabled" | "attention";
  message: string;
}

/** How one selected personal server relates to the Team. Sentences come from the
 * backend so the GTK and React previews say the same thing. */
export interface ShareSelectionPreview {
  id: string;
  name: string;
  teamChange: "New" | "Update" | "Already shared";
  teamDetail: string;
  notes: string[];
  local: LocalHandoff;
}

export interface TeamPushPreview {
  baseVersion: number;
  localFingerprint: string;
  added: string[];
  changed: string[];
  removed: string[];
  definitions: ShareDefinitionPreview[];
  selections: ShareSelectionPreview[];
}

/** Admin: compare the local server export with the team's current shared server list. */
export function teamPushPreview(selectedIds?: string[]): Promise<TeamPushPreview> {
  return invoke<TeamPushPreview>("team_push_preview", { selectedIds });
}

export interface TeamPublishResult {
  version: number;
  /** False when every selection was already shared unchanged and nothing was uploaded. */
  published: boolean;
  localSetupError: string | null;
  handoffs: LocalHandoff[];
  /** The notice text, identical to the GTK shell's. */
  summary: string;
}

/** Publish, then finish the confirmed publisher handoff locally. */
export function teamPush(
  preview: TeamPushPreview,
  selectedIds?: string[],
): Promise<TeamPublishResult> {
  return invoke<TeamPublishResult>("team_push", {
    baseVersion: preview.baseVersion,
    localFingerprint: preview.localFingerprint,
    selectedIds,
  });
}

/** A Teams connection link's browser-approval state, from the `team-pair` event. */
export interface TeamPairEvent {
  state: "pending" | "connected" | "cancelled" | "failed";
  check: string | null;
  message: string | null;
}

/** The approval prompt still waiting, for a view that mounted after the event. */
export function teamPairState(): Promise<TeamPairEvent | null> {
  return invoke<TeamPairEvent | null>("team_pair_state");
}

/** Stop waiting for browser approval of a Teams connection. */
export function teamPairCancel(): Promise<void> {
  return invoke<void>("team_pair_cancel");
}

/** Forget a disconnected manually added location while retaining its files. */
export function removeClientLocation(clientId: string): Promise<void> {
  return invoke("remove_client_location", { clientId });
}

/** Probe clients; inspection also adopts newly discovered locations. */
export function detectClients(inspectConfigs = true): Promise<DetectedClient[]> {
  return invoke<DetectedClient[]>("detect_clients", { inspectConfigs });
}

export interface ClientLocationType {
  id: string;
  name: string;
  configFile: string;
}

export function getClientLocationTypes(): Promise<ClientLocationType[]> {
  return invoke<ClientLocationType[]>("client_location_types");
}

export function addClientLocation(clientType: string, folder: string): Promise<string> {
  return invoke<string>("add_client_location", { clientType, folder });
}

/** Install the Toolport gateway into a client's config, optionally scoped to a
 * profile (by name). Omit profile to expose all enabled servers.
 * Pass `force: true` after the user confirms overwriting a custom entry (SOU-406).
 */
export function installGateway(
  clientId: string,
  profile?: string,
  force?: boolean,
): Promise<WriteOutcome> {
  return invoke<WriteOutcome>("install_gateway", {
    clientId,
    profile: profile ?? null,
    force: force ?? false,
  });
}

export interface ClientRecovery {
  id: string;
  clientId: string;
  clientName: string;
  path: string;
  backupPath: string;
  missing: { server: string; key: string }[];
  dismissed: boolean;
  message: string;
  description: string;
  valueLines: string[];
  discardValues: string[];
  error: string | null;
  canDiscard: boolean;
  /** The recovery file itself cannot be read; Discard deletes only that file. */
  canDiscardFile?: boolean;
  /** False while a started Discard must be finished; restoration is refused then. */
  canRetry: boolean;
  /** A confirmed Discard already started; only "Finish discarding" is offered. */
  discardStarted: boolean;
  /** Backend label for the Discard action ("Discard these saved values" or "Finish discarding"). */
  discardAction: string;
  cleanup: boolean;
  instructions: string;
  retention: string;
  details: string;
}

/** Exact inventory the user confirms. The manifest token is compared before deletion. */
export interface DiscardConfirmation {
  manifest: string;
  heading: string;
  description: string;
  /** One bounded list: "Value: …" and "Backup file: …" lines. */
  lines: string[];
  location: string;
  actionLabel: string;
}

/** Read-only inventory after an error row's Retry, classified by the backend. */
export interface RecoveryListingUpdate {
  rows: ClientRecovery[];
  /** Row whose Retry receives focus (the same error, or its replacement). */
  focusId: string | null;
  /** Neutral result only when the old record is truly gone with no related error. */
  message: string | null;
}

export function listClientRecoveries(): Promise<ClientRecovery[]> {
  return invoke<ClientRecovery[]>("list_client_recoveries");
}

export interface RecoveryAttempt {
  id: string;
  clientId: string;
  clientName: string;
  restored: number;
  accounted: number;
  remaining: number;
  message: string;
  pending: ClientRecovery | null;
  /** Client configs waiting for the keyring were refreshed during this Retry. */
  refreshed: boolean;
}
export function retryClientRecovery(id: string): Promise<RecoveryAttempt> {
  return invoke<RecoveryAttempt>("retry_client_recovery", { id });
}
/** Lazy: reads recovery files only, never the credential store. */
export function prepareClientRecoveryDiscard(id: string): Promise<DiscardConfirmation> {
  return invoke<DiscardConfirmation>("prepare_client_recovery_discard", { id });
}
/** Deletes only the confirmed manifest; resolves with the shared success message. */
export function discardClientRecovery(id: string, manifest: string): Promise<string> {
  return invoke<string>("discard_client_recovery", { id, manifest });
}
export function refreshClientRecoveryNotice(
  previousId: string,
  clientId: string,
  backupPath: string,
): Promise<RecoveryListingUpdate> {
  return invoke<RecoveryListingUpdate>("refresh_client_recovery_notice", {
    previousId,
    clientId,
    backupPath,
  });
}
/** Explicit Scan: noninteractive credential checks, status metadata only. */
export function refreshClientRecoveryStatus(): Promise<void> {
  return invoke<void>("refresh_client_recovery_status");
}

export function dismissClientRecovery(id: string, dismissed: boolean): Promise<void> {
  return invoke<void>("dismiss_client_recovery", { id, dismissed });
}

/** Remove the Toolport gateway from a client's config. */
export function uninstallGateway(clientId: string): Promise<WriteOutcome> {
  return invoke<WriteOutcome>("uninstall_gateway", { clientId });
}

/** Import a client's servers into Toolport, then leave the client with only the
 * Toolport gateway (optionally scoped to a profile). Backs up the config first.
 * Pass `force: true` after the user confirms overwriting a custom entry (SOU-406).
 */
export function migrateClient(
  clientId: string,
  profile?: string,
  force?: boolean,
  selected: string[] = [],
  revision = "",
  secretChoices?: Record<string, Record<string, boolean>>,
  credentialInputs?: Record<string, Record<string, string>>,
  quiet = false,
): Promise<MigrateResult> {
  return invoke<MigrateResult>("migrate_client", {
    clientId,
    selected,
    revision,
    secretChoices,
    credentialInputs,
    profile: profile ?? null,
    force: force ?? false,
    quiet,
  });
}

/** Store a secret env value in the OS keychain. */
export function setSecret(
  serverId: string,
  key: string,
  value: string,
): Promise<Registry> {
  return invoke<Registry>("set_secret", { serverId, key, value });
}

/** Vault an argument input without exposing it as an environment variable. */
export function setLaunchSecret(
  serverId: string,
  key: string,
  value: string,
): Promise<Registry> {
  return invoke<Registry>("set_launch_secret", { serverId, key, value });
}

export function setLaunchInputValue(
  serverId: string,
  key: string,
  value: string | null,
): Promise<Registry> {
  return invoke<Registry>("set_launch_input_value", { serverId, key, value });
}

/** Remove a secret from the keychain and the server entry. */
export function deleteSecret(serverId: string, key: string): Promise<Registry> {
  return invoke<Registry>("delete_secret", { serverId, key });
}

/** For each env key, whether a value is currently vaulted. */
export function secretStatus(
  serverId: string,
  keys: string[],
): Promise<[string, boolean][]> {
  return invoke<[string, boolean][]>("secret_status", { serverId, keys });
}

/** Store a bearer token for a remote (http) server. */
export function setAuthToken(serverId: string, token: string): Promise<void> {
  return invoke<void>("set_auth_token", { serverId, token });
}

export function clearAuthToken(serverId: string): Promise<void> {
  return invoke<void>("clear_auth_token", { serverId });
}

export function hasAuthToken(serverId: string): Promise<boolean> {
  return invoke<boolean>("has_auth_token", { serverId });
}

/** Allocate an attempt id before dispatching work so a queued sign-in can be cancelled. */
export function startOauthAttempt(): Promise<string> {
  return invoke<string>("start_oauth_attempt");
}

/** Cancel and release ownership. False means this attempt already finished. */
export function cancelOauthAttempt(attemptId: string): Promise<boolean> {
  return invoke<boolean>("cancel_oauth_attempt", { attemptId });
}

/** Run the browser flow for this attempt and vault the resulting credentials. */
export function authenticateOauth(
  serverId: string,
  url: string,
  attemptId: string,
): Promise<void> {
  return invoke<void>("authenticate_oauth", { serverId, url, attemptId });
}

/** Configure the headless OAuth client-credentials flow for an http server.
 *
 * The secret goes straight to the OS keychain; only the client id, auth method
 * and scopes are written to the registry. Pass an empty `clientSecret` to keep
 * the stored one, so editing scopes does not require re-entering it. */
export function setClientCredentials(
  serverId: string,
  clientId: string,
  clientSecret: string,
  tokenEndpointAuthMethod: string | null,
  scope: string | null,
): Promise<Registry> {
  return invoke<Registry>("set_client_credentials", {
    serverId,
    clientId,
    clientSecret,
    tokenEndpointAuthMethod,
    scope,
  });
}

/** Remove client-credentials auth: vaulted secret, minted token, and config. */
export function clearClientCredentials(serverId: string): Promise<Registry> {
  return invoke<Registry>("clear_client_credentials", { serverId });
}

/** Whether a client secret is vaulted, so the UI can show "configured" without
 * ever reading the value back. */
export function hasClientSecret(serverId: string): Promise<boolean> {
  return invoke<boolean>("has_client_secret", { serverId });
}

/** Detect what a remote server needs to connect (none/oauth/token) + guidance. */
export function probeAuth(url: string): Promise<AuthInfo> {
  return invoke<AuthInfo>("probe_auth", { url });
}

/** Open Toolport's data directory (registry, logs, audit) in the OS file manager. */
export function openDataDir(): Promise<void> {
  return invoke<void>("open_data_dir");
}

/** Open the gateway log (or the data directory before the first gateway run). */
export function openGatewayLog(): Promise<void> {
  return invoke<void>("open_gateway_log");
}

/** Serialize the user's servers into a shareable setup (no secret values),
 * optionally labelled with a name + description. */
export function exportConfig(
  name: string | undefined,
  description: string | undefined,
  // Required snapshot. `[]` means share nothing; never omit this or default it
  // to empty, or a caller would silently export zero servers.
  serverIds: string[],
): Promise<string> {
  return invoke<string>("export_config", {
    name: name ?? null,
    description: description ?? null,
    serverIds,
  });
}

/** Write the shareable setup to a file on disk (path from a save dialog). */
export function exportConfigToPath(
  path: string,
  name: string | undefined,
  description: string | undefined,
  serverIds: string[],
): Promise<void> {
  return invoke<void>("export_config_to_path", {
    path,
    name: name ?? null,
    description: description ?? null,
    serverIds,
  });
}

/** Export the audit/activity log to a file (path from a save dialog). */
export function exportAuditToPath(path: string, format: "csv" | "json"): Promise<void> {
  return invoke<void>("export_audit_to_path", { path, format });
}

/** Turn a shareable setup (from exportConfig) into a toolport.app/s/<id> link. */
export function shareStack(setupJson: string): Promise<string> {
  return invoke<string>("share_stack", { setupJson });
}

/** Fetch a shared setup's JSON by id (resolving a toolport://import?s=<id> link). */
export function fetchSharedSetup(id: string): Promise<string> {
  return invoke<string>("fetch_shared_setup", { id });
}

/** Claim a share id captured from a deep link before the UI was listening. */
export function takePendingShared(): Promise<string | null> {
  return invoke<string | null>("take_pending_shared");
}

/** Claim a tray approvals request captured before the frontend was listening. */
export function takePendingTrayApprovals(): Promise<boolean> {
  return invoke<boolean>("take_pending_tray_approvals");
}

/** Import a shared setup, adding servers not already present. `selected` limits it
 * to the reviewed server names the user kept checked. */
export function importConfig(json: string, selected?: string[]): Promise<Registry> {
  return invoke<Registry>("import_config", { json, selected });
}

/** Read a shared-setup file from disk (path from an open dialog), size-capped. */
export function readSetupFile(path: string): Promise<string> {
  return invoke<string>("read_setup_file", { path });
}

/** Parse a shared setup and report what it would add, without importing. */
export function previewImport(json: string): Promise<ImportItem[]> {
  return invoke<ImportItem[]>("preview_import", { json });
}

/** Enable or disable every server in a profile at once. */
export function setAllEnabled(profileId: string, enabled: boolean): Promise<Registry> {
  return invoke<Registry>("set_all_enabled", { profileId, enabled });
}

/** Load Toolport's registry (servers + profiles). */
export function getRegistry(): Promise<Registry> {
  return invoke<Registry>("get_registry");
}

/** One-time notice after the registry was recovered from `.bak` on launch. */
export interface RegistryRecoveryNotice {
  recoveredAtMs: number;
  reason: string;
  quarantinePath?: string | null;
}

export function takeRegistryRecoveryNotice(): Promise<RegistryRecoveryNotice | null> {
  return invoke<RegistryRecoveryNotice | null>("take_registry_recovery_notice");
}

/** Pull reviewed servers from every detected client into the registry. */
export function importServers(
  selected?: string[],
  secretChoices?: Record<string, Record<string, boolean>>,
  credentialInputs?: Record<string, Record<string, string>>,
): Promise<Registry> {
  return invoke<Registry>("import_servers", {
    selected,
    secretChoices,
    credentialInputs,
  });
}

/** Preview every detected-client server the bulk import would add. */
export function previewImportServers(clientId?: string): Promise<ImportItem[]> {
  return clientId
    ? invoke<ImportItem[]>("preview_import_servers", { clientId })
    : invoke<ImportItem[]>("preview_import_servers");
}

/** Parse a pasted config snippet (JSON/TOML/YAML/CLI), auto-detecting format. */
export function parseServerSnippet(text: string): Promise<ParsedSnippetServer[]> {
  return invoke<ParsedSnippetServer[]>("parse_server_snippet", { text });
}

export function addServer(entry: ServerEntry): Promise<Registry> {
  return invoke<Registry>("add_server", { entry });
}

/**
 * Add a server from the Add server dialog in one step: its values (secret ones
 * included), references and launch inputs are saved together or not at all.
 * `declaredWithoutValue` lists the keys saved without a value; the server stays
 * off until they have one.
 */
export function addServerWithRows(
  entry: ServerEntry,
): Promise<{ registry: Registry; declaredWithoutValue: string[] }> {
  return invoke("add_server_with_rows", { entry });
}

/** Add a catalog entry as a registry server (the user vaults any keys after). */
export function addCatalogServer(entry: CatalogEntry): Promise<Registry> {
  const server: ServerEntry = {
    id: "",
    name: entry.name,
    transport: entry.transport,
    command: entry.command,
    args: entry.args,
    launch: entry.launch,
    env: entry.envKeys.map((key) => ({ key, value: null, secret: true })),
    url: entry.url,
    source: `catalog:${entry.source}`,
  };
  return addServer(server);
}

export function updateServer(
  entry: ServerEntry,
  snapshot: EditorSnapshot,
): Promise<Registry> {
  return invoke<Registry>("update_server", { entry, snapshot });
}

export function removeServer(id: string): Promise<Registry> {
  return invoke<Registry>("remove_server", { id });
}

/// `reviewed` asserts the member saw the Teams review dialog for the definition
/// being enabled. The backend refuses to enable a team server that needs review
/// without it, so pass it ONLY from that dialog's confirm handler.
export function setServerEnabled(
  profileId: string,
  serverId: string,
  enabled: boolean,
  reviewed = false,
  reviewedDefinition?: ServerEntry,
): Promise<Registry> {
  return invoke<Registry>("set_server_enabled", {
    profileId,
    serverId,
    enabled,
    reviewed,
    ...(reviewedDefinition ? { reviewedDefinition } : {}),
  });
}

export function createProfile(name: string): Promise<Registry> {
  return invoke<Registry>("create_profile", { name });
}

export function deleteProfile(id: string): Promise<Registry> {
  return invoke<Registry>("delete_profile", { id });
}

export function setDefaultAccess(profile: string | null): Promise<Registry> {
  return invoke<Registry>("set_default_access", { profile });
}

export function setAccessServer(
  profileId: string,
  serverId: string,
  included: boolean,
): Promise<Registry> {
  return invoke<Registry>("set_access_server", { profileId, serverId, included });
}

export function dismissAccessUpgradeNotice(): Promise<Registry> {
  return invoke<Registry>("dismiss_access_upgrade_notice");
}

export function dismissRemovedFeaturesNotice(): Promise<Registry> {
  return invoke<Registry>("dismiss_removed_features_notice");
}

/** Open the folder where the 2.0 upgrade saved settings for removed features. */
export function openExportsDir(): Promise<void> {
  return invoke<void>("open_exports_dir");
}

/** Set (or clear with `null`) a profile's tool-granular scope for one server (SOU-189):
 * the only original tool names that profile exposes on that server. `null`/empty = all. */
export function setProfileServerTools(
  profileId: string,
  serverId: string,
  tools: string[] | null,
): Promise<Registry> {
  return invoke<Registry>("set_profile_server_tools", {
    profileId,
    serverId,
    tools,
  });
}

/** Replace the folder -> profile auto-routing mappings (SOU-188). */
export function setFolderProfiles(mappings: FolderProfile[]): Promise<Registry> {
  return invoke<Registry>("set_folder_profiles", { mappings });
}

/** OS launch-at-login. Linux AppImage sessions write `$APPIMAGE`, not the FUSE mount. */
export function isAutostartEnabled(): Promise<boolean> {
  return invoke<boolean>("is_launch_at_login_enabled");
}

export function enableAutostart(): Promise<void> {
  return invoke<void>("enable_launch_at_login");
}

export function disableAutostart(): Promise<void> {
  return invoke<void>("disable_launch_at_login");
}

/** Explicitly use an identical managed definition in the local access context. */
export function teamUseManaged(serverId: string): Promise<Registry> {
  return invoke<Registry>("team_use_managed", { serverId });
}

export function setSafetyLevel(level: "off" | "ask" | "strict"): Promise<Registry> {
  return invoke<Registry>("set_safety_level", { level });
}

export interface DisconnectResult {
  warnings?: string[];
  clientId: string;
  path: string;
  dryRun: boolean;
  error: string | null;
}

export function disconnectAllClients(): Promise<DisconnectResult[]> {
  return invoke("disconnect_all_clients");
}

/** `quiet`: a Connect all step after the keyring stayed locked; nothing in it can ask to
 * unlock the keyring (the backend's `connect_step`). */
export function previewClientSetup(
  clientId: string,
  quiet = false,
  profile?: string,
): Promise<import("@/lib/types").ClientSetupReview> {
  return invoke("preview_client_setup", { clientId, quiet, profile });
}

/** Whether a failed Connect all step left the keyring locked. Never asks to unlock. */
export function keyringLockedAfter(error: string): Promise<boolean> {
  return invoke("keyring_locked_after", { error });
}

/** The client settings a connect or reset adds to Toolport's entry, as TOML lines. */
export function previewGatewaySettings(clientId: string): Promise<string[]> {
  return invoke("preview_gateway_settings", { clientId });
}

export function addSnippetServers(
  text: string,
  selected: string[],
  secretChoices?: Record<string, Record<string, boolean>>,
  credentialInputs?: Record<string, Record<string, string>>,
): Promise<{
  registry: Registry;
  servers: { name: string; status: string; missing: string[] }[];
}> {
  return invoke("add_snippet_servers", {
    text,
    selected,
    secretChoices,
    credentialInputs,
  });
}

/** Recent privacy-safe session summaries, capped by the backend. */
/** A token that changes when T3 Code's settings change; null when there are none. */
export function t3CodeRevision(): Promise<string | null> {
  return invoke<string | null>("t3_code_revision");
}

/** T3 Code instances Toolport cannot connect, with why, for the T3 Code card. */
export function t3CodeOtherInstances(): Promise<import("@/lib/types").T3CodeOther[]> {
  return invoke("t3_code_other_instances");
}

export function getClientSessions(): Promise<ClientActivity[]> {
  const sinceMs = new Date().setHours(0, 0, 0, 0);
  return invoke<ClientActivity[]>("get_client_sessions", { sinceMs });
}
export function setSecretReference(
  serverId: string,
  key: string,
  reference: string,
): Promise<Registry> {
  return invoke<Registry>("set_secret_reference", { serverId, key, reference });
}
export function testSecretReference(serverId: string, reference: string): Promise<void> {
  return invoke<void>("test_secret_reference", { serverId, reference });
}

export interface TeamSyncStatus {
  state: "synced" | "offline" | "error" | "not_checked";
  lastSuccessMs: number | null;
  checkedAtMs?: number;
}

export function teamSyncStatus(): Promise<TeamSyncStatus> {
  return invoke<TeamSyncStatus>("team_sync_status");
}

export interface DataRemovalPlan {
  dataDir: string;
  resources: string[];
  reportPath: string;
}
export function dataRemovalPlan(): Promise<DataRemovalPlan> {
  return invoke("data_removal_plan");
}
export function removeToolportData(reportPath: string): Promise<void> {
  return invoke("remove_toolport_data", { reportPath, confirmed: true });
}

/** Per-machine UI preference, deliberately separate from synced registry data. */
export function getUiLanguage(): Promise<string> {
  return invoke<string>("get_ui_language");
}

export function getUiLanguageSuggestion(): Promise<boolean> {
  return invoke<boolean>("get_ui_language_suggestion");
}

export function setUiLanguage(language: string): Promise<void> {
  return invoke<void>("set_ui_language", { language });
}

/** Skills and rules each installed client loads, with effective on/off state. Read-only. */
export function skillsInventory(project: string | null): Promise<SkillsInventory> {
  return invoke<SkillsInventory>("skills_inventory", { project });
}

/** Change one skill in one client through that client's own setting. Returns a fresh scan. */
export function setSkillState(
  agent: string,
  key: string,
  state: SkillWanted,
  project: string | null,
): Promise<SkillsInventory> {
  return invoke<SkillsInventory>("set_skill_state", { agent, key, state, project });
}

/** Apply the automatic fix for one "Needs a look" item. Returns a fresh scan. */
export function fixSkillIssue(
  issue: string,
  fingerprint: string,
  project: string | null,
): Promise<SkillsInventory> {
  return invoke<SkillsInventory>("fix_skill_issue", { issue, fingerprint, project });
}

/** Open a skill or rules file, or reveal its folder. Only inventory paths are accepted. */
export function openSkillPath(
  path: string,
  reveal: boolean,
  project: string | null,
): Promise<void> {
  return invoke("open_skill_path", { path, reveal, project });
}

/** Open a skill or rules file in `app` and keep using that app for these files. */
export function openSkillPathWith(
  path: string,
  app: string,
  project: string | null,
): Promise<void> {
  return invoke("open_skill_path_with", { path, app, project });
}

/** Apps that can open a file like `path`, default first. */
export function skillOpenApps(path: string): Promise<SkillOpenApp[]> {
  return invoke<SkillOpenApp[]>("skill_open_apps", { path });
}

/** Move a skill to the trash and remove the links that reach it. */
export function removeSkill(key: string, project: string | null): Promise<RemovedSkill> {
  return invoke<RemovedSkill>("remove_skill", { key, project });
}

/** Hide a "Needs a look" item until it changes, or show it again. Returns a fresh scan. */
export function dismissSkillIssue(
  fingerprint: string,
  dismissed: boolean,
  project: string | null,
): Promise<SkillsInventory> {
  return invoke<SkillsInventory>("dismiss_skill_issue", {
    fingerprint,
    dismissed,
    project,
  });
}
