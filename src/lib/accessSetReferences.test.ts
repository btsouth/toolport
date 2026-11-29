import { describe, expect, it } from "vitest";

import { accessSetReferences } from "./accessSetReferences";
import type { Registry } from "./types";

const registry: Registry = {
  version: 3,
  servers: [],
  activeProfileId: "default",
  profiles: [
    { id: "billing", name: "Billing", enabledServerIds: [] },
    { id: "default", name: "Default", enabledServerIds: [] },
  ],
  clientScopes: { zed: "billing", cursor: "BILLING", codex: "default", vscode: " " },
  httpClients: [
    { id: "client:cursor", label: "Cursor", tokenSha256: "", profile: "Billing" },
    { id: "webui", label: "", tokenSha256: "", profile: "billing" },
    { id: "other", label: "Other", tokenSha256: "", profile: "" },
  ],
  folderProfiles: [
    { path: "/work/a", profile: "billing" },
    { path: "/work/b", profile: "default" },
  ],
};

describe("accessSetReferences", () => {
  it("lists clients, HTTP clients and folders that use the set, by id or name", () => {
    expect(accessSetReferences(registry, "billing")).toEqual([
      "cursor",
      "zed",
      "webui",
      "/work/a",
    ]);
    expect(accessSetReferences(registry, "default")).toEqual(["codex", "/work/b"]);
  });

  it("is empty for an unknown or unused set", () => {
    expect(accessSetReferences(registry, "missing")).toEqual([]);
    expect(
      accessSetReferences(
        { ...registry, clientScopes: {}, httpClients: [], folderProfiles: [] },
        "billing",
      ),
    ).toEqual([]);
  });

  it("prefers exact profile id over name and ignores ambiguous names", () => {
    const shadowed: Registry = {
      ...registry,
      profiles: [
        { id: "my-work", name: "My Work", enabledServerIds: [] },
        { id: "my-work-2", name: "my-work", enabledServerIds: [] },
        { id: "dup-a", name: "Shared", enabledServerIds: [] },
        { id: "dup-b", name: "shared", enabledServerIds: [] },
      ],
      clientScopes: { cursor: "my-work", zed: "Shared" },
      httpClients: [],
      folderProfiles: [],
    };
    expect(accessSetReferences(shadowed, "my-work")).toEqual(["cursor"]);
    expect(accessSetReferences(shadowed, "my-work-2")).toEqual([]);
    expect(accessSetReferences(shadowed, "dup-a")).toEqual([]);
    expect(accessSetReferences(shadowed, "dup-b")).toEqual([]);
  });
});
