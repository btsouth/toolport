import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, act, fireEvent } from "@testing-library/react";
import { APPROVALS_POLL_MS, PendingApprovals } from "./PendingApprovals";
import type { PendingApproval } from "@/lib/types";
import { toastError } from "@/lib/toast";

const listPendingApprovals = vi.fn();
const decideApproval = vi.fn();

vi.mock("@/lib/api", () => ({
  listPendingApprovals: () => listPendingApprovals(),
  decideApproval: (...a: unknown[]) => decideApproval(...a),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(() => Promise.resolve(() => {})),
}));

let windowVisible = true;
vi.mock("@/lib/windowVisible", () => ({ useWindowVisible: () => windowVisible }));

vi.mock("@/lib/openUrl", () => ({ openExternal: vi.fn() }));
vi.mock("@/lib/toast", () => ({ toastError: vi.fn() }));

function approval(over: Partial<PendingApproval> = {}): PendingApproval {
  return {
    id: "req-1",
    client: null,
    server: "mailer",
    tool: "mailer__send",
    reason: "destructive",
    arguments: { to: "⟦EMAIL_1⟧" },
    deadlineMs: Date.now() + 120_000,
    ...over,
  };
}

const release = approval({
  reason: "pii_cross_server",
  piiRelease: {
    server: "mailer",
    values: [
      {
        token: "⟦EMAIL_1⟧",
        value: "ada@example.com",
        origins: ["crm"],
      },
    ],
  },
});

beforeEach(() => {
  windowVisible = true;
  listPendingApprovals.mockResolvedValue([]);
});

afterEach(() => {
  vi.clearAllMocks();
});

describe("PendingApprovals PII release", () => {
  it("names the value, its origin, and the destination it has never reached", async () => {
    // SBS-696: a person cannot judge this release without seeing what is being released
    // and where it came from. This window is the only place the real value appears.
    listPendingApprovals.mockResolvedValue([release]);
    render(<PendingApprovals />);
    await act(async () => {});

    expect(screen.getByText("ada@example.com")).toBeInTheDocument();
    expect(screen.getByText(/from crm/)).toBeInTheDocument();
    expect(screen.getByText(/Would send to mailer/)).toBeInTheDocument();
    expect(screen.getByText("Releases private data")).toBeInTheDocument();
  });

  it("never offers to skip the prompt for a release", async () => {
    // The allow key binds a TOOL DEFINITION, and the broker refuses to auto-approve a
    // release on one. Offering the shortcut here would promise a bypass that never fires
    // — and if it ever did fire, it would be the blanket grant this feature exists to
    // avoid.
    listPendingApprovals.mockResolvedValue([release]);
    render(<PendingApprovals />);
    await act(async () => {});

    expect(screen.queryByText("Skip next time?")).not.toBeInTheDocument();
    expect(screen.queryByText("Allow for this session")).not.toBeInTheDocument();
  });

  it("still offers the skip shortcut for an ordinary tool approval", async () => {
    // Guard the premise of the test above: the shortcut is hidden because of the release,
    // not because it never renders.
    listPendingApprovals.mockResolvedValue([approval()]);
    render(<PendingApprovals />);
    await act(async () => {});

    expect(screen.getByText("Skip next time?")).toBeInTheDocument();
  });
});

describe("PendingApprovals remember choice", () => {
  it("only selects the scope until Approve is pressed", async () => {
    listPendingApprovals.mockResolvedValue([approval()]);
    decideApproval.mockResolvedValue(null);
    render(<PendingApprovals />);
    await act(async () => {});

    const session = screen.getByRole("radio", { name: "Allow for this session" });
    await act(async () => {
      fireEvent.click(session);
    });
    expect(decideApproval).not.toHaveBeenCalled();
    expect(session).toHaveAttribute("aria-checked", "true");
    expect(screen.getByRole("alertdialog")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^Approve$/ }));
    });
    expect(decideApproval).toHaveBeenCalledWith("req-1", true, "session");
  });

  it("approves once by default", async () => {
    listPendingApprovals.mockResolvedValue([approval()]);
    decideApproval.mockResolvedValue(null);
    render(<PendingApprovals />);
    await act(async () => {});

    expect(screen.getByRole("radio", { name: "Ask every time" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^Approve$/ }));
    });
    expect(decideApproval).toHaveBeenCalledWith("req-1", true, "once");
  });
});

describe("PendingApprovals refresh ordering", () => {
  it("applies the decision refresh while a newer poll is still pending", async () => {
    vi.useFakeTimers();
    try {
      let settleDecision!: (value: PendingApproval[]) => void;
      const decision = new Promise<PendingApproval[]>(
        (resolve) => (settleDecision = resolve),
      );
      const poll = new Promise<PendingApproval[]>(() => {});
      listPendingApprovals
        .mockResolvedValueOnce([approval()])
        .mockReturnValueOnce(decision)
        .mockReturnValueOnce(poll);
      decideApproval.mockResolvedValue(null);
      render(<PendingApprovals />);
      await act(async () => {});
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: /^Deny$/ }));
      });
      await act(async () => {
        vi.advanceTimersByTime(APPROVALS_POLL_MS);
      });
      expect(listPendingApprovals).toHaveBeenCalledTimes(3);
      await act(async () => settleDecision([]));
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("refreshes after Deny without waiting for an event or poll", async () => {
    vi.useFakeTimers();
    try {
      listPendingApprovals.mockResolvedValueOnce([approval()]).mockResolvedValue([]);
      decideApproval.mockResolvedValue(null);
      render(<PendingApprovals />);
      await act(async () => {});
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: /^Deny$/ }));
      });
      expect(decideApproval).toHaveBeenCalledWith("req-1", false, "once");
      expect(listPendingApprovals).toHaveBeenCalledTimes(2);
      expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a decided row until the authoritative queue removes it", async () => {
    listPendingApprovals.mockResolvedValue([approval()]);
    decideApproval.mockResolvedValue(null);
    render(<PendingApprovals />);
    await act(async () => {});
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^Deny$/ }));
    });
    expect(screen.getByRole("alertdialog")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Deny$/ })).toBeDisabled();
  });

  it("discards a stale list that lands after a newer one", async () => {
    // The mount refresh is still in flight when the backstop poll starts a newer one, so the
    // older response can land last. Writing it would resurrect a row the newer list had
    // already dropped (or hide one that just arrived).
    vi.useFakeTimers();
    try {
      let settleStale!: (value: PendingApproval[]) => void;
      let settleFresh!: (value: PendingApproval[]) => void;
      const stale = new Promise<PendingApproval[]>((resolve) => (settleStale = resolve));
      const fresh = new Promise<PendingApproval[]>((resolve) => (settleFresh = resolve));
      listPendingApprovals.mockReturnValueOnce(stale).mockReturnValueOnce(fresh);

      render(<PendingApprovals />);
      await act(async () => {});
      await act(async () => {
        vi.advanceTimersByTime(APPROVALS_POLL_MS);
      });

      settleFresh([approval({ id: "fresh", tool: "mailer__send" })]);
      await act(async () => {});
      expect(screen.getByText("mailer__send")).toBeInTheDocument();

      settleStale([
        approval({ id: "fresh", tool: "mailer__send" }),
        approval({ id: "gone", tool: "mailer__wipe" }),
      ]);
      await act(async () => {});
      expect(screen.queryByText("mailer__wipe")).not.toBeInTheDocument();
      expect(screen.getByText("mailer__send")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("PendingApprovals decisions", () => {
  it("recovers when the decision cannot be recorded", async () => {
    listPendingApprovals.mockResolvedValue([approval()]);
    decideApproval.mockRejectedValue("no pending approval with that id");
    render(<PendingApprovals />);
    await act(async () => {});
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^Approve$/ }));
    });

    expect(toastError).toHaveBeenCalledTimes(1);
    expect(vi.mocked(toastError).mock.calls[0][0]).toContain(
      "no pending approval with that id",
    );
    // The row is usable again, and the queue was read again to see what is true now.
    expect(screen.getByRole("button", { name: /^Approve$/ })).toBeEnabled();
    expect(screen.getByRole("button", { name: /^Deny$/ })).toBeEnabled();
    expect(listPendingApprovals).toHaveBeenCalledTimes(2);
  });

  it("denies the oldest undecided request on Escape", async () => {
    listPendingApprovals.mockResolvedValue([
      approval(),
      approval({ id: "req-2", tool: "mailer__wipe" }),
    ]);
    decideApproval.mockResolvedValue(null);
    render(<PendingApprovals />);
    await act(async () => {});
    const dialog = screen.getByRole("alertdialog");

    await act(async () => {
      fireEvent.keyDown(dialog, { key: "Enter" });
    });
    expect(decideApproval).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.keyDown(dialog, { key: "Escape" });
    });
    expect(decideApproval).toHaveBeenCalledTimes(1);
    expect(decideApproval).toHaveBeenCalledWith("req-1", false, "once");

    // The first is now in flight, so the next Escape moves on to the second.
    await act(async () => {
      fireEvent.keyDown(dialog, { key: "Escape" });
    });
    expect(decideApproval).toHaveBeenLastCalledWith("req-2", false, "once");
  });

  it("turns off the controls of a request whose deadline has passed", async () => {
    // The broker denies at the deadline and refuses a later decision, but the row
    // stays until the next poll. Its buttons must not offer a choice that fails.
    vi.useFakeTimers();
    try {
      listPendingApprovals.mockResolvedValue([
        approval({ deadlineMs: Date.now() + 3000 }),
        approval({ id: "req-2", tool: "mailer__wipe" }),
      ]);
      decideApproval.mockResolvedValue(null);
      render(<PendingApprovals />);
      await act(async () => {});
      const buttons = (name: RegExp) => screen.getAllByRole("button", { name });
      expect(buttons(/^Approve$/)[0]).toBeEnabled();
      expect(buttons(/^Deny$/)[0]).toBeEnabled();

      await act(async () => {
        vi.advanceTimersByTime(3000);
      });
      expect(buttons(/^Approve$/)[0]).toBeDisabled();
      expect(buttons(/^Deny$/)[0]).toBeDisabled();
      for (const radio of screen.getAllByRole("radio").slice(0, 3)) {
        expect(radio).toBeDisabled();
      }
      // The request that still has time is unaffected, and Escape skips the expired one.
      expect(buttons(/^Approve$/)[1]).toBeEnabled();
      expect(buttons(/^Deny$/)[1]).toBeEnabled();
      await act(async () => {
        fireEvent.keyDown(screen.getByRole("alertdialog"), { key: "Escape" });
      });
      expect(decideApproval).toHaveBeenCalledTimes(1);
      expect(decideApproval).toHaveBeenCalledWith("req-2", false, "once");
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("PendingApprovals client identity", () => {
  it("names a client running under T3 Code and shows its thread", async () => {
    const thread = "0f8e2c1a-9b7d-4e3f-a1b2-c3d4e5f60718";
    listPendingApprovals.mockResolvedValue([
      approval({
        client: "client:c1",
        clientName: "Codex",
        host: "t3-code",
        hostThread: thread,
      }),
    ]);
    render(<PendingApprovals />);
    await act(async () => {});
    expect(
      screen.getByText(/^Codex via T3 Code wants to run this · destructive tool/),
    ).toBeInTheDocument();
    expect(screen.getByText("Thread 0f8e2c1a")).toHaveAttribute(
      "title",
      `T3 Code thread ${thread}`,
    );
  });

  it("adds nothing for an unknown host", async () => {
    listPendingApprovals.mockResolvedValue([
      approval({ clientName: "Codex", host: "other-app", hostThread: "abc" }),
    ]);
    render(<PendingApprovals />);
    await act(async () => {});
    expect(
      screen.getByText("Codex wants to run this · destructive tool"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/via T3 Code|Thread /)).not.toBeInTheDocument();
  });

  it("shows the authenticated client before an escaped secondary label", async () => {
    listPendingApprovals.mockResolvedValue([
      {
        ...approval({ client: "client:c1", clientName: "Claude Code" }),
        clientLabel: "<b>Claude Code</b> 1",
      },
    ]);
    const { container } = render(<PendingApprovals />);
    await act(async () => {});
    expect(
      screen.getByText("Claude Code wants to run this · destructive tool"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Reports itself as: <b>Claude Code</b> 1"),
    ).toBeInTheDocument();
    expect(container.querySelector("b")).toBeNull();
    expect(container.textContent!.indexOf("Claude Code wants")).toBeLessThan(
      container.textContent!.indexOf("<b>Claude Code"),
    );
  });
});

it("omits a redundant report and limits long reports with a full tooltip", async () => {
  const label = "界".repeat(70);
  listPendingApprovals.mockResolvedValue([
    approval({ id: "same", clientName: "Claude Code", clientLabel: "Claude Code" }),
    approval({ id: "long", clientName: "Claude Code", clientLabel: label }),
  ]);
  render(<PendingApprovals />);
  await act(async () => {});
  const report = screen.getByText(/Reports itself as:/);
  expect(report).toHaveAttribute("title", label);
  expect(report.textContent).toBe(`Reports itself as: ${"界".repeat(59)}…`);
});

it("does not poll while the window is hidden and reads the queue when it is shown", async () => {
  vi.useFakeTimers();
  try {
    windowVisible = false;
    const view = render(<PendingApprovals />);
    await act(async () => {});
    await act(async () => {
      vi.advanceTimersByTime(APPROVALS_POLL_MS * 5);
    });
    expect(listPendingApprovals).not.toHaveBeenCalled();

    listPendingApprovals.mockResolvedValue([approval()]);
    windowVisible = true;
    view.rerender(<PendingApprovals />);
    await act(async () => {});
    expect(listPendingApprovals).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("alertdialog")).toBeInTheDocument();
    await act(async () => {
      vi.advanceTimersByTime(APPROVALS_POLL_MS);
    });
    expect(listPendingApprovals).toHaveBeenCalledTimes(2);
  } finally {
    vi.useRealTimers();
  }
});
