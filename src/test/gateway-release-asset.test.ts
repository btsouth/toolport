// The standalone gateway tarball rides along on the draft release. It must ship
// the same build as the GHCR image, stay a draft upload that cannot publish the
// release or create it first, and never feed the updater manifest.
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { parse } from "yaml";

interface Step {
  uses?: string;
  with?: Record<string, unknown>;
}
interface Job {
  needs?: string | string[];
  uses?: string;
  permissions?: Record<string, string>;
  steps?: Step[];
}

const workflow = (name: string) =>
  parse(readFileSync(join(process.cwd(), ".github", "workflows", name), "utf8")) as {
    jobs: Record<string, Job>;
  };
const needs = (job: Job) => [job.needs ?? []].flat();

describe("standalone gateway release asset", () => {
  const release = workflow("release.yml").jobs;
  const docker = workflow("docker-publish.yml").jobs;

  it("builds with the same reusable workflow as the Docker image", () => {
    expect(release["gateway-binary"].uses).toBe("./.github/workflows/gateway-binary.yml");
    expect(docker["build-gateway"].uses).toBe("./.github/workflows/gateway-binary.yml");
    expect(release["gateway-binary"].permissions).toEqual({ contents: "read" });
    expect(needs(release["gateway-binary"])).toEqual(["version-check"]);
  });

  it("uploads only to the draft the agent plugin job already created", () => {
    const upload = release["gateway-binary-upload"];
    expect(needs(upload).sort()).toEqual(["agent-plugin", "gateway-binary"]);
    const steps = (upload.steps ?? []).filter((s) =>
      s.uses?.startsWith("softprops/action-gh-release@"),
    );
    expect(steps).toHaveLength(1);
    const options = steps[0].with ?? {};
    expect(options.draft).toBe(true);
    expect(options).not.toHaveProperty("make_latest");
    expect(String(options.files).trim().split("\n")).toEqual([
      "gateway/toolport-gateway-linux-x86_64.tar.gz",
      "gateway/toolport-gateway-linux-x86_64.tar.gz.sha256",
    ]);
  });

  it("keeps the updater manifest and installer jobs independent of it", () => {
    for (const [name, job] of Object.entries(release)) {
      if (name === "gateway-binary-upload") continue;
      expect(needs(job), name).not.toContain("gateway-binary");
      expect(needs(job), name).not.toContain("gateway-binary-upload");
    }
    expect(needs(release["updater-manifest"])).toEqual(["build"]);
  });
});
