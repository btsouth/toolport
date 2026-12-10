import { msg, Trans, translate, useI18n, type SourceMessage } from "@/lib/i18n";
import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from "react";
import { listen } from "@tauri-apps/api/event";
import { Check, Globe, Loader2, ShieldAlert, Trash2, X } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { decideApproval, listPendingApprovals, type ApprovalScope } from "@/lib/api";
import type { PendingApproval } from "@/lib/types";
import { openExternal } from "@/lib/openUrl";
import {
  trustedClientName,
  shortenClientLabel,
  clientIdentityTooltip,
} from "@/lib/clientIdentity";
import { toastError } from "@/lib/toast";
import { hostedClientName, hostThreadChip } from "@/lib/hostAttribution";
import { HostThreadChip } from "@/components/HostThreadChip";
import { useWindowVisible } from "@/lib/windowVisible";

/** Fail-closed window (must match approval::DEFAULT_TIMEOUT_SECS on the gateway). A
 * pending call that isn't decided within this is auto-denied, so we show a countdown. */
const TIMEOUT_MS = 120_000;

/** Backstop poll while the window is on screen. The `approval-pending` and
 * `approval-resolved` events refresh at once, so this only covers a missed event. */
export const APPROVALS_POLL_MS = 12_000;

type Reason = PendingApproval["reason"];

/** The remember choices under an approval. "once" asks again next time. */
const SCOPES: { scope: ApprovalScope; label: SourceMessage }[] = [
  { scope: "once", label: msg("Ask every time") },
  { scope: "session", label: msg("Allow for this session") },
  { scope: "always", label: msg("Always allow this tool") },
];

/** How each gate reason presents: label, badge tone, and an icon. */
const REASON: Record<
  Reason,
  { label: SourceMessage; className: string; Icon: typeof Trash2 }
> = {
  destructive: {
    label: msg("Destructive"),
    className: "bg-destructive/10 text-destructive",
    Icon: Trash2,
  },
  untrusted_source: {
    label: msg("Untrusted source"),
    className: "bg-warning/15 text-warning",
    Icon: Globe,
  },
  destructive_and_untrusted: {
    label: msg("Destructive · untrusted"),
    className: "bg-destructive/10 text-destructive",
    Icon: Trash2,
  },
  pii_cross_server: {
    label: msg("Releases private data"),
    className: "bg-destructive/10 text-destructive",
    Icon: ShieldAlert,
  },
};

/**
 * The human-in-the-loop queue: tool calls and URL elicitations the gateway is holding
 * until you act. The call BLOCKS on your decision, so this is mounted globally
 * (actionable from any view) and renders nothing when the queue is empty. It polls as a
 * safety net and refreshes immediately on the gateway's `approval-pending` /
 * `approval-resolved` events.
 */
export function PendingApprovals({
  onCountChange,
}: { onCountChange?: (count: number) => void } = {}) {
  const { t } = useI18n();
  const [pending, setPending] = useState<PendingApproval[]>([]);
  // Ids with a decision in flight: shown dimmed + disabled, removed authoritatively by the
  // resolved event / poll (NOT optimistically), so a poll landing before the backend
  // reflects the decision can't flicker the row back looking un-decided.
  const [resolving, setResolving] = useState<Set<string>>(new Set());
  // How long to remember each approval. Choosing only records the scope; Approve
  // still has to be pressed, so changing it can never approve a call by itself.
  const [scopes, setScopes] = useState<Record<string, ApprovalScope>>({});
  // Fallback only: first-sighting time per id, used to drive the countdown if a pending
  // entry ever lacks the broker's authoritative deadlineMs (older backend / transient).
  const seenAt = useRef<Map<string, number>>(new Map());
  const [now, setNow] = useState(() => Date.now());
  const dialogRef = useRef<HTMLDivElement>(null);
  const prevCount = useRef(0);
  // Monotonic request id: the interval poll, both event listeners, and a decision's error
  // path can all start a refresh, so an older response can land last and momentarily
  // resurrect a resolved row (or hide a new one). Order applied responses rather than
  // outstanding requests so a slow IPC call is not starved by every newer poll.
  const reqId = useRef(0);
  const appliedId = useRef(0);
  // The last applied queue, serialized, so an idle poll returning the same queue does
  // not re-render every row.
  const appliedList = useRef("[]");
  const visible = useWindowVisible();

  const refresh = useCallback(async () => {
    const id = ++reqId.current;
    try {
      const list = await listPendingApprovals();
      // A response older than the last applied list must not write.
      if (id <= appliedId.current) return;
      appliedId.current = id;
      const serialized = JSON.stringify(list);
      if (serialized !== appliedList.current) {
        appliedList.current = serialized;
        setPending(list);
      }
      // Prune resolving ids the backend has confirmed gone (authoritative removal).
      setResolving((s) => {
        const ids = new Set(list.map((p) => p.id));
        const next = new Set([...s].filter((id) => ids.has(id)));
        return next.size === s.size ? s : next;
      });
    } catch {
      // Broker not up yet / transient — keep the current list rather than flashing empty.
    }
  }, []);

  // The gateway's events refresh at once whether or not the window is on screen.
  useEffect(() => {
    const unlisten = Promise.all([
      listen("approval-pending", () => void refresh()),
      listen("approval-resolved", () => void refresh()),
    ]);
    return () => {
      void unlisten.then((fns) => fns.forEach((f) => f()));
    };
  }, [refresh]);

  // Read the queue whenever the window comes on screen (launch, tray reveal, focus),
  // then keep a slow backstop poll only while it stays there.
  useEffect(() => {
    if (!visible) return;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- Read the broker queue when the window is shown.
    void refresh();
    const poll = setInterval(() => void refresh(), APPROVALS_POLL_MS);
    return () => clearInterval(poll);
  }, [refresh, visible]);

  useEffect(() => {
    onCountChange?.(pending.length);
  }, [pending.length, onCountChange]);

  // Tick once a second while anything is pending, to drive the countdown.
  useEffect(() => {
    if (pending.length === 0) return;
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [pending.length]);

  // Record first-sighting for new ids; drop entries that are gone.
  useEffect(() => {
    const ids = new Set(pending.map((p) => p.id));
    const t = Date.now();
    for (const p of pending) if (!seenAt.current.has(p.id)) seenAt.current.set(p.id, t);
    for (const id of seenAt.current.keys()) if (!ids.has(id)) seenAt.current.delete(id);
  }, [pending]);

  const decide = async (id: string, approved: boolean, scope: ApprovalScope = "once") => {
    setResolving((s) => new Set(s).add(id));
    try {
      await decideApproval(id, approved, scope);
      // Read the authoritative queue after the acknowledgement as well as on
      // events. A delayed or missed event must not leave the decision onscreen.
      await refresh();
    } catch (e) {
      toastError(
        translate("Couldn't record your decision: {value1}", { value1: String(e) }),
      );
      setResolving((s) => {
        const n = new Set(s);
        n.delete(id);
        return n;
      });
      void refresh();
    }
  };

  // When the queue first appears, move focus into the dialog so keyboard / screen-reader
  // users are taken to the (fail-closed, time-boxed) decision instead of silently missing it.
  useEffect(() => {
    if (prevCount.current === 0 && pending.length > 0) dialogRef.current?.focus();
    prevCount.current = pending.length;
  }, [pending.length]);

  if (pending.length === 0) return null;

  // The broker has already denied a call whose deadline passed, and refuses a late
  // decision with an error. The row stays until the next poll removes it, so its
  // controls are off for that moment instead of offering a choice that cannot land.
  const deadlineOf = (a: PendingApproval) =>
    a.deadlineMs ?? (seenAt.current.get(a.id) ?? now) + TIMEOUT_MS;
  const isExpired = (a: PendingApproval) => deadlineOf(a) <= now;

  // Escape denies the oldest still-pending item — a fail-safe keyboard shortcut (deny is
  // the safe direction; the agent just retries).
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "Escape") {
      const first = pending.find((p) => !resolving.has(p.id) && !isExpired(p));
      if (first) void decide(first.id, false);
    }
  };

  return (
    <div className="pointer-events-none fixed inset-x-0 top-0 z-50 flex justify-center px-4 pt-4">
      {/* Soft scrim to draw the eye without blocking the rest of the app. */}
      <div className="pointer-events-none absolute inset-x-0 top-0 h-40 bg-gradient-to-b from-background/70 to-transparent" />
      <div
        ref={dialogRef}
        tabIndex={-1}
        onKeyDown={onKeyDown}
        role="alertdialog"
        aria-modal="false"
        aria-label={translate("Tool calls awaiting your approval")}
        className="animate-in fade-in slide-in-from-top-2 pointer-events-auto relative flex max-h-[calc(100dvh-2rem)] w-full max-w-lg flex-col overflow-hidden rounded-r-xl border-l-[3px] border-warning bg-popover shadow-2xl outline-none focus-visible:ring-2 focus-visible:ring-warning"
      >
        {/* Announce count changes to screen readers without re-announcing on every countdown
         * tick (the visible timer lives elsewhere; this text only changes when the count does). */}
        <div aria-live="assertive" className="sr-only">
          <Trans
            message={
              pending.length > 1
                ? msg("{value1} requests awaiting your action. Press Escape to cancel.")
                : msg("{value1} request awaiting your action. Press Escape to cancel.")
            }
            values={{ value1: pending.length }}
          />
        </div>
        <header className="flex shrink-0 items-center gap-3 border-b border-border/60 px-4 py-3">
          <span className="flex size-8 shrink-0 items-center justify-center rounded-full bg-warning/15 text-warning">
            <ShieldAlert className="size-4" />
          </span>
          <div className="min-w-0">
            <div className="text-sm font-semibold leading-tight">
              {t("Action required")}
            </div>
            <div className="text-meta text-muted-foreground">
              <Trans
                message={
                  pending.length > 1
                    ? msg("{value1} requests held — no action cancels it")
                    : msg("{value1} request held — no action cancels it")
                }
                values={{ value1: pending.length }}
              />
            </div>
          </div>
        </header>

        <ul className="min-h-0 divide-y divide-border/60 overflow-y-auto overscroll-contain">
          {/* First-sighting refs are read for the existing countdown, never mutated during render. */}
          {/* eslint-disable-next-line react-hooks/refs -- Preserve broker deadline and first-sighting fallback timing. */}
          {pending.map((a) => {
            const reason = REASON[a.reason];
            const clientName = trustedClientName(a);
            const reportedLabel =
              a.clientLabel &&
              a.clientLabel !== clientName &&
              !!a.clientName &&
              !["An AI client", "Unknown client", "Unrecorded client"].includes(
                a.clientName,
              )
                ? a.clientLabel
                : null;
            const urlElicitation = a.urlElicitation;
            const piiRelease = a.piiRelease;
            // Count down to the broker's authoritative deadline; fall back to
            // first-sighting + timeout only if deadlineMs is somehow absent, so the
            // timer is never blank.
            const seen = seenAt.current.get(a.id) ?? now;
            const deadline = deadlineOf(a);
            const remaining = Math.max(0, Math.ceil((deadline - now) / 1000));
            // Scale the bar against the ACTUAL window (deadline - first sighting), not
            // the hardcoded TIMEOUT_MS, so it stays accurate even if the gateway's
            // timeout ever drifts from this constant.
            const totalMs = Math.max(1000, deadline - seen);
            const pct = Math.max(0, Math.min(100, ((deadline - now) / totalMs) * 100));
            const urgent = remaining <= 20;
            const isBusy = resolving.has(a.id);
            const locked = isBusy || isExpired(a);
            return (
              <li key={a.id} className="px-4 py-3.5">
                <div className="mb-2 flex items-start justify-between gap-3">
                  <div className="min-w-0">
                    <div className="flex items-center gap-1.5 font-mono text-sm">
                      {urlElicitation ? (
                        <span className="truncate font-medium text-foreground">
                          {urlElicitation.origin}
                        </span>
                      ) : (
                        <>
                          <span className="truncate text-muted-foreground">
                            {a.server}
                          </span>
                          <span className="text-muted-foreground">/</span>
                          <span className="truncate font-medium text-foreground">
                            {a.tool}
                          </span>
                        </>
                      )}
                    </div>
                    <div
                      className="mt-1 text-meta"
                      title={clientIdentityTooltip(a) ?? a.client ?? undefined}
                    >
                      {translate("{client} wants to run this", {
                        client: hostedClientName(clientName, a),
                      })}{" "}
                      ·{" "}
                      {a.reason === "destructive"
                        ? translate("destructive tool")
                        : a.reason === "destructive_and_untrusted"
                          ? translate("destructive tool from an untrusted source")
                          : a.reason === "pii_cross_server"
                            ? translate("cross-server data release")
                            : translate("untrusted source")}
                      {hostThreadChip(a) && (
                        <>
                          {" "}
                          <HostThreadChip row={a} />
                        </>
                      )}
                    </div>
                    {reportedLabel && (
                      <div
                        className="mt-1 break-words text-meta text-muted-foreground [overflow-wrap:anywhere]"
                        title={reportedLabel}
                        dir="auto"
                      >
                        {translate("Reports itself as: {label}", {
                          label: shortenClientLabel(reportedLabel, 60),
                        })}
                      </div>
                    )}
                  </div>
                  {urlElicitation ? (
                    <Badge className="bg-warning/15 text-warning">
                      <Trans
                        message={msg("{value1}External link")}
                        values={{ value1: <Globe className="size-3" /> }}
                      />
                    </Badge>
                  ) : (
                    <Badge className={reason.className}>
                      <reason.Icon className="size-3" />
                      {t(reason.label)}
                    </Badge>
                  )}
                </div>

                {/* The release decision itself. Shown above the arguments because the
                    question is "may these values go to this server?", not "is this call
                    shaped correctly?". These are the real values, un-pseudonymized: this
                    window is the only place they appear, and the model never sees them. */}
                {piiRelease && (
                  <div className="mb-3">
                    <div className="mb-1 text-xs font-medium uppercase tracking-wide text-muted-foreground">
                      <Trans
                        message={msg("Would send to {value1}")}
                        values={{ value1: piiRelease.server }}
                      />
                    </div>
                    <ul className="divide-y divide-border/60 toolport-alert border-destructive bg-destructive/8">
                      {piiRelease.values.map((v) => (
                        <li key={v.token} className="p-2.5 text-meta">
                          <div className="font-mono break-all text-foreground">
                            {v.value}
                          </div>
                          <div className="mt-0.5 text-muted-foreground">
                            <Trans
                              message={msg("{value1} · from {value2}")}
                              values={{ value1: v.token, value2: v.origins.join(", ") }}
                            />
                          </div>
                        </li>
                      ))}
                    </ul>
                    <p className="mt-1.5 text-meta text-muted-foreground">
                      <Trans
                        message={
                          piiRelease.values.length === 1
                            ? msg(
                                "{value1} has never seen this value. Approving releases it to that server for the rest of this session, and nothing else.",
                              )
                            : msg(
                                "{value1} has never seen these values. Approving releases them to that server for the rest of this session, and nothing else.",
                              )
                        }
                        values={{ value1: piiRelease.server }}
                      />
                    </p>
                  </div>
                )}

                <div className="mb-3">
                  <div className="mb-1 text-xs font-medium uppercase tracking-wide text-muted-foreground">
                    {urlElicitation
                      ? translate("Why this is needed")
                      : translate("Arguments")}
                  </div>
                  {urlElicitation ? (
                    <div className="rounded-md border border-border/60 bg-muted/40 p-2.5 text-sm leading-relaxed">
                      {urlElicitation.message}
                    </div>
                  ) : (
                    <pre className="max-h-36 overflow-auto rounded-md border border-border/60 bg-muted/40 p-2.5 font-mono text-meta leading-relaxed">
                      {JSON.stringify(a.arguments, null, 2)}
                    </pre>
                  )}
                </div>

                <div className="flex items-center justify-between gap-3">
                  <div
                    className={
                      "flex items-center gap-1.5 text-xs tabular-nums " +
                      (urgent ? "text-destructive" : "text-muted-foreground")
                    }
                  >
                    <Trans
                      message={msg("{value1}{value2}s left")}
                      values={{
                        value1: (
                          <span
                            aria-hidden
                            className="inline-block h-1 w-16 overflow-hidden rounded-full bg-border"
                          >
                            <span
                              className={
                                "block h-full rounded-full transition-[width] duration-1000 ease-linear " +
                                (urgent ? "bg-destructive" : "bg-warning")
                              }
                              style={{ width: `${pct}%` }}
                            />
                          </span>
                        ),
                        value2: remaining,
                      }}
                    />
                  </div>
                  <div className="flex shrink-0 gap-2">
                    <Button
                      size="sm"
                      variant="destructive"
                      disabled={locked}
                      onClick={() => void decide(a.id, false)}
                    >
                      {isBusy ? <Loader2 className="animate-spin" /> : <X />}
                      {urlElicitation ? t("Cancel") : t("Deny")}
                    </Button>
                    {urlElicitation && (
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={isBusy}
                        onClick={() => void openExternal(urlElicitation.url)}
                      >
                        <Trans
                          message={msg("{value1}Open link")}
                          values={{ value1: <Globe /> }}
                        />
                      </Button>
                    )}
                    <Button
                      size="sm"
                      disabled={locked}
                      onClick={() =>
                        void decide(
                          a.id,
                          true,
                          urlElicitation || piiRelease
                            ? "once"
                            : (scopes[a.id] ?? "once"),
                        )
                      }
                      className="bg-[color-mix(in_oklch,var(--success),black_16%)] text-white shadow-sm hover:bg-[color-mix(in_oklch,var(--success),black_26%)]"
                    >
                      {isBusy ? <Loader2 className="animate-spin" /> : <Check />}
                      {urlElicitation ? t("Continue") : t("Approve")}
                    </Button>
                  </div>
                </div>

                {/* Skip the prompt for this tool next time - curbs approval fatigue.
                    Picking a scope only applies when Approve is pressed. Never offered
                    for a PII release: the allow key binds a tool definition, and the
                    broker deliberately refuses to auto-approve a release on one
                    (SBS-696). */}
                {!urlElicitation && !piiRelease && (
                  <div
                    role="radiogroup"
                    aria-label={translate("Skip next time?")}
                    className="mt-2 flex flex-wrap items-center gap-x-2.5 gap-y-1 text-meta text-muted-foreground"
                  >
                    <span>{translate("Skip next time?")}</span>
                    {SCOPES.map(({ scope, label }) => {
                      const selected = (scopes[a.id] ?? "once") === scope;
                      return (
                        <button
                          key={scope}
                          type="button"
                          role="radio"
                          aria-checked={selected}
                          disabled={locked}
                          onClick={() => setScopes((s) => ({ ...s, [a.id]: scope }))}
                          className={
                            "rounded-full border px-2 py-0.5 font-medium transition-colors disabled:opacity-50 " +
                            (selected
                              ? "border-foreground/30 bg-foreground/10 text-foreground"
                              : "border-transparent text-muted-foreground hover:text-foreground")
                          }
                        >
                          {t(label)}
                        </button>
                      );
                    })}
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      </div>
    </div>
  );
}
