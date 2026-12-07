import { expect, it, vi } from "vitest";
import { testServer, updateServer } from "./api";
import type { EditorSnapshot } from "./secretKeyChanges";
import type { ProbeResult, Registry, ServerEntry } from "./types";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const entry: ServerEntry = {
  id: "fixture",
  name: "Fixture",
  command: "fixture-only",
  transport: "stdio",
  args: [],
  env: [{ key: "RENAMED_TOKEN", value: null, secret: true }],
  url: null,
  source: "manual",
};
const snapshot: EditorSnapshot = {
  secretsGeneration: 4,
  storedRows: [["ORIGINAL_TOKEN", "RENAMED_TOKEN"]],
};

it("sends the edit and its credential snapshot to the desktop save command", async () => {
  const registry: Registry = {
    version: 3,
    servers: [entry],
    profiles: [],
    activeProfileId: null,
  };
  invoke.mockResolvedValueOnce(registry);
  await expect(updateServer(entry, snapshot)).resolves.toEqual(registry);
  expect(invoke).toHaveBeenLastCalledWith("update_server", { entry, snapshot });
});

it("carries a renamed credential's original identity into a connection test", async () => {
  const result: ProbeResult = {
    serverId: entry.id,
    ok: true,
    toolCount: 3,
    error: null,
    authRequired: false,
  };
  invoke.mockResolvedValueOnce(result);
  await expect(testServer(entry, snapshot)).resolves.toEqual(result);
  expect(invoke).toHaveBeenLastCalledWith("test_server", { entry, snapshot });
});
