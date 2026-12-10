import { useEffect, useSyncExternalStore } from "react";
import { listQuarantined, type QuarantinedTool } from "@/lib/api";

/**
 * One shared poll of `list_quarantined` for every surface that shows it.
 *
 * The QuarantineAlert card and the sidebar's blocked-tool badge used to run
 * their own timers against the same command. They now read one snapshot, and
 * the store polls at the fastest cadence any mounted, visible surface asks for.
 *
 * While no surface is on screen the store keeps a slow backstop poll instead of
 * stopping: `list_quarantined` is also what raises the OS notification for a
 * new quarantine, and that notification matters most when the window is in the
 * tray.
 */
export interface QuarantineSnapshot {
  /** `null` until a poll has answered: no confirmed count yet (#741). */
  list: QuarantinedTool[] | null;
  /** The last poll failed; `list` is the last confirmed answer (#742). */
  stale: boolean;
}

/** Cadence while nothing that shows quarantine is on screen. */
export const HIDDEN_POLL_MS = 30_000;

const INITIAL: QuarantineSnapshot = { list: null, stale: false };

let snapshot: QuarantineSnapshot = INITIAL;
const listeners = new Set<() => void>();
/** Requested cadence per subscriber; `null` while that subscriber is hidden. */
const demands = new Map<number, number | null>();
let nextDemandId = 0;
let timer: ReturnType<typeof setInterval> | null = null;
let timerMs = 0;
// Monotonic request id: a release refreshes while the interval may already have a poll
// in flight, so an older response can land last and resurrect a tool the user just
// re-approved. Only the newest request is allowed to write.
let reqId = 0;
let lastStartedAt = 0;

function publish(next: QuarantineSnapshot) {
  snapshot = next;
  for (const l of listeners) l();
}

function sameQuarantineList(
  prev: QuarantinedTool[] | null,
  next: QuarantinedTool[],
): boolean {
  if (prev === null || prev.length !== next.length) return false;
  for (let i = 0; i < prev.length; i += 1) {
    const a = prev[i];
    const b = next[i];
    if (
      a.profile !== b.profile ||
      a.tool !== b.tool ||
      a.ts !== b.ts ||
      a.record_id !== b.record_id ||
      a.reason !== b.reason
    ) {
      return false;
    }
  }
  return true;
}

/** Read the quarantine list now and publish it. Resolves with the list on success
 * (even if a newer request superseded it) and `undefined` on failure. */
export async function refreshQuarantine(): Promise<QuarantinedTool[] | undefined> {
  const id = ++reqId;
  lastStartedAt = Date.now();
  try {
    const list = await listQuarantined();
    if (id === reqId && (snapshot.stale || !sameQuarantineList(snapshot.list, list))) {
      publish({ list, stale: false });
    }
    return list;
  } catch {
    // A failed poll must not read as a confirmed zero, and must not erase a
    // confirmed count either: keep the last answer and mark it stale.
    if (id === reqId && !snapshot.stale) publish({ list: snapshot.list, stale: true });
    return undefined;
  }
}

function reschedule() {
  const visible = [...demands.values()].filter((ms): ms is number => ms !== null);
  const wanted =
    demands.size === 0 ? 0 : visible.length > 0 ? Math.min(...visible) : HIDDEN_POLL_MS;
  if (wanted === timerMs) return;
  if (timer !== null) clearInterval(timer);
  timer = null;
  timerMs = wanted;
  if (wanted > 0) timer = setInterval(() => void refreshQuarantine(), wanted);
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getSnapshot() {
  return snapshot;
}

/**
 * Subscribe to the shared quarantine list and ask for it to be polled every
 * `pollMs` while `visible`. Becoming visible refreshes at once unless a read
 * started within that same interval.
 */
export function useQuarantine(pollMs: number, visible: boolean): QuarantineSnapshot {
  useEffect(() => {
    const id = ++nextDemandId;
    demands.set(id, visible ? pollMs : null);
    reschedule();
    // The first subscriber always reads, so a hidden launch still seeds the count.
    if (reqId === 0 || (visible && Date.now() - lastStartedAt >= pollMs)) {
      void refreshQuarantine();
    }
    return () => {
      demands.delete(id);
      reschedule();
    };
  }, [pollMs, visible]);
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

/** Test-only: forget the snapshot and every timer between cases. */
export function resetQuarantineStoreForTests() {
  if (timer !== null) clearInterval(timer);
  timer = null;
  timerMs = 0;
  demands.clear();
  listeners.clear();
  snapshot = INITIAL;
  reqId = 0;
  lastStartedAt = 0;
}
