import { msg, Trans, translate, useI18n } from "@/lib/i18n";
import { useState } from "react";
import { ShieldAlert } from "lucide-react";
import { toast } from "sonner";
import { releaseAllQuarantine, releaseQuarantine, type QuarantinedTool } from "@/lib/api";
import { toastError } from "@/lib/toast";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { QuarantineDefinition } from "@/components/QuarantineDefinition";
import { fmtTs } from "@/lib/utils";
import { refreshQuarantine, useQuarantine } from "@/lib/quarantineStore";
import { useWindowVisible } from "@/lib/windowVisible";

/** Matches the PendingApprovals cadence so the two attention surfaces feel equally live. */
const POLL_MS = 2000;

/** Stable identity for a quarantine entry. Profile-scoped: the same tool can be
 * blocked in one profile and fine in another. */
function entryKey(q: QuarantinedTool): string {
  return `${q.profile}\u0000${q.tool}`;
}

/** A signature for the whole set, so a dismissal can be scoped to exactly what was
 * on screen: dismissing "these two" must not also hide a third that appears later.
 *
 * Includes each entry's `ts`, which is load-bearing. Keyed on name alone, a tool that
 * was dismissed, later re-approved, and then drifted AGAIN would produce an identical
 * signature and stay hidden behind the old dismissal - silently suppressing a brand new
 * quarantine, which is the exact failure this surface exists to prevent. A fresh
 * quarantine gets a fresh timestamp. */
function setSignature(items: QuarantinedTool[]): string {
  return items
    .map((q) => `${entryKey(q)}@${q.ts}`)
    .sort()
    .join("|");
}

const EMPTY: QuarantinedTool[] = [];

function whenLabel(ts: number): string {
  const mins = Math.floor((Date.now() - ts) / 60000);
  if (mins < 1) return translate("just now");
  if (mins < 60) return translate("{value1}m ago", { value1: mins });
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return translate("{value1}h ago", { value1: hrs });
  return fmtTs(ts, "date");
}

/**
 * Global alert for tools the integrity layer has blocked after a high-risk change.
 *
 * Before this existed the only signal was an agent call failing, and the only way to
 * act was to go hunting through Settings (SOU-293). It is mounted app-wide so the
 * state is visible wherever you are.
 *
 * Anchored BOTTOM-centre on purpose. `PendingApprovals` owns the top of the screen and
 * is genuinely time-critical (a held tool call with a countdown); a quarantine is
 * persistent and waits. Two top-anchored `z-50` cards would simply overlap.
 *
 * Deliberately NOT a one-click "allow": re-approving is accepting a supply-chain
 * change, so the reason stays the prominent element and the action reads as a
 * decision rather than a dismissal. Fast to find, deliberate to act on.
 */
export function QuarantineAlert({ onReview }: { onReview?: () => void }) {
  const { t } = useI18n();
  // One poll shared with the sidebar badge (`quarantineStore`), fast only while the
  // window is on screen. Before the first answer, or after a failed one, the card keeps
  // what it last confirmed rather than flashing empty, which would read as "all clear".
  const visible = useWindowVisible();
  const items = useQuarantine(POLL_MS, visible).list ?? EMPTY;
  const [releasing, setReleasing] = useState<Set<string>>(new Set());
  const [bulkBusy, setBulkBusy] = useState(false);
  const [bulkReview, setBulkReview] = useState<QuarantinedTool[] | null>(null);
  const [dismissedFor, setDismissedFor] = useState<string | null>(null);
  const refresh = refreshQuarantine;

  const signature = setSignature(items);
  const dismissed = dismissedFor !== null && dismissedFor === signature;

  async function release(q: QuarantinedTool) {
    const k = entryKey(q);
    setReleasing((s) => new Set(s).add(k));
    try {
      await releaseQuarantine(q.profile, q.tool, undefined, q.record_id);
      // Re-read rather than removing optimistically: the gateway reconciles the store
      // on its own tick, and the list is the authority on what is still blocked.
      await refresh();
    } catch (e) {
      toastError(
        translate("Couldn't re-approve {value1}: {value2}", {
          value1: q.tool,
          value2: String(e),
        }),
      );
    } finally {
      setReleasing((s) => {
        const next = new Set(s);
        next.delete(k);
        return next;
      });
    }
  }

  /**
   * Re-approve everything on the card in one action.
   *
   * A lost integrity baseline blocks the entire catalog, which is thousands of tools
   * on a real install. Clearing that one row at a time is not something anyone will
   * do, so without this the card is an unusable wall and the app is effectively
   * stuck. The backend repairs each baseline in a single pass and refuses to expose
   * any tool whose captured definition it could not read, so those stay listed.
   */
  async function releaseEverything() {
    setBulkBusy(true);
    try {
      // The card can span profiles (the same tool may be blocked in one and fine in
      // another), and the store is per-profile, so clear each one it covers.
      // Polling may update the card while confirmation is open. Approve only
      // the records displayed when the user opened that confirmation.
      const reviewed = bulkReview ?? [];
      const profiles = [...new Set(reviewed.map((q) => q.profile))];
      // allSettled, not all: one profile's store being locked must not throw away the
      // outcome of the profiles that did succeed, nor skip the refresh that takes
      // their tools off the card. With Promise.all the card kept listing tools that
      // were already released, and the count never came down.
      const settled = await Promise.allSettled(
        profiles.map((p) =>
          releaseAllQuarantine(
            p,
            Object.fromEntries(
              reviewed.filter((q) => q.profile === p).map((q) => [q.tool, q.record_id]),
            ),
          ),
        ),
      );
      const outcomes = settled.flatMap((r) =>
        r.status === "fulfilled" ? [r.value] : [],
      );
      const failed = settled.flatMap((r) => (r.status === "rejected" ? [r.reason] : []));
      const released = outcomes.reduce((n, o) => n + o.released, 0);
      const skipped = outcomes.flatMap((o) => o.skipped);
      const changed = new Set(
        settled.flatMap((result, index) =>
          result.status === "fulfilled"
            ? (result.value.changed ?? []).map(
                (tool) => `${profiles[index]}\u0000${tool}`,
              )
            : [],
        ),
      );
      const remaining = await refresh();
      // Include blocks in scopes that were absent from the confirmation, and
      // any newer findings written after the backend finished its bound release.
      const displayedIds = new Set(
        reviewed.map((q) => `${entryKey(q)}\u0000${q.record_id}`),
      );
      for (const q of remaining ?? []) {
        if (!displayedIds.has(`${entryKey(q)}\u0000${q.record_id}`)) {
          changed.add(entryKey(q));
        }
      }
      const saved = translate(
        released === 1 ? msg("Saved {count} approval.") : msg("Saved {count} approvals."),
        { count: released },
      );
      if (failed.length > 0) {
        // Say what did get through, so the number still on the card adds up.
        toastError(
          translate(
            failed.length === 1
              ? msg("{saved} {count} profile could not be re-approved: {error}")
              : msg("{saved} {count} profiles could not be re-approved: {error}"),
            { saved, count: failed.length, error: String(failed[0]) },
          ),
        );
      } else if (changed.size > 0) {
        toastError(
          translate(
            "{value0} {value1} new or changed findings remain blocked. Refresh and review them.",
            { value0: saved, value1: changed.size },
          ),
        );
      } else if (skipped.length > 0) {
        // Not a success: these are still blocked, and saying otherwise would send the
        // user away believing the catalog is whole.
        toastError(
          translate(
            skipped.length === 1
              ? msg("{saved} {count} could not be repaired and is still blocked.")
              : msg("{saved} {count} could not be repaired and are still blocked."),
            { saved, count: skipped.length },
          ),
        );
      } else {
        const needsCapture = reviewed.some(
          (q) => !(q.has_definition ?? Boolean(q.definition)),
        );
        toast.success(
          needsCapture
            ? translate(
                "{value0} Current definitions need one more review and stay blocked until then.",
                { value0: saved },
              )
            : saved,
        );
      }
    } catch (e) {
      toastError(
        translate("Couldn't re-approve the blocked tools: {value1}", {
          value1: String(e),
        }),
      );
    } finally {
      setBulkBusy(false);
    }
  }

  if (items.length === 0 || dismissed) return null;

  const many = items.length > 1;
  const reviewCount = bulkReview?.length ?? items.length;
  const reviewMany = reviewCount > 1;

  return (
    <div className="pointer-events-none fixed inset-x-0 bottom-0 z-40 flex justify-center px-4 pb-4">
      <div
        role="region"
        aria-label={translate(
          many
            ? msg("Toolport paused {count} changed tools")
            : msg("Toolport paused {count} changed tool"),
          { count: items.length },
        )}
        className="animate-in fade-in slide-in-from-bottom-2 pointer-events-auto relative w-full max-w-lg overflow-hidden rounded-r-xl border-l-[3px] border-warning bg-popover shadow-2xl"
      >
        {/* Announced politely rather than moving focus. This card appears while you are
            working, so stealing focus would be hostile; it is a status surface, not a
            dialog, which is why it is a labelled region rather than an alertdialog. */}
        <div aria-live="polite" className="sr-only">
          <Trans
            message={
              many
                ? msg("Toolport paused {value1} changed tools for review.")
                : msg("Toolport paused {value1} changed tool for review.")
            }
            values={{ value1: items.length }}
          />
        </div>
        <div className="flex items-start gap-2.5 border-b border-border/60 px-4 py-3">
          <ShieldAlert
            className="mt-0.5 size-4 shrink-0 text-warning"
            aria-hidden="true"
          />
          <div className="min-w-0">
            <p className="text-sm font-medium">
              <Trans
                message={
                  many
                    ? msg("Toolport paused {value1} changed tools")
                    : msg("Toolport paused {value1} changed tool")
                }
                values={{ value1: items.length }}
              />
            </p>
            <p className="mt-0.5 text-meta text-muted-foreground">
              <Trans
                message={
                  many
                    ? msg(
                        "They can’t run from any client until you review the change. Everything else stays available.",
                      )
                    : msg(
                        "It can’t run from any client until you review the change. Everything else stays available.",
                      )
                }
              />
            </p>
          </div>
        </div>

        <ul className="max-h-64 divide-y divide-border/60 overflow-y-auto">
          {items.map((q) => {
            const k = entryKey(q);
            const busy = releasing.has(k);
            return (
              <li key={k} className="flex items-start gap-3 px-4 py-2.5">
                <div className="min-w-0 flex-1">
                  <p className="truncate font-mono text-meta">{q.tool}</p>
                  {/* The reason / detail is the point of the card, so it stays prominent:
                      it is what makes re-approving an informed decision instead of a
                      reflex. Prefer the concrete annotation delta when present (SOU-305). */}
                  <p className="mt-0.5 text-meta text-warning">
                    {q.detail ? q.detail : q.reason}
                  </p>
                  {q.detail ? (
                    <p className="mt-0.5 text-meta text-muted-foreground">{q.reason}</p>
                  ) : null}
                  <QuarantineDefinition tool={q} />
                  <p className="mt-0.5 text-meta text-muted-foreground">
                    {q.server}
                    {q.profile ? ` · ${q.profile}` : ""} · {whenLabel(q.ts)}
                  </p>
                </div>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => void release(q)}
                  className="shrink-0"
                >
                  {busy ? t("Re-approving…") : t("Re-approve")}
                </Button>
              </li>
            );
          })}
        </ul>

        <div className="flex items-center justify-end gap-2 border-t border-border/60 px-4 py-2.5">
          {/* Bulk re-approval is confirmed, like every other decision that changes what
              clients can call. It is the recovery path for a lost baseline, which blocks
              the whole catalog at once, so it is the difference between the app being
              usable and not. */}
          <ConfirmDialog
            title={t(
              reviewMany
                ? msg("Re-approve {count} blocked tools?")
                : msg("Re-approve {count} blocked tool?"),
              { count: reviewCount },
            )}
            onOpenChange={(open) => setBulkReview(open ? items : null)}
            description={
              <div className="space-y-2">
                <p>
                  {t(
                    reviewMany
                      ? msg(
                          "Approve these blocked findings. Findings without a saved definition require one more review of the current definition before the tool becomes callable.",
                        )
                      : msg(
                          "Approve this blocked finding. Findings without a saved definition require one more review of the current definition before the tool becomes callable.",
                        ),
                  )}
                </p>
                <p>
                  {t(
                    "Only do this if you expected the change. If a definition was altered by something you did not do, re-approving accepts it.",
                  )}
                </p>
              </div>
            }
            confirmLabel={t("Re-approve all")}
            onConfirm={releaseEverything}
            trigger={
              <Button size="sm" variant="outline" disabled={bulkBusy} className="mr-auto">
                {bulkBusy
                  ? t("Re-approving…")
                  : t("Re-approve all ({value1})", { value1: items.length })}
              </Button>
            }
          />
          {onReview && (
            <Button size="sm" variant="ghost" onClick={onReview}>
              {t("Review in Settings")}
            </Button>
          )}
          {/* Scoped to the current set, so a NEW quarantine re-opens the card rather
              than inheriting an earlier dismissal. */}
          <Button size="sm" variant="ghost" onClick={() => setDismissedFor(signature)}>
            {t("Dismiss")}
          </Button>
        </div>
      </div>
    </div>
  );
}
