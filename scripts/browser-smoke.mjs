#!/usr/bin/env node
/* global window, document, getComputedStyle, Image */
import { chromium, expect } from "@playwright/test";
import { createServer } from "vite";
import { existsSync, realpathSync } from "node:fs";
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const output = path.join(
  process.env.TOOLPORT_VERIFY_DIR || path.join(root, ".verify"),
  `browser-${Date.now()}-${process.pid}`,
);
await mkdir(output, { recursive: true });
const server = await createServer({
  root,
  ...(process.env.TOOLPORT_VITE_CACHE_DIR
    ? { cacheDir: process.env.TOOLPORT_VITE_CACHE_DIR }
    : {}),
  server: {
    host: "127.0.0.1",
    port: 0,
    strictPort: false,
    open: false,
    hmr: false,
    fs: { allow: [root, realpathSync(path.join(root, "node_modules"))] },
  },
  logLevel: "error",
});
let browser;
let context;
let page;
const errors = [];
try {
  await server.listen();
  const address = server.httpServer.address();
  const baseURL = `http://127.0.0.1:${address.port}`;
  browser = await chromium.launch({
    executablePath:
      process.env.TOOLPORT_BROWSER_BIN ||
      (existsSync("/usr/bin/chromium") ? "/usr/bin/chromium" : undefined),
    headless: true,
  });
  context = await browser.newContext({
    viewport: { width: 1240, height: 900 },
    locale: "en-US",
  });
  await context.tracing.start({ screenshots: true, snapshots: true });
  page = await context.newPage();
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("response", (response) => {
    if (response.status() >= 400)
      errors.push(`HTTP ${response.status()}: ${response.url()}`);
  });
  // Fixtures must stay offline even if an application path starts using fetch.
  await page.route("**/*", (route) => {
    if (new URL(route.request().url()).origin === baseURL) return route.continue();
    errors.push(`Unexpected external request: ${route.request().url()}`);
    return route.abort();
  });
  for (const state of ["normal", "outage", "timeout", "empty-outage", "installed"]) {
    await page.goto(`${baseURL}/fixtures/catalog.html?state=${state}`);
    await expect(page.getByText("GitHub", { exact: true })).toBeVisible();
    if (state === "outage" || state === "timeout" || state === "empty-outage") {
      await page
        .getByRole("textbox")
        .fill(state === "empty-outage" ? "unknown-fixture" : "github");
      await expect(page.getByText(/Showing curated matches only/)).toBeVisible();
      await expect(page.getByText(/No catalog results/)).toHaveCount(0);
      if (state === "empty-outage")
        await expect(page.getByText(/No curated matches/)).toBeVisible();
      else await expect(page.getByText("GitHub", { exact: true })).toBeVisible();
    }
    if (state === "installed") {
      await expect(page.getByText("in Toolport", { exact: true })).toHaveCount(1);
      await expect(page.getByRole("button", { name: "Add", exact: true })).toHaveCount(2);
    }
    await page.screenshot({ path: path.join(output, `catalog-react-${state}.png`) });
  }
  await page.goto(`${baseURL}/fixtures/?connected-import`);
  await expect(
    page.getByRole("button", { name: "Import 2 from clients", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Skip setup", exact: true })).toHaveCount(
    0,
  );
  const probesAtStartup = await page.evaluate(
    () => window.toolportFixture.calls.probe_servers ?? 0,
  );
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  await expect(page.getByText("Protection active.", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Servers", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Import 2 from clients", exact: true }),
  ).toBeVisible();
  expect(await page.evaluate(() => window.toolportFixture.calls.probe_servers ?? 0)).toBe(
    probesAtStartup,
  );
  await page.screenshot({ path: path.join(output, "connected-client-import.png") });
  await page.getByRole("button", { name: "Help", exact: true }).click();
  await page.getByRole("button", { name: "Run setup again", exact: true }).click();
  await page.getByRole("button", { name: /Set up MCP servers/ }).click();
  await page
    .getByRole("button", { name: "Review and connect your clients", exact: true })
    .click();
  await expect(page.getByText("Connected", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Skip for now", exact: true }).click();
  await expect(page.getByText(/You haven't added a server yet/)).toBeVisible();
  await expect(page.getByText(/You haven't.*connected a client/)).toHaveCount(0);
  await page.screenshot({ path: path.join(output, "onboarding-connected-client.png") });
  await page.goto(`${baseURL}/fixtures/`);
  await expect(page.getByText("GitHub", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "35.0k tokens saved" })).toBeVisible();
  await expect(page.getByRole("button", { name: "35.0k tokens saved" })).toHaveAttribute(
    "title",
    /cl100k_base.*one full catalog baseline per client session.*every catalog and search response/,
  );
  await page.screenshot({ path: path.join(output, "servers.png") });
  await page.getByRole("button", { name: "Show GitHub details", exact: true }).click();
  await expect(
    page.getByRole("heading", { level: 1, name: "GitHub", exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Back to servers", exact: true }),
  ).toBeVisible();
  await page.getByRole("tab", { name: "Tools", exact: true }).click();
  await expect(page.getByText("get_issue", { exact: true })).toBeVisible();
  await expect(page.getByText("read-only", { exact: true })).toBeVisible();
  await expect(page.getByText("destructive", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: /^get_issue / }).click();
  await page.getByLabel("number", { exact: false }).fill("42");
  await page.getByRole("button", { name: "Call tool", exact: true }).click();
  await expect(page.getByText(/Fixture result:/)).toBeVisible();
  await page.screenshot({ path: path.join(output, "server-tools.png") });
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  await expect(page.getByText("Protection active.", { exact: true })).toBeVisible();
  await expect(page.getByText("Net tool description savings")).toBeVisible();
  await expect(page.getByRole("main").getByText("35.0k net tokens saved")).toBeVisible();
  await expect(page.getByText("How this is measured", { exact: true })).toBeVisible();
  await expect(page.getByText(/Older estimated records/)).not.toBeVisible();
  await page.screenshot({ path: path.join(output, "activity.png") });
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  await page.getByRole("button", { name: "Add client location", exact: true }).click();
  await page.getByLabel("Client type", { exact: true }).selectOption("claude-code");
  await page.getByLabel("Config folder", { exact: true }).fill("/fixture/.claude2");
  await page.screenshot({ path: path.join(output, "client-location-add.png") });
  await page.getByRole("button", { name: "Add location", exact: true }).click();
  await expect(
    page.getByRole("dialog", { name: "Add client location", exact: true }),
  ).toHaveCount(0);
  await expect(
    page.getByRole("heading", { name: "Claude Code (claude2)", exact: true }),
  ).toBeVisible();
  await page.screenshot({ path: path.join(output, "client-location-detail.png") });
  await page.getByRole("button", { name: "Remove location", exact: true }).click();
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Remove location", exact: true })
    .click();
  await expect(
    page.getByRole("heading", { name: "Claude Code (claude2)", exact: true }),
  ).toHaveCount(0);
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  await page.getByRole("button", { name: /Codex/ }).click();
  await expect(page.getByRole("combobox", { name: "Access", exact: true })).toBeVisible();
  await page.getByRole("combobox", { name: "Access", exact: true }).click();
  await expect(
    page.getByRole("option", { name: "All enabled servers", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("option", { name: "Work", exact: true })).toBeVisible();
  await page.screenshot({ path: path.join(output, "client-access.png") });
  await page.keyboard.press("Escape");
  // Disconnect answers in the fixture and the client then reads as not connected.
  await page.getByRole("button", { name: "Disconnect", exact: true }).click();
  await page
    .getByRole("dialog", { name: "Disconnect Toolport from Codex?", exact: true })
    .getByRole("button", { name: "Disconnect", exact: true })
    .click();
  await expect(page.getByText("Disconnected Toolport from Codex.")).toBeVisible();
  await expect(page.getByRole("button", { name: "Disconnect", exact: true })).toHaveCount(
    0,
  );
  await page.screenshot({ path: path.join(output, "client-disconnected.png") });
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  // Connect puts the gateway back with the access chosen for it.
  await page.getByRole("combobox", { name: "Access", exact: true }).click();
  await page.getByRole("option", { name: "Work", exact: true }).click();
  await page.getByRole("button", { name: "Connect to Toolport", exact: true }).click();
  const review = page.getByRole("dialog", { name: "Review and connect Codex" });
  await review.getByRole("button", { name: "Connect to Toolport", exact: true }).click();
  await page
    .getByRole("dialog", { name: "Codex connected" })
    .getByRole("button", { name: "Done", exact: true })
    .click();
  await expect(review).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: "Disconnect", exact: true }),
  ).toBeVisible();
  await expect(page.getByRole("combobox", { name: "Access", exact: true })).toHaveText(
    "Work",
  );
  // Back to the fixture's connected Codex for the steps below.
  await page.goto(`${baseURL}/fixtures/`);
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Access", exact: true }).click();
  await expect(
    page.getByRole("combobox", { name: "Default access", exact: true }),
  ).toBeVisible();
  await expect(page.getByText("Access sets", { exact: true })).toBeVisible();
  await page
    .getByRole("heading", { name: "Access", exact: true })
    .evaluate((element) => element.scrollIntoView({ block: "start" }));
  await page.screenshot({
    path: path.join(output, "settings-advanced.png"),
    fullPage: true,
  });

  // Settings navigation and visual evidence for every page in both themes.
  for (const theme of ["dark", "light"]) {
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    await page
      .getByRole("button", { name: theme === "dark" ? "Dark" : "Light", exact: true })
      .click();
    for (const [id, label] of [
      ["general", "General"],
      ["tools", "Tools"],
      ["safety", "Safety"],
      ["access", "Access"],
      ["connections", "Connections"],
      ["help", "Help and data"],
    ]) {
      await page.getByRole("button", { name: label, exact: true }).click();
      await expect(page.getByRole("heading", { name: label, exact: true })).toBeVisible();
      await expect(page.locator(".settings-page")).toHaveCount(1);
      await expect(page.locator(".settings-page details")).toHaveCount(0);
      await expect(
        page.getByRole("button", { name: label, exact: true }),
      ).toHaveAttribute("aria-current", "page");
      await page.screenshot({
        path: path.join(output, `settings-${id}-${theme}.png`),
        fullPage: true,
      });
    }
    await page.getByRole("button", { name: "Settings", exact: true }).click();
    await expect(
      page.getByRole("heading", { name: "General", exact: true }),
    ).toBeVisible();
  }
  await page.goto(`${baseURL}/fixtures/?long-names=1`);
  await page.setViewportSize({ width: 480, height: 360 });
  const longServer = "A".repeat(70);
  await expect(page.getByTitle(longServer, { exact: true })).toBeVisible();
  const firstToggle = await page
    .getByRole("switch", { name: new RegExp(`^(Enable|Disable) ${longServer}$`) })
    .boundingBox();
  // The long name keeps the switch in the window: it wraps under the name
  // rather than being pushed off the right edge.
  expect(firstToggle.x + firstToggle.width).toBeLessThanOrEqual(480);
  await page
    .getByRole("button", { name: `Show ${longServer} details`, exact: true })
    .click();
  await page.getByRole("tab", { name: "Tools", exact: true }).click();
  await expect(page.getByTitle("t".repeat(70), { exact: true })).toBeVisible();
  expect(
    await page.evaluate(() =>
      [
        ...document.querySelectorAll(
          "main [role=button], main button, main [role=switch]",
        ),
      ]
        .filter((element) => element.getBoundingClientRect().width > 0)
        .every((element) => element.getBoundingClientRect().right <= window.innerWidth),
    ),
  ).toBe(true);
  await page.getByRole("button", { name: "Back to servers", exact: true }).click();
  await expect(
    page.getByRole("button", { name: `Show ${longServer} details`, exact: true }),
  ).toBeFocused();
  await page.getByRole("button", { name: "Add server", exact: true }).first().click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText("Give the server a name.", { exact: true })).toHaveCount(
    0,
  );
  const footer = dialog.locator('[data-slot="dialog-footer"]');
  await page.evaluate(() =>
    Promise.all(
      document.getAnimations().map((animation) => animation.finished.catch(() => {})),
    ),
  );
  const footerBefore = await footer.boundingBox();
  await dialog.locator('[data-slot="dialog-body"]').evaluate((element) => {
    element.scrollTop = element.scrollHeight;
  });
  expect(await footer.boundingBox()).toEqual(footerBefore);
  expect(footerBefore.y + footerBefore.height).toBeLessThanOrEqual(360);
  await expect(dialog.getByRole("button", { name: "Cancel", exact: true })).toBeVisible();
  await page.screenshot({ path: path.join(output, "short-add-server.png") });
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
  await page.getByRole("button", { name: "Help", exact: true }).click();
  await page.getByRole("button", { name: "Run setup again", exact: true }).click();
  await expect(
    dialog.getByRole("button", { name: "Skip setup", exact: true }),
  ).toBeVisible();
  await page.evaluate(() =>
    Promise.all(
      document.getAnimations().map((animation) => animation.finished.catch(() => {})),
    ),
  );
  const setupFooterBefore = await footer.boundingBox();
  await dialog.locator('[data-slot="dialog-body"]').evaluate((element) => {
    element.scrollTop = element.scrollHeight;
  });
  expect(await footer.boundingBox()).toEqual(setupFooterBefore);
  expect(setupFooterBefore.y + setupFooterBefore.height).toBeLessThanOrEqual(360);
  await page.screenshot({ path: path.join(output, "short-onboarding.png") });
  await page.setViewportSize({ width: 1240, height: 900 });
  await page.screenshot({
    animations: "disabled",
    path: path.join(output, "onboarding-react-welcome.png"),
  });
  await page.getByRole("button", { name: /Set up MCP servers/ }).click();
  await expect(page.getByText(/import your existing servers/)).toBeVisible();
  await page.screenshot({
    animations: "disabled",
    path: path.join(output, "onboarding-react-add.png"),
  });
  await dialog.getByRole("button", { name: "Skip setup", exact: true }).click();
  const fixture = await page.evaluate(() => window.toolportFixture);
  expect(fixture.missing).toEqual([]);
  expect(errors).toEqual([]);
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto(`${baseURL}/fixtures/?pages-truth`);
  await expect(page.getByText("Needs sign-in", { exact: true })).toBeVisible();
  await expect(page.getByText("Unreachable", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry", exact: true })).toHaveCount(2);
  // A narrow window moves a row's status and actions under its name instead of
  // squeezing the name to nothing.
  await page.setViewportSize({ width: 480, height: 900 });
  const serverNames = page.locator("[data-server-id] button.truncate.font-semibold");
  expect(await serverNames.count()).toBeGreaterThan(2);
  for (const name of await serverNames.all()) {
    // The name's column keeps 200px or more, and the name itself is not cut.
    await expect
      .poll(() =>
        name.evaluate(
          (el) =>
            el.parentElement.parentElement.clientWidth >= 200 &&
            el.scrollWidth <= el.clientWidth,
        ),
      )
      .toBe(true);
  }
  await page.screenshot({ path: path.join(output, "servers-narrow-480.png") });
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.getByRole("button", { name: "View log", exact: true }).first().click();
  await expect(page.getByRole("tab", { name: "Overview", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Safety", exact: true }).click();
  await expect(page.getByRole("radio", { name: "Off", exact: true })).toBeChecked();
  await expect(page.getByText(/Safety is set to Off/)).toBeVisible();
  await page.getByRole("button", { name: "Tools", exact: true }).click();
  await expect(page.getByText("Find tools as needed", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Team", exact: true }).click();
  await expect(
    page.getByText("Offline: cannot reach the team server", { exact: true }),
  ).toBeVisible();
  await expect(page.getByText(/Last successful sync:/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Sign in", exact: true })).toBeVisible();
  await expect(page.getByText(/None declared/)).toHaveCount(0);

  await page.goto(`${baseURL}/fixtures/?teams-review`);
  await page.getByRole("button", { name: "Review team changes", exact: true }).click();
  const memberReview = page.getByRole("dialog");
  await expect(
    memberReview.getByText("Server: Project tools", { exact: true }),
  ).toBeVisible();
  await expect(
    memberReview.getByText(/Alice.*via dashboard.*approved by Bob/),
  ).toBeVisible();
  await expect(memberReview.getByText("Call-log export", { exact: true })).toBeVisible();
  await expect(memberReview.getByRole("button", { name: /^Accept / })).toHaveCount(4);
  await expect(memberReview.getByRole("button", { name: /^Reject / })).toHaveCount(4);
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: path.join(output, "teams-member-review.png") });
  await memberReview
    .getByRole("button", { name: /^Reject / })
    .first()
    .click();
  await expect(
    memberReview.getByText("Server: Project tools", { exact: true }),
  ).toHaveCount(0);
  await memberReview
    .getByRole("button", { name: /^Accept / })
    .first()
    .click();
  await expect(memberReview.getByText("Team instructions", { exact: true })).toHaveCount(
    0,
  );
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  expect(errors).toEqual([]);
  for (const scenario of ["setup", "trial", "grace", "blocked"]) {
    await page.goto(`${baseURL}/fixtures/?personal-sync=${scenario}`);
    await expect(page.getByRole("heading", { name: "Sync", exact: true })).toBeVisible();
    if (scenario === "setup") {
      await expect(
        page.getByRole("button", { name: "Sign in to sync", exact: true }),
      ).toBeVisible();
      await page.getByText("Use a manual code", { exact: true }).click();
      await expect(page.getByLabel("Manual code", { exact: true })).toBeVisible();
    } else {
      await expect(page.getByText(/Last synced/)).toBeVisible();
      if (scenario === "trial")
        await expect(page.getByText("7 trial days left", { exact: true })).toBeVisible();
      if (scenario === "grace")
        await expect(page.getByText(/Every device keeps syncing until/)).toBeVisible();
      if (scenario === "blocked") {
        const error = page.getByRole("alert");
        await expect(error).toContainText("Sync is paused on this device");
        await expect(error.getByRole("button", { name: "Retry" })).toBeVisible();
        await expect(error.getByRole("button", { name: "View log" })).toBeVisible();
      }
    }
    await page.screenshot({ path: path.join(output, `personal-sync-${scenario}.png`) });
    expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  }
  await page.goto(`${baseURL}/fixtures/?approvals`);
  const approval = page.getByRole("alertdialog");
  await expect(
    approval.getByText("Claude Code wants to run this · destructive tool"),
  ).toBeVisible();
  await expect(approval.getByText("Reports itself as: Claude Code 2.1.0")).toBeVisible();
  await page.screenshot({ path: path.join(output, "approval-card.png") });
  await approval.getByRole("button", { name: "Deny", exact: true }).click();
  await expect(approval).toHaveCount(0);
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  // The call list starts open.
  await expect(page.getByRole("button", { name: /recent calls/i })).toHaveAttribute(
    "aria-expanded",
    "true",
  );
  await expect(page.getByText("team_slack", { exact: true }).first()).toBeVisible();
  for (const label of [
    "Approved",
    "Denied",
    "No answer",
    "Withdrawn",
    "Changed after approval",
    "No approver available",
  ]) {
    await expect(page.getByText(label, { exact: true })).toBeVisible();
  }
  await expect(page.getByText("Claude Code · 2m ago · waited 1m 30s")).toBeVisible();
  await page.screenshot({ path: path.join(output, "approval-activity.png") });
  await page.setViewportSize({ width: 1240, height: 900 });
  for (const failure of ["", "launch", "credential", "optional", "vault", "verifying"]) {
    await page.goto(
      `${baseURL}/fixtures/?setup=1${failure === "verifying" ? "&setup-verifying=1" : failure ? `&setup-failure=${failure}` : ""}`,
    );
    await page.getByRole("button", { name: "Clients", exact: true }).click();
    await page.getByRole("button", { name: /Codex/ }).click();
    await page.getByRole("button", { name: "Connect to Toolport", exact: true }).click();
    await expect(
      page.getByRole("heading", { name: "Review and connect Codex" }),
    ).toBeVisible();
    // Each card's 3px focus ring and selection ring fit inside every box that
    // clips it on the way up to the dialog, so neither is cut at the sides.
    const clipped = await page.evaluate(() =>
      [...document.querySelectorAll('[role="dialog"] button[aria-pressed]')].flatMap(
        (card) => {
          const box = card.getBoundingClientRect();
          const cuts = [];
          for (let el = card.parentElement; el && el.getAttribute("role") !== "dialog";) {
            if (getComputedStyle(el).overflowX !== "visible") {
              const clip = el.getBoundingClientRect();
              if (box.left - clip.left < 3 || clip.right - box.right < 3)
                cuts.push(
                  `${card.textContent.trim().slice(0, 20)} in ${el.dataset.slot ?? el.className}`,
                );
            }
            el = el.parentElement;
          }
          return cuts;
        },
      ),
    );
    expect(clipped).toEqual([]);
    await page.getByText("Details", { exact: true }).click();
    await expect(page.getByText(/Backups will be saved/)).toBeVisible();
    await page.getByText("Details", { exact: true }).click();
    await page.screenshot({
      animations: "disabled",
      path: path.join(output, "setup-client-review.png"),
    });
    if (failure === "credential" || failure === "optional") {
      await page.getByText("Calendar credentials and settings", { exact: true }).click();
      if (failure === "credential") {
        await expect(
          page.getByRole("button", { name: "Connect to Toolport", exact: true }),
        ).toBeDisabled();
        await expect(
          page.getByText("Enter PAT or deselect Calendar", { exact: true }),
        ).toBeVisible();
      } else {
        await expect(
          page.getByRole("button", { name: "Connect to Toolport", exact: true }),
        ).toBeEnabled();
        await expect(page.getByText("Optional", { exact: true }).first()).toBeVisible();
      }
      await page.screenshot({
        animations: "disabled",
        path: path.join(output, `setup-${failure}-review.png`),
      });
      if (failure === "credential") {
        await page.getByRole("button", { name: "Enter value", exact: true }).click();
        await page.getByLabel("PAT", { exact: true }).fill("synthetic-review-value");
        await page
          .getByRole("button", { name: "Use for connection", exact: true })
          .click();
        await expect(
          page.getByRole("button", { name: "Connect to Toolport", exact: true }),
        ).toBeEnabled();
      }
    }
    await page.getByRole("button", { name: "Connect to Toolport", exact: true }).click();
    if (failure === "verifying") {
      await expect(
        page.getByRole("button", { name: "Checking gateway...", exact: true }),
      ).toBeDisabled();
      await expect(
        page.getByRole("status").filter({ hasText: "Checking Notes" }),
      ).toBeVisible();
    } else if (failure && failure !== "optional") {
      await expect(
        page.getByRole("alert").filter({ hasText: "Client config unchanged" }),
      ).toBeVisible();
      await expect(page.getByRole("heading", { name: "Codex connected" })).toHaveCount(0);
    } else {
      await expect(page.getByText(/3 tools/)).toHaveCount(2);
      await page.getByText("What your agent sees", { exact: true }).click();
      await expect(
        page.getByText("toolport_search_tools", { exact: true }),
      ).toBeVisible();
      await page.getByText("What your agent sees", { exact: true }).click();
    }
    await page.screenshot({
      animations: "disabled",
      path: path.join(output, `setup-${failure || "gateway-result"}.png`),
    });
    expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  }
  await page.goto(`${baseURL}/fixtures/?setup=1`);
  await page.getByRole("button", { name: "Add server", exact: true }).first().click();
  await page.getByLabel("Name", { exact: true }).fill("Manual notes");
  await page.getByLabel("Command", { exact: true }).fill("fixture-manual");
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Add", exact: true })
    .click();
  await expect(
    page.getByRole("switch", { name: "Disable Manual notes", exact: true }),
  ).toBeChecked();
  await page.screenshot({
    animations: "disabled",
    path: path.join(output, "setup-manual-add.png"),
  });
  await page.getByRole("button", { name: "Add server", exact: true }).first().click();
  await page.getByRole("button", { name: "Paste from client config" }).click();
  await page.locator("textarea").fill(
    JSON.stringify({
      mcpServers: {
        Alpha: { command: "fixture-alpha" },
        Beta: { command: "fixture-beta", env: { PAT: "synthetic-secret" } },
      },
    }),
  );
  await page.getByRole("button", { name: "Parse & fill" }).click();
  await expect(
    page.getByRole("heading", { name: "Review pasted servers" }),
  ).toBeVisible();
  await expect(page.getByText("synthetic-secret", { exact: true })).toHaveCount(0);
  await page.screenshot({
    animations: "disabled",
    path: path.join(output, "setup-multi-paste-review.png"),
  });
  await page.getByRole("button", { name: "Add selected servers" }).click();
  await expect(page.getByText("Alpha", { exact: true })).toBeVisible();
  await expect(page.getByText("Beta", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Browse catalog", exact: true }).click();
  await expect(page.getByText("NoteKit", { exact: true }).last()).toBeVisible();
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.goto(`${baseURL}/fixtures/?setup=1`);
  await page.getByRole("button", { name: "Browse catalog", exact: true }).first().click();
  await page.getByRole("button", { name: "Add", exact: true }).first().click();
  await page.getByRole("button", { name: "Servers", exact: true }).click();
  await expect(
    page.getByRole("switch", { name: "Disable NoteKit", exact: true }),
  ).toBeChecked();
  await page.screenshot({
    animations: "disabled",
    path: path.join(output, "setup-catalog-add.png"),
  });
  await page.goto(`${baseURL}/fixtures/?visual-state=empty`);
  const empty = page.locator('[data-slot="empty-state"]');
  await empty.getByRole("button", { name: "Add server", exact: true }).click();
  await expect(page.getByRole("dialog")).toBeVisible();
  await page.keyboard.press("Escape");
  await empty.getByRole("button", { name: "Browse catalog", exact: true }).click();
  await expect(page.getByText("NoteKit", { exact: true }).last()).toBeVisible();

  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.goto(`${baseURL}/fixtures/?sessions&approvals`);
  const unknownApproval = page.getByRole("alertdialog");
  await expect(
    unknownApproval.getByText(
      "Unknown app (via Cursor) wants to run this · destructive tool",
    ),
  ).toBeVisible();
  await expect(unknownApproval.getByText("Reports itself as: kt 1")).toBeVisible();
  await page.screenshot({ path: path.join(output, "session-approval.png") });
  await unknownApproval.getByRole("button", { name: "Deny", exact: true }).click();
  await expect(unknownApproval).toHaveCount(0);
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  const calls = page.getByRole("button", { name: /Recent calls and approvals/ });
  await expect(calls).toBeVisible();
  if ((await calls.getAttribute("aria-expanded")) === "false") await calls.click();
  await expect(page.getByText(/Unknown app \(via Cursor\).*reports.*kt 1/)).toBeVisible();
  await expect(page.getByText(/dispatch 3 ms/)).toHaveCount(0);
  await page.screenshot({ path: path.join(output, "session-activity.png") });
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  const sessions = page.getByRole("region", { name: "Recent client activity" });
  await sessions.getByRole("button", { name: /Recent client activity/ }).click();
  await expect(sessions.getByText("Unknown app (via Cursor)")).toBeVisible();
  await expect(
    sessions.getByText(/Last active.*12 calls today.*Last saw 4 tools/),
  ).toBeVisible();
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.screenshot({ path: path.join(output, "session-clients.png") });
  await page.goto(`${baseURL}/fixtures/?sessions&caller-names`);
  for (const name of ["inbox", "inbox (reported)", "Unrecorded client"]) {
    await expect(
      page.getByText(`${name} wants to run this · destructive tool`, { exact: true }),
    ).toBeVisible();
  }
  await expect(
    page.getByText("Unrecorded client wants to run this · destructive tool"),
  ).toHaveAttribute("title", /Older Toolport versions did not record callers/);
  const approvalCard = page.getByRole("alertdialog");
  for (const height of [800, 520]) {
    await page.setViewportSize({ width: 1280, height });
    await approvalCard.evaluate(async (card) => {
      await Promise.all(card.getAnimations().map((animation) => animation.finished));
    });
    const bounds = await approvalCard.boundingBox();
    expect(bounds.y + bounds.height).toBeLessThanOrEqual(height - 15);
    expect(
      await approvalCard.evaluate((card) => getComputedStyle(card).backgroundColor),
    ).not.toMatch(/rgba|\/\s*0\./);
    const approvalList = approvalCard.locator("ul").first();
    expect(
      await approvalList.evaluate((list) => list.scrollHeight > list.clientHeight),
    ).toBe(true);
    await page.screenshot({ path: path.join(output, `approval-after-r2-${height}.png`) });
    await approvalCard
      .getByRole("button", { name: "Deny", exact: true })
      .last()
      .scrollIntoViewIfNeeded();
    await expect(
      approvalCard.getByRole("button", { name: "Deny", exact: true }).last(),
    ).toBeInViewport();
    await expect(
      approvalCard.getByText("Action required", { exact: true }),
    ).toBeInViewport();
    await page.screenshot({
      path: path.join(output, `approval-bottom-r2-${height}.png`),
    });
    await approvalList.evaluate((list) => {
      list.scrollTop = 0;
    });
  }
  await page.setViewportSize({ width: 1240, height: 900 });
  await page.screenshot({ path: path.join(output, "caller-approvals.png") });
  for (let i = 0; i < 3; i++)
    await page
      .getByRole("alertdialog")
      .first()
      .getByRole("button", { name: "Deny", exact: true })
      .first()
      .click();
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  const callerCalls = page.getByRole("button", { name: /Recent calls and approvals/ });
  if ((await callerCalls.getAttribute("aria-expanded")) === "false")
    await callerCalls.click();
  for (const name of ["inbox", "inbox (reported)", "Unrecorded client", "[private]"]) {
    await expect(page.getByText(`${name} ·`, { exact: false })).toBeVisible();
  }
  await page.screenshot({ path: path.join(output, "caller-activity.png") });
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  const callerSessions = page.getByRole("region", { name: "Recent client activity" });
  await callerSessions.getByRole("button", { name: /Recent client activity/ }).click();
  for (const name of ["inbox", "inbox (reported)", "Unrecorded client", "[private]"]) {
    await expect(callerSessions.getByText(name, { exact: true })).toBeVisible();
  }
  await expect(
    callerSessions.getByText("Unrecorded client", { exact: true }),
  ).toHaveAttribute("title", /Older Toolport versions did not record callers/);
  await page.screenshot({ path: path.join(output, "caller-clients.png") });
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.goto(`${baseURL}/fixtures/?sessions&dogfood`);
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  const groupedClients = page.getByRole("region", { name: "Recent client activity" });
  await expect(groupedClients.getByRole("button")).toHaveAttribute(
    "aria-expanded",
    "false",
  );
  await groupedClients.getByRole("button").click();
  await expect(groupedClients.getByText("Codex", { exact: true })).toHaveCount(1);
  await expect(
    groupedClients.getByText(/60 calls today.*Last saw 1,711 tools/),
  ).toBeVisible();
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  // The call list starts open.
  await expect(
    page.getByRole("button", { name: /Recent calls and approvals/ }),
  ).toHaveAttribute("aria-expanded", "true");
  for (const label of [
    "Searched tools",
    "Looked up a tool",
    "Checked Toolport status",
    "Retrieved a tool result",
  ])
    await expect(page.getByText(label, { exact: true })).toBeVisible();
  await expect(page.getByText("1 value masked", { exact: true })).toHaveAttribute(
    "title",
    /before reaching the model/,
  );
  await expect(page.getByText(/5,225 calls recorded/)).toContainText(
    "Showing the latest 5 entries.",
  );
  await expect(page.getByText("Nothing searched yet.", { exact: true })).toHaveCount(0);
  await expect(
    page.getByText("servers used", { exact: true }).locator(".."),
  ).toContainText("1");
  await page.screenshot({ path: path.join(output, "A1-A2-A3-A4-activity-after-r3.png") });
  const counting = page.getByText("How this is measured", { exact: true });
  await expect(counting.locator("..")).not.toHaveAttribute("open");
  await counting.scrollIntoViewIfNeeded();
  await page.screenshot({ path: path.join(output, "A5-savings-after-r2.png") });
  await counting.click();
  await page.screenshot({ path: path.join(output, "A5-savings-details-after-r2.png") });
  await counting.click();
  await page.getByRole("button", { name: /^Discovery/ }).click();
  await expect(page.getByText(/GitHub issues/)).toBeVisible();
  await page.screenshot({ path: path.join(output, "discovery-after-r2.png") });
  await expect(
    page.getByRole("button", { name: /^Per-server breakdown/ }),
  ).toHaveAttribute("aria-expanded", "true");
  await page.screenshot({ path: path.join(output, "server-stats-after-r2.png") });
  await page.getByRole("button", { name: "Clear", exact: true }).click();
  await expect(page.getByRole("dialog")).toContainText("Clear retained activity?");
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.goto(`${baseURL}/fixtures/?tool-changes&profile-drift`);
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  const profileChanges = page.getByRole("button", {
    name: /Cloudflare \(Full API\): 1 tool/,
  });
  await expect(profileChanges).toHaveCount(2);
  await page
    .getByRole("button", { name: "Accept all for this server", exact: true })
    .first()
    .click();
  await expect(profileChanges).toHaveCount(1);
  await expect(
    page.getByText("1 tool is blocked. Review the changes or accept them.", {
      exact: true,
    }),
  ).toBeVisible();
  const profileState = await page.evaluate(() => window.toolportFixture);
  expect(profileState.calls.release_quarantine).toBe(1);
  expect(
    profileState.driftEvents.map(({ profile, blocked }) => ({ profile, blocked })),
  ).toEqual([
    { profile: "local", blocked: false },
    { profile: "work", blocked: true },
  ]);
  await expect
    .poll(
      async () =>
        (await page.evaluate(() => window.toolportFixture)).calls.get_security_events,
    )
    .toBeGreaterThan(profileState.calls.get_security_events);
  await expect(profileChanges).toHaveCount(1);
  await expect(
    page.getByText("1 tool is blocked. Review the changes or accept them.", {
      exact: true,
    }),
  ).toBeVisible();
  await page.reload();
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  await expect(profileChanges).toHaveCount(1);
  await expect(
    page.getByText("1 tool is blocked. Review the changes or accept them.", {
      exact: true,
    }),
  ).toBeVisible();
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.screenshot({ path: path.join(output, "profile-review-still-blocked.png") });
  await page.goto(`${baseURL}/fixtures/`);
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Help and data", exact: true }).click();
  await page.getByRole("button", { name: "Remove Toolport data", exact: true }).click();
  const purgeDialog = page.getByRole("dialog", { name: "Remove Toolport data?" });
  await expect(purgeDialog).toContainText("/fixture/home/.config/Toolport");
  await expect(purgeDialog).toContainText("conduit-mcp");
  await expect(purgeDialog).toContainText("Toolport-removal-report.json");
  await page.screenshot({
    path: path.join(output, "settings-purge-confirmation.png"),
    animations: "disabled",
  });
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  expect((await page.evaluate(() => window.toolportFixture)).missing).toEqual([]);
  await page.setViewportSize({ width: 480, height: 360 });
  await page.goto(`${baseURL}/fixtures/?dogfood`);
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  const clientRows = page.locator(".toolport-list > button");
  await expect(clientRows.first()).toBeVisible();
  expect(
    await clientRows.evaluateAll((rows) =>
      rows.every((row) => row.scrollWidth <= row.clientWidth),
    ),
  ).toBe(true);
  await page.screenshot({ path: path.join(output, "clients-narrow.png") });
  await page.getByRole("button", { name: "Activity", exact: true }).click();
  await expect(page.getByText("Protection active.", { exact: true })).toBeVisible();
  const activityReads = await page.evaluate(
    () => window.toolportFixture.calls.get_audit_log,
  );
  const revisionReads = await page.evaluate(
    () => window.toolportFixture.calls.activity_revision,
  );
  await expect
    .poll(() => page.evaluate(() => window.toolportFixture.calls.activity_revision))
    .toBeGreaterThan(revisionReads);
  expect(await page.evaluate(() => window.toolportFixture.calls.get_audit_log)).toBe(
    activityReads,
  );
  await page.screenshot({ path: path.join(output, "activity-narrow-idle.png") });
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto(`${baseURL}/fixtures/?claude-profiles`);
  await page.getByRole("button", { name: "Clients", exact: true }).click();
  const claudeGroup = page.getByRole("button", {
    name: "Claude Code profiles",
    exact: true,
  });
  await expect(claudeGroup).toHaveAttribute("aria-expanded", "true");
  await expect(claudeGroup).toContainText("3 profiles");
  await expect(claudeGroup).toContainText("1 of 3 connected");
  await expect(page.getByText(/^Also found ~\/\.claude:/)).toBeVisible();
  const codexGroup = page.getByRole("button", { name: "Codex profiles", exact: true });
  await expect(codexGroup).toHaveAttribute("aria-expanded", "true");
  await expect(codexGroup).toContainText("3 profiles");
  await expect(codexGroup).toContainText("1 of 3 connected");
  await expect(page.getByRole("button", { name: /^codex-work/ })).toBeVisible();
  await page.screenshot({ path: path.join(output, "clients-claude-profiles.png") });
  await page.getByRole("button", { name: "Show", exact: true }).click();
  await expect(
    page.getByRole("button", { name: /^~\/\.claude\s*me@work/ }),
  ).toBeVisible();
  await page.setViewportSize({ width: 820, height: 1000 });
  await page.screenshot({
    path: path.join(output, "clients-claude-profiles-narrow.png"),
  });
  await page.getByRole("button", { name: /^claude2/ }).click();
  await expect(
    page.getByRole("heading", { name: "Claude Code (claude2)", exact: true }),
  ).toBeVisible();
  // Column hints must not move the grid when entered by pointer or keyboard.
  for (const width of [1440, 1024]) {
    await page.setViewportSize({ width, height: 900 });
    await page.goto(`${baseURL}/fixtures/`);
    await page.getByRole("button", { name: "Skills", exact: true }).click();
    const skills = page.getByRole("region", { name: "Skills", exact: true });
    const agent = skills.getByRole("button", { name: "Show only skills Codex finds" });
    const header = agent.locator("../..");
    await page.evaluate(() => document.fonts.ready);
    const height = (await header.boundingBox()).height;
    await agent.hover();
    expect((await header.boundingBox()).height).toBe(height);
    const dot = skills
      .getByRole("button", { name: /screenshot/ })
      .getByRole("img", { name: "Codex: Off" });
    await dot.hover();
    expect((await header.boundingBox()).height).toBe(height);
    await page.mouse.move(0, 0);
    await agent.focus();
    expect((await header.boundingBox()).height).toBe(height);
    await page.screenshot({
      path: path.join(output, `skills-column-focus-${width}.png`),
    });
  }
  // With many agents the detail pane moves under the list, and in a narrower window each name
  // moves above its dots, so no width cuts a name short.
  await page.goto(`${baseURL}/fixtures/?many-agents`);
  await page.getByRole("button", { name: "Skills", exact: true }).click();
  for (const width of [960, 1100, 1330, 1600]) {
    await page.setViewportSize({ width, height: 900 });
    const name = page
      .getByRole("region", { name: "Skills", exact: true })
      .getByText("release-notes", { exact: true });
    await expect
      .poll(() =>
        name.evaluate((el) => el.clientWidth > 0 && el.scrollWidth <= el.clientWidth),
      )
      .toBe(true);
    await page.screenshot({ path: path.join(output, `skills-many-agents-${width}.png`) });
  }
  await page.setViewportSize({ width: 1240, height: 900 });
  await page.goto(`${baseURL}/fixtures/?logos`);
  await expect(page.getByText("Dark logo fixture")).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
  await expect
    .poll(() =>
      page
        .locator("img")
        .evaluateAll((images) =>
          images.every((img) => img.complete && img.naturalWidth > 0),
        ),
    )
    .toBe(true);
  // Wait for CSS mask assets too, so screenshots do not capture blank logos.
  await page.evaluate(async () => {
    await Promise.all(
      [...document.querySelectorAll("[style]")].map(async (element) => {
        const match = getComputedStyle(element).maskImage.match(/^url\("?(.*?)"?\)$/);
        if (!match) return;
        const image = new Image();
        image.src = match[1];
        await image.decode();
      }),
    );
  });
  await page.screenshot({ path: path.join(output, "logos.png"), fullPage: true });
  expect(errors).toEqual([]);
  console.log(`Browser smoke passed. Screenshots: ${output}`);
} catch (error) {
  if (page) {
    await page.screenshot({ path: path.join(output, "failure.png") }).catch(() => {});
    await writeFile(path.join(output, "failure.html"), await page.content()).catch(
      () => {},
    );
  }
  console.error(`Browser smoke failed. Artifacts: ${output}`);
  throw error;
} finally {
  await writeFile(path.join(output, "errors.json"), JSON.stringify(errors, null, 2));
  await context?.tracing.stop({ path: path.join(output, "trace.zip") });
  await browser?.close();
  await server.close();
}
