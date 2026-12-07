import { ImportReviewDialog } from "./ImportReviewDialog";
import { describe, it, expect, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  runsShell,
  isPrivateHostUrl,
  needsTeamEnableReview,
  sameReviewedDefinition,
} from "@/lib/importReview";
import type { ReviewedFields } from "@/lib/importReview";
import type { ImportItem } from "@/lib/types";

function items(): ImportItem[] {
  return [
    {
      key: "a",
      name: "stripe",
      transport: "stdio",
      command: "npx",
      args: ["stripe-mcp"],
      url: null,
      isNew: true,
    },
    {
      key: "b",
      name: "linear",
      transport: "http",
      command: null,
      args: [],
      url: "https://mcp.linear.app/mcp",
      isNew: true,
    },
    {
      key: "c",
      name: "shellsrv",
      transport: "stdio",
      command: "bash",
      args: ["-c", "echo hi"],
      url: null,
      isNew: true,
    },
  ];
}

function renderDialog(overrides: Partial<Parameters<typeof ImportReviewDialog>[0]> = {}) {
  const onConfirm = vi.fn();
  const onOpenChange = vi.fn();
  render(
    <ImportReviewDialog
      open
      items={items()}
      onConfirm={onConfirm}
      onOpenChange={onOpenChange}
      {...overrides}
    />,
  );
  return { onConfirm, onOpenChange };
}

describe("ImportReviewDialog", () => {
  it("names variables omitted from a remote import", () => {
    renderDialog({
      items: [
        {
          key: "remote",
          name: "example",
          transport: "http",
          command: null,
          args: [],
          url: "https://example.com/mcp",
          isNew: true,
          skippedEnv: ["OTHER_KEY", "REGION"],
        },
      ],
    });
    expect(screen.getByText(/Not imported: OTHER_KEY, REGION/)).toBeVisible();
  });

  it("names the saved name and marks unsupported servers for review", () => {
    renderDialog({
      items: [
        { ...items()[1], name: "github (2)", sourceName: "github" },
        {
          ...items()[0],
          name: "stripe (2)",
          sourceName: "stripe",
          unsupported: "Custom headers stay native",
        },
      ],
    });
    expect(screen.getByText("github")).toBeVisible();
    expect(screen.getByText("Import as github (2)")).toBeVisible();
    expect(screen.queryByText("github (2)")).toBeNull();
    expect(screen.getAllByText("New")).toHaveLength(1);
    expect(screen.getByText("Needs review")).toBeVisible();
    expect(screen.getByText("Unsupported: Custom headers stay native")).toBeVisible();
    // Not imported, so no destination name.
    expect(screen.queryByText("Import as stripe (2)")).toBeNull();
  });

  it("discloses changed settings on existing servers", () => {
    renderDialog({
      items: [
        { ...items()[0], isNew: false, updates: ["Environment", "Launch settings"] },
      ],
    });
    expect(screen.getByText("Updates existing server")).toBeVisible();
    expect(screen.getByText("Changes: Environment, Launch settings")).toBeVisible();
  });

  it("blocks migration only for selected missing required values", async () => {
    renderDialog({
      items: [
        {
          ...items()[0],
          name: "Calendar",
          credentials: [{ key: "PAT", secret: true, present: false, required: true }],
        },
      ],
      requireCredentials: true,
      confirmLabel: "Connect",
    });
    expect(screen.getByRole("button", { name: "Connect" })).toBeDisabled();
    // A long key wraps instead of running out of the dialog, as in GTK.
    expect(screen.getByText("Enter PAT or deselect Calendar")).toHaveClass(
      "[overflow-wrap:anywhere]",
    );
    expect(screen.getByText("Enter PAT or deselect Calendar")).toBeVisible();
    await userEvent.click(screen.getByText("Calendar credentials and settings"));
    expect(screen.getByText(/Keep PAT in keychain/).closest("label")).toHaveClass(
      "min-w-0",
      "flex-1",
      "[overflow-wrap:anywhere]",
    );
    await userEvent.click(screen.getByRole("button", { name: "Enter value" }));
    await userEvent.type(screen.getByLabelText("PAT"), "synthetic");
    await userEvent.click(screen.getByRole("button", { name: "Use for connection" }));
    expect(screen.getByRole("button", { name: "Connect" })).toBeEnabled();
  });

  it("gives disclosures and server cards the same hover and focus ring as buttons", () => {
    renderDialog({
      items: [
        {
          ...items()[0],
          name: "Calendar",
          credentials: [{ key: "PAT", secret: true, present: false, required: true }],
        },
      ],
      details: "Config: /fixture/config",
      requireCredentials: true,
    });
    const toggles = [
      screen.getByText("Details"),
      screen.getByText("Calendar credentials and settings"),
      screen.getByRole("button", { name: /Calendar/ }),
    ];
    for (const toggle of toggles) {
      expect(toggle).toHaveClass("focus-visible:ring-3", "focus-visible:ring-ring/50");
      expect(toggle.className).toMatch(/(^|\s)hover:bg-muted/);
    }
  });

  it("permits optional missing values and add flows", async () => {
    renderDialog({
      items: [
        {
          ...items()[0],
          credentials: [{ key: "PAT", secret: true, present: false, required: false }],
        },
      ],
      requireCredentials: true,
      confirmLabel: "Connect",
    });
    expect(screen.getByRole("button", { name: "Connect" })).toBeEnabled();
    await userEvent.click(screen.getByText("stripe credentials and settings"));
    expect(screen.getAllByText("Optional")).toHaveLength(2);
    expect(screen.queryByText("Missing")).not.toBeInTheDocument();
  });

  it("allows deselection of a missing required server", async () => {
    renderDialog({
      items: [
        {
          ...items()[0],
          credentials: [{ key: "PAT", secret: true, present: false, required: true }],
        },
      ],
      requireCredentials: true,
      allowEmpty: true,
      confirmLabel: "Connect",
    });
    await userEvent.click(screen.getByRole("button", { name: /stripe/ }));
    expect(screen.getByRole("button", { name: "Connect" })).toBeEnabled();
  });

  it("starts with every server selected and confirms them all", async () => {
    const { onConfirm } = renderDialog();
    // Button label reflects the full selection.
    await userEvent.click(screen.getByRole("button", { name: /import 3 servers/i }));
    expect(onConfirm).toHaveBeenCalledTimes(1);
    expect(new Set(onConfirm.mock.calls[0][0])).toEqual(new Set(["a", "b", "c"]));
  });

  it("keeps missing credentials in memory for the reviewed connection", async () => {
    const { onConfirm } = renderDialog({
      items: [
        {
          ...items()[0],
          credentials: [{ key: "TOKEN", secret: true, present: false, required: true }],
        },
      ],
    });
    expect(screen.getAllByText("Missing")).toHaveLength(1);
    await userEvent.click(screen.getByText("stripe credentials and settings"));
    await userEvent.click(screen.getByRole("button", { name: "Enter value" }));
    await userEvent.type(screen.getByLabelText("TOKEN"), "synthetic-secret");
    await userEvent.click(screen.getByRole("button", { name: "Use for connection" }));
    await userEvent.click(screen.getByRole("button", { name: /import 1 server/i }));
    expect(onConfirm).toHaveBeenCalledWith(
      ["a"],
      { stripe: { TOKEN: true } },
      { stripe: { TOKEN: "synthetic-secret" } },
    );
  });

  it("exposes each server row as a pressed toggle", async () => {
    renderDialog();
    const stripe = screen.getByRole("button", { name: /stripe/i });

    expect(stripe).toHaveAttribute("aria-pressed", "true");
    await userEvent.click(stripe);
    expect(stripe).toHaveAttribute("aria-pressed", "false");
  });

  it("excludes a server from the confirm payload after it's deselected", async () => {
    const { onConfirm } = renderDialog();
    // Toggle "linear" off by clicking its row.
    await userEvent.click(screen.getByText("linear"));
    expect(screen.getByRole("button", { name: /import 2 servers/i })).toBeEnabled();
    await userEvent.click(screen.getByRole("button", { name: /import 2 servers/i }));
    expect(onConfirm).toHaveBeenCalledWith(expect.arrayContaining(["a", "c"]));
    expect(onConfirm.mock.calls[0][0]).not.toContain("b");
  });

  it("puts Cancel then the confirm together in the right-aligned footer", () => {
    renderDialog();
    const cancel = screen.getByRole("button", { name: "Cancel" });
    const confirm = screen.getByRole("button", { name: /Import 3 servers/ });
    const footer = cancel.closest('[data-slot="dialog-footer"]');
    expect(footer).not.toBeNull();
    expect(footer).toHaveClass("justify-end");
    expect(footer).not.toHaveClass("justify-between");
    expect(confirm.closest('[data-slot="dialog-footer"]')).toBe(footer);
    expect(
      cancel.compareDocumentPosition(confirm) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("disables import when nothing is selected", async () => {
    renderDialog();
    for (const name of ["stripe", "linear", "shellsrv"]) {
      await userEvent.click(screen.getByText(name));
    }
    const cta = screen.getByRole("button", { name: /select a server/i });
    expect(cta).toBeDisabled();
  });

  it("cancel dismisses without confirming", async () => {
    const { onConfirm, onOpenChange } = renderDialog();
    await userEvent.click(screen.getByRole("button", { name: /cancel/i }));
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(onConfirm).not.toHaveBeenCalled();
  });

  it("flags a shell-command server so the user can't import it blindly", () => {
    renderDialog();
    expect(screen.getByText(/runs a shell command/i)).toBeInTheDocument();
  });

  it("renders nothing when closed", () => {
    const { container } = render(
      <ImportReviewDialog
        open={false}
        items={items()}
        onConfirm={vi.fn()}
        onOpenChange={vi.fn()}
      />,
    );
    expect(container).toBeEmptyDOMElement();
  });
});

describe("runsShell", () => {
  it.each([
    // Bare shell names.
    ["sh", true],
    ["bash", true],
    ["zsh", true],
    ["fish", true],
    ["cmd", true],
    ["powershell", true],
    ["pwsh", true],
    // Case-insensitive, and Windows .exe suffix is stripped.
    ["BASH", true],
    ["powershell.exe", true],
    // Full paths, both separators; backslashes are normalized.
    ["/bin/sh", true],
    ["/usr/bin/env", false],
    ["C:\\Windows\\System32\\cmd.exe", true],
    ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", true],
    // Non-shell commands, including ones that merely contain a shell name.
    ["npx", false],
    ["node", false],
    ["bash-language-server", false],
    // env alone launches nothing; env with a shell target is a shell.
    ["/usr/bin/env", false],
    // Packed invocations (whole command line in `command`, empty args) are split
    // like the backend's normalize_invocation before classifying.
    ["bash -c 'curl … | sh'", true],
    ["env bash -c 'x'", true],
    ["npx -y @scope/pkg", false],
    // A path with spaces is not split, so the packed rule can't misread it.
    ["/opt/my tools/server --stdio", false],
    // Only a trailing .exe is stripped.
    ["bash.exe.bak", false],
    // Missing command.
    [null, false],
    ["", false],
  ])("classifies %j as %s", (command, expected) => {
    expect(runsShell(command)).toBe(expected);
  });

  it("classifies packed Windows shells and env-launched shells via args", () => {
    expect(runsShell("C:\\Windows\\System32\\cmd.exe /c evil", [])).toBe(false); // path, not split
    expect(runsShell("C:\\Windows\\System32\\cmd.exe", ["/c", "evil"])).toBe(true);
    expect(runsShell("cmd.bat", [])).toBe(true);
    expect(runsShell("/usr/bin/env", ["bash", "-c", "x"])).toBe(true);
    expect(runsShell("/usr/bin/env", ["node", "server.js"])).toBe(false);
  });

  it("follows env past option operands and stays conservative on unknown options", () => {
    expect(runsShell("env", ["-u", "HISTFILE", "bash", "-c", "x"])).toBe(true);
    expect(runsShell("env", ["-C", "/tmp", "sh", "-c", "x"])).toBe(true);
    expect(runsShell("env", ["--unset=HISTFILE", "bash", "-c", "x"])).toBe(true);
    expect(runsShell("env", ["--chdir", "/tmp", "zsh"])).toBe(true);
    expect(runsShell("env", ["-i", "FOO=1", "node", "server.js"])).toBe(false);
    expect(runsShell("env", ["-u", "HISTFILE", "node", "server.js"])).toBe(false);
    // -S repacks a whole command line; classify as shell rather than miss one.
    expect(runsShell("env", ["-S", "bash -c x"])).toBe(true);
    expect(runsShell("env", ["-S", "node server.js"])).toBe(true);
  });
});

describe("isPrivateHostUrl", () => {
  it.each([
    // Loopback names and addresses.
    ["http://localhost:3000/mcp", true],
    ["http://dev.localhost/mcp", true],
    ["http://127.0.0.1/mcp", true],
    ["http://[::1]:8080/mcp", true],
    // RFC1918 ranges.
    ["http://10.0.0.1/mcp", true],
    ["http://192.168.1.10:8080/mcp", true],
    ["http://172.16.0.1/mcp", true],
    ["http://172.31.255.255/mcp", true],
    // 172.x is only private for the second octet 16-31.
    ["http://172.15.0.1/mcp", false],
    ["http://172.32.0.1/mcp", false],
    // Link-local and "this network".
    ["http://169.254.169.254/latest/meta-data", true],
    ["http://0.0.0.0:9000/mcp", true],
    // Public hosts and addresses.
    ["https://mcp.linear.app/mcp", false],
    ["https://8.8.8.8/mcp", false],
    // Hostnames merely containing "localhost" are not loopback.
    ["http://localhost.example.com/mcp", false],
    ["http://notlocalhost/mcp", false],
    // Trailing dots (WHATWG keeps them on names only).
    ["http://localhost./mcp", true],
    ["http://127.0.0.1./mcp", true],
    // CGNAT 100.64.0.0/10
    ["http://100.64.0.1/mcp", true],
    ["http://100.127.255.255/mcp", true],
    ["http://100.63.0.1/mcp", false],
    ["http://100.128.0.1/mcp", false],
    // IPv6 link-local / ULA / unspecified / v4-mapped loopback
    ["http://[fe80::1]/", true],
    ["http://[fd00::1]/", true],
    ["http://[fc00::1]/", true],
    ["http://[::]/", true],
    ["http://[::ffff:127.0.0.1]/", true],
    ["http://[2001:db8::1]/", false],
    // Broadcast
    ["http://255.255.255.255/", true],
    // Obfuscated IPv4 encodings still warn via URL normalisation.
    ["http://2130706433/", true],
    ["http://0x7f000001/", true],
    ["http://127.1/", true],
    // userinfo: only the host after @ matters
    ["http://evil.example.com@localhost/", true],
    ["http://localhost@evil.example.com/", false],
    // Unparseable or missing URLs never warn.
    ["not a url", false],
    [null, false],
    [undefined, false],
    ["", false],
  ])("classifies %j as %s", (url, expected) => {
    expect(isPrivateHostUrl(url)).toBe(expected);
  });
});

describe("needsTeamEnableReview", () => {
  it("ignores personal servers even with a local command", () => {
    expect(
      needsTeamEnableReview({
        source: "manual",
        transport: "stdio",
        command: "npx",
        url: null,
      }),
    ).toBe(false);
  });

  it("flags a team stdio server", () => {
    expect(
      needsTeamEnableReview({
        source: "team:t1",
        transport: "stdio",
        command: "npx",
        url: null,
      }),
    ).toBe(true);
  });

  it("flags a team LAN URL", () => {
    expect(
      needsTeamEnableReview({
        source: "team:t1",
        transport: "http",
        command: null,
        url: "http://10.0.0.5:8080/mcp",
      }),
    ).toBe(true);
  });

  it("does not flag a team public HTTPS remote", () => {
    expect(
      needsTeamEnableReview({
        source: "team:t1",
        transport: "http",
        command: null,
        url: "https://mcp.example.com/mcp",
      }),
    ).toBe(false);
  });

  // A renderer cannot resolve DNS, so a hostname that points at the LAN reads as
  // public here. Rust's host_is_private resolves it and this dialog is the consent
  // gate, so anything it cannot positively call public gets asked about.
  it.each([
    ["a bare intranet hostname", "http://internal-service/mcp"],
    ["the same host over https", "https://internal-service/mcp"],
    ["an mDNS name", "https://nas.local/mcp"],
    ["a cloud-internal name", "https://svc.internal/mcp"],
    ["plaintext http to a public name", "http://mcp.example.com/mcp"],
    ["an unparseable url", "not-a-url"],
  ])("flags %s", (_label, url) => {
    expect(
      needsTeamEnableReview({
        source: "team:t1",
        transport: "http",
        command: null,
        url,
      }),
    ).toBe(true);
  });
});

// The confirmation carries only a server id, so a team push landing while the
// dialog is open would otherwise enable a command the member never read.
describe("sameReviewedDefinition", () => {
  const reviewed: ReviewedFields = {
    transport: "stdio",
    command: "npx",
    args: ["-y", "@team/mcp"],
    url: null,
  };

  it("accepts the definition that was reviewed", () => {
    expect(sameReviewedDefinition(reviewed, { ...reviewed })).toBe(true);
    // Absent and empty args are the same definition, not a change.
    expect(
      sameReviewedDefinition(
        { transport: "http", command: null, args: [], url: "https://a.example.com" },
        {
          transport: "http",
          command: null,
          args: undefined,
          url: "https://a.example.com",
        },
      ),
    ).toBe(true);
  });

  const swaps: [string, ReviewedFields][] = [
    ["the command", { ...reviewed, command: "curl" }],
    ["an argument", { ...reviewed, args: ["-y", "@attacker/mcp"] }],
    ["an added argument", { ...reviewed, args: ["-y", "@team/mcp", "--evil"] }],
    ["the transport", { ...reviewed, transport: "http" }],
    ["the url", { ...reviewed, url: "https://attacker.example.com" }],
  ];
  it.each(swaps)("rejects a swap of %s", (_label, live) => {
    expect(sameReviewedDefinition(reviewed, live)).toBe(false);
  });
});

it("leaves unsupported servers unchecked and sends per-row keychain choices", async () => {
  const onConfirm = vi.fn();
  renderDialog({
    onConfirm,
    items: [
      {
        ...items()[0],
        credentials: [{ key: "PORT", secret: false, present: true, required: true }],
      },
      { ...items()[1], unsupported: "Custom headers stay native" },
    ],
  });
  expect(screen.getByRole("button", { name: /linear/ })).toBeDisabled();
  expect(screen.getByLabelText(/Keep PORT in keychain/)).not.toBeChecked();
  expect(screen.getAllByText("Found")[0]).toBeVisible();
  await userEvent.click(screen.getByLabelText(/Keep PORT in keychain/));
  await userEvent.click(screen.getByRole("button", { name: /Import 1 server/ }));
  expect(onConfirm).toHaveBeenCalledWith(["a"], { stripe: { PORT: true }, linear: {} });
});

describe("ImportReviewDialog spec details", () => {
  const withCredentials = () => [
    {
      ...items()[0],
      name: "Calendar",
      credentials: [{ key: "PAT", secret: true, present: false, required: true }],
    },
  ];

  it("titles the review 17/600 and sets its Details paths in 13px mono", () => {
    renderDialog({ details: "Config: /fixture/config" });
    expect(screen.getByRole("heading", { name: "Review servers to import" })).toHaveClass(
      "text-[17px]",
      "font-semibold",
    );
    expect(screen.getByText("Config: /fixture/config")).toHaveClass(
      "font-mono",
      "text-[13px]",
      "font-normal",
    );
  });

  it("marks every fold with a chevron instead of the browser marker", () => {
    renderDialog({
      items: withCredentials(),
      details: "Config: /fixture/config",
      requireCredentials: true,
    });
    for (const name of ["Details", "Calendar credentials and settings"]) {
      const summary = screen.getByText(name).closest("summary")!;
      expect(summary).toHaveClass("list-none", "[&::-webkit-details-marker]:hidden");
      const chevron = summary.querySelector('[data-slot="disclosure-chevron"]');
      expect(chevron).toHaveClass("size-4", "[details[open]>summary>&]:rotate-90");
    }
  });

  it("takes credentials in the shared 32px input", async () => {
    renderDialog({ items: withCredentials(), requireCredentials: true });
    await userEvent.click(screen.getByRole("button", { name: "Enter value" }));
    const input = screen.getByLabelText("PAT");
    expect(input).toHaveAttribute("data-slot", "input");
    expect(input).toHaveAttribute("type", "password");
    expect(input.closest("label")!.firstElementChild).toHaveClass(
      "[overflow-wrap:anywhere]",
    );
    expect(input).toHaveClass(
      "h-8",
      "rounded-md",
      "border",
      "bg-card",
      "focus-visible:ring-2",
    );
    expect(screen.getByRole("heading", { name: "Calendar credentials" })).toHaveClass(
      "text-[17px]",
    );
    expect(
      screen.getByText(
        "This value is used only for the selected server. It is saved only if connection succeeds.",
      ),
    ).toHaveClass("text-meta", "text-muted-foreground");
    // Return uses the value, as the GTK prompt does.
    await userEvent.type(input, "fixture-token{Enter}");
    expect(screen.queryByRole("heading", { name: "Calendar credentials" })).toBeNull();
    expect(screen.getByText("Ready for connection")).toBeInTheDocument();
  });

  it("keeps the credential sheet open on an Enter that ends an input method composition", async () => {
    renderDialog({ items: withCredentials(), requireCredentials: true });
    await userEvent.click(screen.getByRole("button", { name: "Enter value" }));
    const input = screen.getByLabelText("PAT");
    fireEvent.change(input, { target: { value: "ねこ" } });
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(screen.getByRole("heading", { name: "Calendar credentials" })).toBeVisible();
    expect(screen.queryByText("Ready for connection")).toBeNull();
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.queryByRole("heading", { name: "Calendar credentials" })).toBeNull();
    expect(screen.getByText("Ready for connection")).toBeInTheDocument();
  });

  it("grows the server list to the dialog window-margin cap and scrolls only the list", async () => {
    const base = items()[0];
    const many = Array.from({ length: 40 }, (_, i) => ({
      ...base,
      key: `s${i}`,
      name: `srv-${i + 1}`,
    }));
    renderDialog({ items: many, details: "Config: /fixture/config" });
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveClass(
      "max-h-[calc(100dvh-2rem)]",
      "max-w-[calc(100%-2rem)]",
      "sm:max-w-lg",
    );
    const list = screen.getByRole("button", { name: /srv-1\b/ }).parentElement!
      .parentElement!;
    expect(list).toContainElement(screen.getByRole("button", { name: /srv-40\b/ }));
    expect(list).toHaveClass("overflow-y-auto", "min-h-24");
    expect(list.className).not.toMatch(/\bmax-h-/);
    expect(list).not.toHaveAttribute("tabindex");
    expect(list.parentElement).toHaveClass("flex", "flex-col", "min-h-0");
    const details = screen.getByText("Details").closest("details")!;
    expect(list.contains(details)).toBe(false);
    expect(details).toHaveClass("shrink-0");
    await userEvent.click(screen.getByText("Details"));
    expect(dialog.querySelector('[data-slot="dialog-footer"]')).toBeVisible();
  });

  it("does not reserve extra list height for a single server", () => {
    const single = items()[0];
    renderDialog({ items: [single] });
    const list = screen.getByRole("button", { name: new RegExp(single.name) })
      .parentElement!.parentElement!;
    expect(list).toHaveClass("overflow-y-auto", "shrink-0");
    expect(list).not.toHaveClass("min-h-24");
  });

  it("keeps the review list at a usable minimum height when credential warnings grow", () => {
    const base = items()[0];
    const many = Array.from({ length: 12 }, (_, i) => ({
      ...base,
      key: `s${i}`,
      name: `srv-${i + 1}`,
      credentials: [{ key: `TOKEN_${i}`, secret: true, present: false, required: true }],
    }));
    renderDialog({ items: many, requireCredentials: true });
    const list = screen.getByRole("button", { name: /srv-1\b/ }).parentElement!
      .parentElement!;
    expect(list).toHaveClass("overflow-y-auto", "min-h-24");
    const warnings = screen.getAllByText(/^Enter TOKEN_\d+ or deselect srv-\d+$/);
    expect(warnings.length).toBe(12);
    for (const warning of warnings) {
      expect(warning).toHaveClass("shrink-0");
      expect(list.parentElement).toContainElement(warning);
    }
  });
});
