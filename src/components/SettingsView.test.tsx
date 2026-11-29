import { type SettingsSubpage } from "@/lib/settingsPages";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { ThemeProvider } from "@/lib/theme";
import { toastError } from "@/lib/toast";
import { SettingsView } from "./SettingsView";
import {
  clientsNeedingRestart,
  deleteProfile,
  disconnectAllClients,
  dataRemovalPlan,
  removeToolportData,
  getRegistry,
  getBaselineNotice,
  httpBridgeStatus,
  isAutostartEnabled,
  retryHttpBridge,
  startHttpBridge,
  stopHttpBridge,
  listServerTools,
  listQuarantined,
  releaseQuarantine,
  setCodeMode,
  setDefaultAccess,
  setPiiRedaction,
  setSafetyLevel,
  stopStaleGateways,
} from "@/lib/api";
import type { Registry } from "@/lib/types";

vi.mock("@/lib/toast", () => ({
  toastError: vi.fn(),
}));

vi.mock("@/lib/api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/api")>();

  return {
    ...actual,
    disconnectAllClients: vi.fn(),
    deleteProfile: vi.fn(),
    dataRemovalPlan: vi.fn(),
    removeToolportData: vi.fn(),
    getRegistry: vi.fn(),
    getBaselineNotice: vi.fn().mockResolvedValue(null),
    listServerTools: vi.fn(),
    listQuarantined: vi.fn().mockResolvedValue([]),
    releaseQuarantine: vi.fn(),
    isAutostartEnabled: vi.fn(),
    enableAutostart: vi.fn().mockResolvedValue(undefined),
    disableAutostart: vi.fn().mockResolvedValue(undefined),
    setCodeMode: vi.fn(),
    setDefaultAccess: vi.fn(),
    setPiiRedaction: vi.fn(),
    setSafetyLevel: vi.fn(),
    clientsNeedingRestart: vi.fn().mockResolvedValue([]),
    stopStaleGateways: vi.fn(),
    httpBridgeStatus: vi.fn(actual.httpBridgeStatus),
    retryHttpBridge: vi.fn(),
    startHttpBridge: vi.fn(),
    stopHttpBridge: vi.fn(),
  };
});

const mockedListServerTools = vi.mocked(listServerTools);
const mockedIsAutostartEnabled = vi.mocked(isAutostartEnabled);
const mockedSetCodeMode = vi.mocked(setCodeMode);
const mockedSetPiiRedaction = vi.mocked(setPiiRedaction);
const mockedClientsNeedingRestart = vi.mocked(clientsNeedingRestart);
const mockedStopStaleGateways = vi.mocked(stopStaleGateways);
const mockedToastError = vi.mocked(toastError);

const registry: Registry = {
  version: 1,
  servers: [
    {
      id: "github",
      name: "GitHub",
      transport: "stdio",
      command: null,
      args: [],
      env: [],
      url: null,
      source: null,
    },
    {
      id: "slack",
      name: "Slack",
      transport: "stdio",
      command: null,
      args: [],
      env: [],
      url: null,
      source: null,
    },
  ],
  profiles: [
    {
      id: "default",
      name: "Default",
      enabledServerIds: ["github", "slack"],
    },
  ],
  activeProfileId: "default",
  codeMode: true,
};

function renderSettings(page: SettingsSubpage = "general") {
  return render(
    <ThemeProvider>
      <SettingsView page={page} registry={registry} onRegistryChange={vi.fn()} />
    </ThemeProvider>,
  );
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;

  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });

  return {
    promise,
    resolve,
    reject,
  };
}

describe("SettingsView tool loading", () => {
  it("releases only the blocked record displayed in Settings", async () => {
    vi.mocked(listQuarantined).mockResolvedValueOnce([
      {
        record_id: "settings-displayed-record",
        profile: "work",
        tool: "srv__read",
        server: "srv",
        reason: "Definition changed",
        ts: 1,
      },
    ]);
    vi.mocked(releaseQuarantine).mockResolvedValue(undefined);
    renderSettings("safety");
    await userEvent.click(await screen.findByRole("button", { name: /^re-approve$/i }));
    await waitFor(() =>
      expect(releaseQuarantine).toHaveBeenCalledWith(
        "work",
        "srv__read",
        undefined,
        "settings-displayed-record",
      ),
    );
  });

  it("keeps loading state scoped to each server", async () => {
    const user = userEvent.setup();

    const githubRequest = deferred<{ name: string }[]>();
    const slackRequest = deferred<{ name: string }[]>();

    mockedListServerTools
      .mockReturnValueOnce(githubRequest.promise)
      .mockReturnValueOnce(slackRequest.promise);

    renderSettings("access");

    // Expand GitHub (request A starts).
    const githubToggle = screen.getByRole("button", {
      name: /github/i,
    });
    expect(githubToggle).toHaveAttribute("type", "button");
    expect(githubToggle).toHaveAttribute("aria-haspopup", "dialog");
    await user.click(githubToggle);
    expect(screen.getByRole("dialog")).toHaveAccessibleName("Choose tools for GitHub");

    expect(screen.getByRole("status", { name: "Loading tools…" })).toBeInTheDocument();

    // Open Slack while GitHub is still pending (request B starts).
    await user.keyboard("{Escape}");
    await waitFor(() => expect(githubToggle).toHaveFocus());
    await user.click(
      screen.getByRole("button", {
        name: /slack/i,
      }),
    );

    // Slack is now the visible expanded server.
    expect(screen.getByRole("status", { name: "Loading tools…" })).toBeInTheDocument();

    // Resolve GitHub first.
    githubRequest.resolve([{ name: "repo-search" }]);

    // Slack should still be loading because loading is tracked per server.
    await waitFor(() => {
      expect(screen.getByRole("status", { name: "Loading tools…" })).toBeInTheDocument();
    });

    // Resolve Slack afterwards.
    slackRequest.resolve([{ name: "send-message" }]);

    expect(await screen.findByText("send-message")).toBeInTheDocument();

    await waitFor(() => {
      expect(
        screen.queryByRole("status", { name: "Loading tools…" }),
      ).not.toBeInTheDocument();
    });
  });
});

describe("SettingsView launch at login", () => {
  it("keeps the switch disabled until the OS autostart state is known", async () => {
    const request = deferred<boolean>();
    mockedIsAutostartEnabled.mockReturnValueOnce(request.promise);

    renderSettings();

    const control = screen.getByRole("switch", { name: /launch at login/i });
    expect(control).toBeDisabled();
    expect(screen.getByText(/checking the current os setting/i)).toBeInTheDocument();

    request.resolve(true);
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).toHaveAttribute("aria-checked", "true");
    expect(
      screen.queryByText(/checking the current os setting/i),
    ).not.toBeInTheDocument();
  });

  it("renders a verified disabled state once the OS read succeeds with false", async () => {
    mockedIsAutostartEnabled.mockResolvedValueOnce(false);

    const { container } = renderSettings();
    // Settings uses the full width like every other page: no capped column.
    expect(container.querySelector('[class*="max-w-[760px]"]')).toBeNull();

    const control = screen.getByRole("switch", { name: /launch at login/i });
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).toHaveAttribute("aria-checked", "false");
  });

  it("shows unavailable/retry feedback on a failed read and restores the real state on retry", async () => {
    const user = userEvent.setup();
    mockedIsAutostartEnabled.mockRejectedValueOnce(new Error("boom"));

    renderSettings();

    const control = screen.getByRole("switch", { name: /launch at login/i });
    await waitFor(() =>
      expect(screen.getByText(/couldn't read the os setting/i)).toBeInTheDocument(),
    );
    // A failed read must never be presented as a verified Off state.
    expect(control).toBeDisabled();
    const row = screen.getByText("Launch at login").closest("label");
    expect(row).not.toBeNull();
    expect(within(row!).getByRole("button", { name: /retry/i })).toBeInTheDocument();

    // A successful retry restores the real enabled/disabled state.
    mockedIsAutostartEnabled.mockResolvedValueOnce(true);
    await user.click(within(row!).getByRole("button", { name: /retry/i }));

    await waitFor(() => expect(control).toBeEnabled());
    expect(control).toHaveAttribute("aria-checked", "true");
    expect(screen.queryByText(/couldn't read the os setting/i)).not.toBeInTheDocument();
  });
});

describe("SettingsView HTTP endpoint", () => {
  it("shows an endpoint waiting for the keyring as locked, and Retry starts it", async () => {
    const stopped = { running: false, port: null, url: null, token: null };
    vi.mocked(httpBridgeStatus).mockResolvedValueOnce({
      ...stopped,
      keyringLocked: true,
    });
    vi.mocked(retryHttpBridge).mockResolvedValueOnce({
      running: true,
      port: 8765,
      url: "http://localhost:8765",
      token: "bridge-token",
      keyringLocked: false,
    });
    const user = userEvent.setup();
    renderSettings("connections");

    expect(await screen.findByText("Keyring locked")).toBeInTheDocument();
    expect(
      screen.getByText(/Unlock your keyring, then choose Retry\./),
    ).toBeInTheDocument();
    // Still on: the switch shows the saved setting, not whether it runs yet.
    expect(screen.getByRole("switch", { name: /Open WebUI/ })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(retryHttpBridge).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Retry" }));

    expect(await screen.findByText("http://localhost:8765")).toBeInTheDocument();
    expect(retryHttpBridge).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Keyring locked")).not.toBeInTheDocument();
  });
});

describe("SettingsView HTTP endpoint waiting for the keyring", () => {
  it("turns it off from the switch, without starting it", async () => {
    vi.mocked(startHttpBridge).mockClear();
    vi.mocked(stopHttpBridge).mockClear();
    vi.mocked(retryHttpBridge).mockClear();
    const stopped = { running: false, port: null, url: null, token: null };
    vi.mocked(httpBridgeStatus).mockResolvedValueOnce({
      ...stopped,
      keyringLocked: true,
    });
    vi.mocked(stopHttpBridge).mockResolvedValueOnce({ ...stopped, keyringLocked: false });
    const user = userEvent.setup();
    renderSettings("connections");

    const toggle = await screen.findByRole("switch", { name: /Open WebUI/ });
    expect(toggle).toHaveAttribute("aria-checked", "true");
    await user.click(toggle);

    await waitFor(() => expect(toggle).toHaveAttribute("aria-checked", "false"));
    expect(stopHttpBridge).toHaveBeenCalledTimes(1);
    expect(startHttpBridge).not.toHaveBeenCalled();
    expect(retryHttpBridge).not.toHaveBeenCalled();
    expect(screen.queryByText("Keyring locked")).not.toBeInTheDocument();
  });
});

describe("SettingsView HTTP endpoint status reads", () => {
  it("keeps a finished Retry when an older status read answers after it", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const stopped = { running: false, port: null, url: null, token: null };
      let pollStarted = false;
      let answerPoll: (
        status: typeof stopped & { keyringLocked: boolean },
      ) => void = () => {};
      vi.mocked(httpBridgeStatus)
        .mockResolvedValueOnce({ ...stopped, keyringLocked: true })
        .mockImplementationOnce(
          () =>
            new Promise((resolve) => {
              pollStarted = true;
              answerPoll = resolve;
            }),
        );
      vi.mocked(retryHttpBridge).mockResolvedValueOnce({
        running: true,
        port: 8765,
        url: "http://localhost:8765",
        token: "bridge-token",
        keyringLocked: false,
      });
      const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
      renderSettings("connections");

      expect(await screen.findByText("Keyring locked")).toBeInTheDocument();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(3000);
      });
      await waitFor(() => expect(pollStarted).toBe(true));

      await user.click(screen.getByRole("button", { name: "Retry" }));
      expect(await screen.findByText("http://localhost:8765")).toBeInTheDocument();

      // The poll that started before Retry answers last, with the old state.
      await act(async () => {
        answerPoll({ ...stopped, keyringLocked: true });
      });
      expect(screen.getByText("http://localhost:8765")).toBeInTheDocument();
      expect(screen.queryByText("Keyring locked")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("SettingsView restart check", () => {
  it("shows an error toast when the old-gateway check fails", async () => {
    mockedClientsNeedingRestart.mockRejectedValue(new Error("backend down"));
    renderSettings("connections");

    await waitFor(() => {
      expect(mockedToastError).toHaveBeenCalledWith(
        "Couldn't check for apps using an old gateway",
      );
    });
  });

  it("retries the check from the error panel", async () => {
    mockedClientsNeedingRestart
      .mockRejectedValueOnce(new Error("backend down"))
      .mockResolvedValueOnce([{ client: "Codex", gateway: "old", clientPid: 1234 }]);
    const user = userEvent.setup();
    renderSettings("connections");

    const retry = await screen.findByRole("button", {
      name: "Retry checking for old gateway",
    });
    await user.click(retry);

    await waitFor(() => {
      expect(
        screen.getByText(/1 app is still launching an old gateway/i),
      ).toBeInTheDocument();
    });
    expect(
      screen.queryByRole("button", { name: "Retry checking for old gateway" }),
    ).not.toBeInTheDocument();
  });

  it("clears the error panel when Stop old gateways answers the same question", async () => {
    // A successful run IS a fresh answer to "which apps need a restart", so
    // leaving the failure panel up would say the check failed directly above
    // the check's own result.
    mockedClientsNeedingRestart.mockRejectedValue(new Error("backend down"));
    mockedStopStaleGateways.mockResolvedValue({
      killed: [],
      failed: [],
      needsRestart: [{ client: "Codex", gateway: "old", clientPid: 1234 }],
    });
    const user = userEvent.setup();
    renderSettings("connections");

    await screen.findByRole("button", { name: "Retry checking for old gateway" });
    await user.click(screen.getByRole("button", { name: "Run" }));

    await waitFor(() => {
      expect(
        screen.queryByRole("button", { name: "Retry checking for old gateway" }),
      ).not.toBeInTheDocument();
    });
    expect(
      screen.getByText(/1 app is still launching an old gateway/i),
    ).toBeInTheDocument();
  });
});

it("shows protections kept from 1.x and drops them on request", async () => {
  const user = userEvent.setup();
  const onRegistryChange = vi.fn();
  vi.mocked(setSafetyLevel).mockResolvedValueOnce({ ...registry, safetyLevel: "off" });
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{
          ...registry,
          safetyLevel: "off",
          keptV1Safety: { blockOnInjection: true },
        }}
        onRegistryChange={onRegistryChange}
      />
    </ThemeProvider>,
  );
  expect(
    screen.getByText(
      /Kept from 1.x: Toolport also blocks results that look like prompt injection./,
    ),
  ).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Use standard Off" }));
  expect(setSafetyLevel).toHaveBeenCalledWith("off");
  await waitFor(() =>
    expect(onRegistryChange).toHaveBeenCalledWith(
      expect.objectContaining({ safetyLevel: "off", keptV1Safety: undefined }),
    ),
  );
});

it("carries the switches a level rewrites, so Strict to Ask unhides destructive tools", async () => {
  const user = userEvent.setup();
  const onRegistryChange = vi.fn();
  const strict = {
    ...registry,
    safetyLevel: "strict" as const,
    denyDestructive: true,
    quarantineOnDrift: true,
    blockOnInjection: true,
    humanApproval: true,
    confirmDestructive: true,
  };
  vi.mocked(setSafetyLevel).mockResolvedValueOnce({
    ...strict,
    safetyLevel: "ask",
    denyDestructive: false,
    quarantineOnDrift: false,
    blockOnInjection: false,
    confirmDestructive: false,
  });
  render(
    <ThemeProvider>
      <SettingsView page="safety" registry={strict} onRegistryChange={onRegistryChange} />
    </ThemeProvider>,
  );
  await user.click(screen.getByRole("radio", { name: "Ask" }));
  expect(setSafetyLevel).toHaveBeenCalledWith("ask");
  await waitFor(() =>
    expect(onRegistryChange).toHaveBeenCalledWith(
      expect.objectContaining({
        safetyLevel: "ask",
        denyDestructive: false,
        quarantineOnDrift: false,
        blockOnInjection: false,
        humanApproval: true,
        confirmDestructive: false,
      }),
    ),
  );
});

it("selects and persists one safety level", async () => {
  const user = userEvent.setup();
  const onRegistryChange = vi.fn();
  vi.mocked(setSafetyLevel).mockResolvedValueOnce({ ...registry, safetyLevel: "strict" });
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{ ...registry, safetyLevel: "ask" }}
        onRegistryChange={onRegistryChange}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("ask") })).toBeChecked();
  await user.click(screen.getByRole("radio", { name: "Strict" }));
  expect(setSafetyLevel).toHaveBeenCalledWith("strict");
  await waitFor(() =>
    expect(onRegistryChange).toHaveBeenCalledWith({ ...registry, safetyLevel: "strict" }),
  );
  expect(
    screen.queryByRole("switch", { name: /block destructive tools/i }),
  ).not.toBeInTheDocument();
});

it.each([
  ["ask", "off"],
  ["strict", "off"],
  ["strict", "ask"],
] as const)("shows the %s team floor and rejects selecting %s", async (floor, below) => {
  const user = userEvent.setup();
  vi.mocked(setSafetyLevel).mockReset();
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{ ...registry, safetyLevel: "off", teamMinSafetyLevel: floor }}
        onRegistryChange={vi.fn()}
      />
    </ThemeProvider>,
  );
  const control = screen.getByRole("radio", { name: levelName(floor) });
  expect(control).toBeChecked();
  expect(
    screen.getByRole("radio", { name: below === "off" ? "Off" : "Ask" }),
  ).toBeDisabled();
  await user.click(screen.getByRole("radio", { name: levelName(below) }));
  expect(control).toBeChecked();
  expect(setSafetyLevel).not.toHaveBeenCalled();
  expect(
    screen.getByText(
      `Team minimum safety level: ${floor === "ask" ? "Ask" : "Strict"}. Choices below this floor are unavailable.`,
    ),
  ).toBeInTheDocument();
});

it("uses legacy approval as an Ask floor without hiding the Strict choice", () => {
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{
          ...registry,
          safetyLevel: "off",
          teamMinSafetyLevel: "off",
          teamForcedHumanApproval: true,
        }}
        onRegistryChange={vi.fn()}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("ask") })).toBeChecked();
  expect(screen.getByRole("radio", { name: "Off" })).toBeDisabled();
  expect(screen.getByRole("radio", { name: "Strict" })).not.toBeDisabled();
});

it("independent team flags leave Off selected and all levels available", () => {
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{
          ...registry,
          safetyLevel: "off",
          teamForcedDenyDestructive: true,
          teamForcedQuarantineOnDrift: true,
          teamForcedBlockOnInjection: true,
        }}
        onRegistryChange={vi.fn()}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("off") })).toBeChecked();
  expect(screen.getByRole("radio", { name: "Off" })).not.toBeDisabled();
  expect(
    screen.getByText(/Team also enforces: quarantine on drift, block on injection/),
  ).toBeInTheDocument();
  expect(screen.queryByText(/Team minimum safety level/)).not.toBeInTheDocument();
});

it("keeps a stronger member choice when the team lowers its floor", () => {
  const change = vi.fn();
  const { rerender } = render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{ ...registry, safetyLevel: "strict", teamMinSafetyLevel: "ask" }}
        onRegistryChange={change}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("strict") })).toBeChecked();
  rerender(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{ ...registry, safetyLevel: "strict", teamMinSafetyLevel: "off" }}
        onRegistryChange={change}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("strict") })).toBeChecked();
  expect(screen.getByRole("radio", { name: "Off" })).not.toBeDisabled();
});

it("shows Code Mode on by default and persists the opt-out", async () => {
  const user = userEvent.setup();
  const onRegistryChange = vi.fn();
  const absent = { ...registry, codeMode: undefined };
  vi.mocked(setCodeMode).mockReset();
  vi.mocked(setCodeMode).mockResolvedValueOnce({ ...absent, codeMode: false });
  render(
    <ThemeProvider>
      <SettingsView page="tools" registry={absent} onRegistryChange={onRegistryChange} />
    </ThemeProvider>,
  );
  expect(screen.queryByText("Advanced")).not.toBeInTheDocument();
  const control = screen.getByRole("switch", { name: /code mode/i });
  expect(control).toBeChecked();
  await user.click(control);
  expect(setCodeMode).toHaveBeenCalledWith(false);
  await waitFor(() =>
    expect(onRegistryChange).toHaveBeenCalledWith({ ...absent, codeMode: false }),
  );
});

it("keeps an explicit Code Mode opt-out off", () => {
  render(
    <ThemeProvider>
      <SettingsView
        page="tools"
        registry={{ ...registry, codeMode: false }}
        onRegistryChange={vi.fn()}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("switch", { name: /code mode/i })).not.toBeChecked();
});

it("keeps Code Mode off while the registry is unavailable", () => {
  render(
    <ThemeProvider>
      <SettingsView page="tools" registry={null} onRegistryChange={vi.fn()} />
    </ThemeProvider>,
  );
  expect(screen.getByRole("switch", { name: /code mode/i })).not.toBeChecked();
});

describe("SettingsView setting merges", () => {
  it("keeps concurrent successful setting responses from reverting each other", async () => {
    const user = userEvent.setup();
    const onRegistryChange = vi.fn();
    const piiRequest = deferred<Registry>();
    const codeModeRequest = deferred<Registry>();
    mockedSetPiiRedaction.mockReset();
    mockedSetCodeMode.mockReset();
    mockedSetPiiRedaction.mockReturnValueOnce(piiRequest.promise);
    mockedSetCodeMode.mockReturnValueOnce(codeModeRequest.promise);

    const { rerender } = render(
      <ThemeProvider>
        <SettingsView
          page="safety"
          registry={registry}
          onRegistryChange={onRegistryChange}
        />
      </ThemeProvider>,
    );

    const piiControl = screen.getByRole("switch", {
      name: /hide personal data from the model/i,
    });
    const safetyControl = screen.getByRole("radio", { name: "Off" });

    await user.click(piiControl);
    expect(mockedSetPiiRedaction).toHaveBeenCalledWith(true);
    expect(piiControl).toBeDisabled();

    expect(safetyControl).toBeEnabled();

    rerender(
      <ThemeProvider>
        <SettingsView
          page="tools"
          registry={registry}
          onRegistryChange={onRegistryChange}
        />
      </ThemeProvider>,
    );
    const codeModeControl = screen.getByRole("switch", { name: /code mode/i });
    await user.click(codeModeControl);
    expect(mockedSetCodeMode).toHaveBeenCalledWith(false);
    expect(codeModeControl).toBeDisabled();

    // Resolve the later request first, then return a stale Hide-personal-data snapshot
    // that still has Code Mode enabled. Each response must update only the setting it
    // owns, so the stale snapshot must not turn Code Mode back on.
    const codeModeOff = { ...registry, codeMode: false };
    codeModeRequest.resolve(codeModeOff);
    await waitFor(() => expect(codeModeControl).toBeEnabled());
    expect(onRegistryChange).toHaveBeenCalledWith(codeModeOff);

    const piiOn = { ...registry, codeMode: true, piiRedaction: true };
    rerender(
      <ThemeProvider>
        <SettingsView
          page="safety"
          registry={registry}
          onRegistryChange={onRegistryChange}
        />
      </ThemeProvider>,
    );
    piiRequest.resolve(piiOn);
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: /hide personal data/i })).toBeEnabled(),
    );
    expect(onRegistryChange).toHaveBeenLastCalledWith({
      ...registry,
      codeMode: false,
      piiRedaction: true,
    });
    expect(screen.getByRole("radio", { name: "Off" })).toBeEnabled();
  });
});

it("keeps access sets and folder routing under Access and changes the default explicitly", async () => {
  const user = userEvent.setup();
  const onChange = vi.fn();
  const pinned = { ...registry, version: 3, defaultAccessProfileId: "default" };
  vi.mocked(setDefaultAccess).mockResolvedValue({
    ...pinned,
    defaultAccessProfileId: null,
  });
  render(
    <ThemeProvider>
      <SettingsView page="access" registry={pinned} onRegistryChange={onChange} />
    </ThemeProvider>,
  );
  const access = screen.getByRole("region", { name: "access" });
  expect(within(access).getByText("Access sets")).toBeInTheDocument();
  expect(within(access).getByText(/folder routing/i)).toBeInTheDocument();

  await user.click(screen.getByRole("combobox", { name: "Default access" }));
  await user.click(await screen.findByRole("option", { name: "All enabled servers" }));
  await waitFor(() => expect(setDefaultAccess).toHaveBeenCalledWith(null));
  expect(onChange).toHaveBeenCalledWith(
    expect.objectContaining({ defaultAccessProfileId: null }),
  );
});

it("shows server permissions immediately for an empty access set", () => {
  const empty = {
    ...registry,
    version: 3,
    profiles: [{ id: "empty", name: "Empty set", enabledServerIds: [] }],
  };
  render(
    <ThemeProvider>
      <SettingsView page="access" registry={empty} onRegistryChange={vi.fn()} />
    </ThemeProvider>,
  );
  expect(screen.getByText("Empty set", { selector: "span" })).toBeVisible();
  expect(screen.getByRole("switch", { name: /GitHub/ })).not.toBeChecked();
  // A server outside the set has nothing to scope.
  expect(
    screen.queryByRole("button", { name: /Choose tools for GitHub/ }),
  ).not.toBeInTheDocument();
});

it("names what uses an access set and deletes it only after confirmation", async () => {
  const user = userEvent.setup();
  const onChange = vi.fn();
  const scoped: Registry = {
    ...registry,
    version: 3,
    defaultAccessProfileId: "default",
    profiles: [
      ...registry.profiles,
      { id: "billing", name: "Billing", enabledServerIds: ["github"] },
      { id: "spare", name: "Spare", enabledServerIds: [] },
    ],
    clientScopes: { cursor: "Billing", codex: "default" },
    folderProfiles: [{ path: "/work/invoices", profile: "billing" }],
  };
  vi.mocked(deleteProfile).mockResolvedValue({ ...scoped, profiles: registry.profiles });
  render(
    <ThemeProvider>
      <SettingsView page="access" registry={scoped} onRegistryChange={onChange} />
    </ThemeProvider>,
  );
  const deletes = screen.getAllByRole("button", { name: "Delete access set" });
  // The default set cannot be deleted; Billing can.
  expect(deletes[0]).toBeDisabled();
  await user.click(deletes[1]);
  const dialog = await screen.findByRole("dialog");
  expect(within(dialog).getByText("Delete Billing?")).toBeInTheDocument();
  expect(
    within(dialog).getByText(/Used by cursor, \/work\/invoices\./),
  ).toBeInTheDocument();
  expect(deleteProfile).not.toHaveBeenCalled();

  await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
  expect(deleteProfile).not.toHaveBeenCalled();

  // A set nothing uses says so.
  await user.click(deletes[2]);
  const spare = await screen.findByRole("dialog");
  expect(within(spare).getByText("Delete Spare?")).toBeInTheDocument();
  expect(
    within(spare).getByText("No client or project folder uses it. This can't be undone."),
  ).toBeInTheDocument();
  await user.click(within(spare).getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());

  await user.click(deletes[1]);
  await user.click(
    within(await screen.findByRole("dialog")).getByRole("button", {
      name: "Delete access set",
    }),
  );
  await waitFor(() => expect(deleteProfile).toHaveBeenCalledWith("billing"));
  expect(onChange).toHaveBeenCalledWith(
    expect.objectContaining({ profiles: registry.profiles }),
  );
});

it("shows a managed HTTP client as managed instead of offering Revoke", async () => {
  vi.mocked(httpBridgeStatus).mockResolvedValueOnce({
    running: true,
    port: 8765,
    url: "http://localhost:8765",
    token: "bridge-token",
    keyringLocked: false,
  });
  const withClients: Registry = {
    ...registry,
    httpClients: [
      { id: "client:cursor", label: "Cursor", tokenSha256: "a", profile: "" },
      { id: "webui", label: "Open WebUI", tokenSha256: "b", profile: "" },
    ],
  };
  render(
    <ThemeProvider>
      <SettingsView page="access" registry={withClients} onRegistryChange={vi.fn()} />
    </ThemeProvider>,
  );
  expect(await screen.findByText("Managed client")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: "Revoke Cursor" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Revoke Open WebUI" })).toBeInTheDocument();
});

describe("Remove Toolport from all clients", () => {
  beforeEach(() => {
    vi.mocked(disconnectAllClients).mockReset();
    vi.mocked(getRegistry).mockReset();
    vi.mocked(toastError).mockClear();
  });

  it("keeps removal results when refreshing the registry fails", async () => {
    const user = userEvent.setup();
    vi.mocked(disconnectAllClients).mockResolvedValue([
      { clientId: "codex", path: "/fixture/config.toml", dryRun: false, error: null },
    ]);
    vi.mocked(getRegistry).mockRejectedValue(new Error("refresh failed"));
    renderSettings("help");
    await user.click(
      screen.getByRole("button", { name: "Remove Toolport from all clients" }),
    );
    await user.click(
      within(screen.getByRole("dialog")).getByRole("button", {
        name: "Remove from all clients",
      }),
    );
    await screen.findByText("codex: Client configuration restored");
    await waitFor(() =>
      expect(toastError).toHaveBeenCalledWith(
        "Client removal finished, but could not refresh settings: Error: refresh failed",
      ),
    );
  });

  it("requires confirmation and reports a partial failure per client", async () => {
    const user = userEvent.setup();
    vi.mocked(disconnectAllClients).mockResolvedValue([
      { clientId: "codex", path: "/fixture/config.toml", dryRun: false, error: null },
      {
        clientId: "cursor",
        path: "/fixture/mcp.json",
        dryRun: false,
        error: "Client config conflict",
      },
    ]);
    vi.mocked(getRegistry).mockResolvedValue(registry);
    renderSettings("help");
    await user.click(
      screen.getByRole("button", { name: "Remove Toolport from all clients" }),
    );
    const dialog = screen.getByRole("dialog");
    expect(disconnectAllClients).not.toHaveBeenCalled();
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(disconnectAllClients).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "Remove Toolport from all clients" }),
    );
    await user.click(
      within(screen.getByRole("dialog")).getByRole("button", {
        name: "Remove from all clients",
      }),
    );
    await screen.findByText("codex: Client configuration restored");
    expect(screen.getByText("cursor: Client config conflict")).toBeInTheDocument();
    expect(disconnectAllClients).toHaveBeenCalledTimes(1);
  });
});

it.each([
  [3, undefined, "ask"],
  [3, "off", "off"],
  [1, undefined, "off"],
] as const)(
  "matches backend defaults for registry v%s and safety %s",
  (version, safetyLevel, expected) => {
    render(
      <ThemeProvider>
        <SettingsView
          page="safety"
          registry={{ ...registry, version, safetyLevel }}
          onRegistryChange={vi.fn()}
        />
      </ThemeProvider>,
    );
    expect(screen.getByRole("radio", { name: levelName(expected) })).toBeChecked();
    expect(
      screen.getByText(
        new RegExp(`Safety is set to ${expected === "ask" ? "Ask" : "Off"}`),
      ),
    ).toBeInTheDocument();
  },
);

it("shows a team's Ask minimum even when the member chose Off", () => {
  render(
    <ThemeProvider>
      <SettingsView
        page="safety"
        registry={{
          ...registry,
          version: 3,
          safetyLevel: "off",
          teamMinSafetyLevel: "ask",
        }}
        onRegistryChange={vi.fn()}
      />
    </ThemeProvider>,
  );
  expect(screen.getByRole("radio", { name: levelName("ask") })).toBeChecked();
  expect(
    screen.getByText(/Destructive calls need your approval before they run/),
  ).toBeInTheDocument();
});

function levelName(level: string) {
  return level === "off" ? "Off" : level === "ask" ? "Ask" : "Strict";
}
it.each([
  "general",
  "tools",
  "safety",
  "access",
  "connections",
  "help",
] as SettingsSubpage[])("shows only the %s settings page", (page) => {
  renderSettings(page);
  expect(screen.getAllByRole("region")).toHaveLength(1);
  expect(screen.getByRole("region", { name: page })).toBeInTheDocument();
  expect(document.querySelector("details")).toBeNull();
});

describe("SettingsView explicit data removal", () => {
  beforeEach(() => {
    vi.mocked(dataRemovalPlan).mockReset();
    vi.mocked(removeToolportData).mockReset();
    vi.mocked(disconnectAllClients).mockClear();
  });

  it("shows an ownership error before confirmation or removal", async () => {
    const error =
      "Credential ownership inventory for /fixture/Toolport-dev/registry.json: unreadable";
    vi.mocked(dataRemovalPlan).mockRejectedValue(error);
    const user = userEvent.setup();
    renderSettings("help");
    await user.click(screen.getByRole("button", { name: "Remove Toolport data" }));
    await waitFor(() =>
      expect(mockedToastError).toHaveBeenCalledWith(
        `Could not prepare data removal: ${error}`,
      ),
    );
    expect(
      screen.queryByRole("dialog", { name: "Remove Toolport data?" }),
    ).not.toBeInTheDocument();
    expect(removeToolportData).not.toHaveBeenCalled();
    expect(disconnectAllClients).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Remove Toolport data" })).toBeVisible();
  });

  it("lists resources and the report path, and requires confirmation", async () => {
    vi.mocked(dataRemovalPlan).mockResolvedValue({
      dataDir: "/fixture/Toolport",
      resources: [
        "All contents of /fixture/Toolport",
        "keychain:conduit-mcp",
        "/fixture/autostart/Toolport.desktop",
      ],
      reportPath: "/fixture/Toolport-removal-report.json",
    });
    vi.mocked(removeToolportData).mockResolvedValue();
    const user = userEvent.setup();
    renderSettings("help");
    await user.click(screen.getByRole("button", { name: "Remove Toolport data" }));
    const dialog = await screen.findByRole("dialog", { name: "Remove Toolport data?" });
    expect(within(dialog).getByText("All contents of /fixture/Toolport")).toBeVisible();
    expect(within(dialog).getByText("keychain:conduit-mcp")).toBeVisible();
    expect(within(dialog).getByText("/fixture/autostart/Toolport.desktop")).toBeVisible();
    expect(removeToolportData).not.toHaveBeenCalled();
    await user.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(removeToolportData).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Remove Toolport data" }));
    await user.click(screen.getByRole("button", { name: "Close and remove data" }));
    expect(removeToolportData).toHaveBeenCalledWith(
      "/fixture/Toolport-removal-report.json",
    );
  });
});

it("shows the current unresolved baseline warning with its time", async () => {
  const detail =
    "Toolport could not read the integrity baseline. Safety is Off. Definition reviews recorded only in the unreadable baseline cannot be recovered.";
  const ts = 1791790000000;
  vi.mocked(getBaselineNotice).mockResolvedValueOnce({ ts, detail });
  renderSettings("safety");
  expect(
    await screen.findByText(
      `Last baseline warning: ${new Date(ts).toLocaleString()}: ${detail}`,
    ),
  ).toBeInTheDocument();
  expect(screen.queryByText("Quarantined tools")).not.toBeInTheDocument();
});

it("does not show a resolved or other-profile baseline warning", async () => {
  vi.mocked(getBaselineNotice).mockResolvedValue(null);
  renderSettings("safety");
  await waitFor(() => expect(getBaselineNotice).toHaveBeenCalled());
  expect(screen.queryByText(/Last baseline warning/)).not.toBeInTheDocument();
});

it.each([{ activeProfileId: "other" }, { safetyLevel: "ask" as const }])(
  "hides a prior baseline notice when the profile or safety level changes: %o",
  async (change) => {
    vi.mocked(getBaselineNotice)
      .mockReset()
      .mockRejectedValue(new Error("Notice read failed"))
      .mockResolvedValueOnce({ ts: 123, detail: "Prior profile and policy warning" });
    const view = (settings: Registry) => (
      <ThemeProvider>
        <SettingsView page="safety" registry={settings} onRegistryChange={vi.fn()} />
      </ThemeProvider>
    );
    const rendered = render(view(registry));
    expect(await screen.findByText(/Last baseline warning/)).toBeInTheDocument();
    rendered.rerender(view({ ...registry, ...change }));
    expect(screen.queryByText(/Last baseline warning/)).not.toBeInTheDocument();
  },
);
