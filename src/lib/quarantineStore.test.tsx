import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { listQuarantined } from "@/lib/api";
import {
  HIDDEN_POLL_MS,
  resetQuarantineStoreForTests,
  useQuarantine,
} from "./quarantineStore";

vi.mock("@/lib/api", () => ({ listQuarantined: vi.fn() }));

beforeEach(() => {
  vi.useFakeTimers();
  resetQuarantineStoreForTests();
  vi.mocked(listQuarantined).mockReset().mockResolvedValue([]);
});

afterEach(() => {
  resetQuarantineStoreForTests();
  vi.useRealTimers();
});

it("polls once for every surface, at the fastest visible cadence", async () => {
  renderHook(() => useQuarantine(2000, true));
  renderHook(() => useQuarantine(10_000, true));
  await act(async () => {});
  expect(listQuarantined).toHaveBeenCalledTimes(1);
  await act(() => vi.advanceTimersByTimeAsync(10_000));
  // Five 2 s ticks, not five plus one from a second timer.
  expect(listQuarantined).toHaveBeenCalledTimes(6);
});

it("slows to the backstop while hidden and reads at once when shown", async () => {
  const { rerender } = renderHook(({ visible }) => useQuarantine(2000, visible), {
    initialProps: { visible: false },
  });
  await act(async () => {});
  // A hidden launch still seeds the count once.
  expect(listQuarantined).toHaveBeenCalledTimes(1);
  await act(() => vi.advanceTimersByTimeAsync(HIDDEN_POLL_MS - 1));
  expect(listQuarantined).toHaveBeenCalledTimes(1);
  await act(() => vi.advanceTimersByTimeAsync(1));
  expect(listQuarantined).toHaveBeenCalledTimes(2);
  await act(() => vi.advanceTimersByTimeAsync(5000));
  rerender({ visible: true });
  await act(async () => {});
  expect(listQuarantined).toHaveBeenCalledTimes(3);
});
