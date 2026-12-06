// Pins SBS-874: branch protection required contexts are only the check named
// "Build + test". If that name sits on the Linux-only job again, a red Windows
// keyring run or a red install.ps1 Pester job cannot block merge.
//
// These assertions run against the PARSED .github/workflows/ci.yml, not raw
// text. Substring checks were not enough: `windows-latest` also appears in
// step `if:` guards, so dropping it from `strategy.matrix.os` used to keep a
// text-matching test green while the Windows cell never ran. Likewise the gate
// job carries `if: always()`, so a step that only echoes the dependency
// results would keep the required check green while Linux, the Rust matrix, or
// install.ps1 was red. Each helper below is exercised against a fixture that
// reopens the hole, so a helper that stops biting fails its own test.
import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { parse } from "yaml";

/** The single required context configured in branch protection. */
const REQUIRED_CHECK_NAME = "Build + test";

/** Jobs that must be green before the required check can be green. */
const GATED_JOB_IDS = [
  "clippy",
  "rustfmt",
  "build-test",
  "cross-platform-rust",
  "installer-script",
  "installer-script-bash",
  "pinned-install-urls",
];

interface WorkflowStep {
  name?: string;
  if?: string;
  run?: string;
  uses?: string;
  with?: Record<string, string>;
  shell?: string;
  env?: Record<string, string>;
  "continue-on-error"?: boolean;
}

interface RunDefaults {
  run?: { shell?: string };
}

interface WorkflowJob {
  name?: string;
  if?: string;
  needs?: string | string[];
  "runs-on"?: string | string[];
  "continue-on-error"?: boolean;
  defaults?: RunDefaults;
  strategy?: { "fail-fast"?: boolean; matrix?: Record<string, unknown> };
  steps?: WorkflowStep[];
}

interface Workflow {
  defaults?: RunDefaults;
  jobs?: Record<string, WorkflowJob>;
}

type ParsedWorkflow = Workflow & { jobs: Record<string, WorkflowJob> };

function parseWorkflow(source: string): ParsedWorkflow {
  const workflow = parse(source) as Workflow | null;
  const jobs = workflow?.jobs;
  if (!workflow || !jobs || typeof jobs !== "object") {
    throw new Error("workflow has no jobs: block");
  }
  return { ...workflow, jobs };
}

/** GitHub falls back to the job id when a job has no display `name:`. */
function jobsWithCheckName(
  jobs: Record<string, WorkflowJob>,
  checkName: string,
): [string, WorkflowJob][] {
  return Object.entries(jobs).filter(([id, job]) => (job.name ?? id) === checkName);
}

function needsOf(job: WorkflowJob): string[] {
  const needs = job.needs;
  if (needs === undefined) return [];
  return Array.isArray(needs) ? needs : [needs];
}

/** The `strategy.matrix.os` list, or undefined when it is absent or dynamic. */
// cross-platform-rust takes its matrix from the select job, which writes
// ci-policy.mjs headlessMatrix(full). Only that exact expression resolves; any
// other dynamic matrix stays undefined.
const POLICY_MATRIX = "${{ fromJSON(needs.changes.outputs.headless_matrix) }}";

type MatrixEntry = { os: string };

async function fullPolicyMatrix(): Promise<MatrixEntry[]> {
  const path = join(process.cwd(), ".github/scripts/ci-policy.mjs");
  const policy = (await import(/* @vite-ignore */ path)) as {
    headlessMatrix: (full: boolean) => MatrixEntry[];
  };
  return policy.headlessMatrix(true);
}

function matrixOs(job: WorkflowJob, policy: MatrixEntry[] = []): string[] | undefined {
  const matrix = job.strategy?.matrix;
  if (matrix?.include === POLICY_MATRIX && matrix.os === undefined)
    return policy.map((entry) => entry.os);
  const os = matrix?.os;
  if (!Array.isArray(os)) return undefined;
  return os.map(String);
}

/** Every `run:` script in the job, flattened, regardless of step guards. */
function runScripts(job: WorkflowJob): string[] {
  return (job.steps ?? []).flatMap((step) => (step.run ? [step.run] : []));
}

/** `test` / `[` only mean the POSIX builtins under one of these. */
const POSIX_SHELLS = new Set(["bash", "sh"]);

function runsOnLabels(job: WorkflowJob): string[] {
  const runsOn = job["runs-on"];
  if (typeof runsOn === "string") return [runsOn];
  if (Array.isArray(runsOn)) return runsOn.map(String);
  return [];
}

/**
 * Whether the step's script is run by a POSIX shell, so that a failing `test`
 * aborts it (GitHub runs `bash -e {0}` / `sh -e {0}`).
 *
 * With no `shell:` the default follows the runner, and on Windows runners that
 * default is `pwsh`, where `test` is not the comparison builtin and the exit
 * code stops tracking the comparison. So an unset `shell:` only counts when
 * the runner is plainly not Windows; anything unrecognised is rejected.
 */
function stepUsesPosixShell(
  workflow: Workflow,
  job: WorkflowJob,
  step: WorkflowStep,
): boolean {
  const shell = step.shell ?? job.defaults?.run?.shell ?? workflow.defaults?.run?.shell;
  if (shell !== undefined) return POSIX_SHELLS.has(shell.trim());
  const labels = runsOnLabels(job);
  return labels.length > 0 && labels.every((label) => /^(ubuntu|macos)-/.test(label));
}

// Matches `test "${{ needs.x.result }}" = "success"` and the `[ ... ]` /
// `[[ ... ]]` spellings, with or without quotes, `=` or `==`. Anchoring the
// left side keeps `if test ...` and commented-out lines out.
const RESULT_COMPARISON =
  /(?:^|\n|;|&&|\|\|)[ \t]*(?:test|\[\[?)[ \t]+"?\$\{\{[ \t]*needs\.([A-Za-z0-9_-]+)\.result[ \t]*\}\}"?[ \t]*={1,2}[ \t]*"?success"?/g;

// `test ... || <anything>` is a compound command whose status is the right
// side, so under `set -e` the comparison no longer aborts the step. Only a
// right side that itself fails keeps the line fail-closed.
const FAILING_FALLBACK =
  /^[ \t]*\|\|[ \t]*(?:exit[ \t]+[1-9][0-9]*|false)[ \t]*;?[ \t]*$/;

/**
 * Dependency ids that the job actually gates on: ids whose
 * `needs.<id>.result` is compared against `success` by a shell test that
 * aborts the step on mismatch.
 *
 * Only steps that always run, always count, and can actually fail are
 * considered. `continue-on-error: true`, an `if:` guard that skips the step on
 * failure, a non-POSIX shell, and a `|| true` style fallback all disqualify a
 * comparison, because each one lets the comparison be false while the step
 * still exits 0. A bare `echo "${{ needs.x.result }}"` does not count either:
 * it never changes the exit code.
 */
function failClosedResultChecks(workflow: Workflow, job: WorkflowJob): string[] {
  if (job["continue-on-error"] === true) return [];
  const gatingSteps = (job.steps ?? []).filter((step) => {
    if (step["continue-on-error"] === true) return false;
    if (!stepUsesPosixShell(workflow, job, step)) return false;
    const guard = step.if?.trim();
    return guard === undefined || guard === "always()" || guard === "${{ always() }}";
  });
  const gated = new Set<string>();
  for (const script of gatingSteps.flatMap((step) => (step.run ? [step.run] : []))) {
    for (const match of script.matchAll(RESULT_COMPARISON)) {
      const lineEnd = script.indexOf("\n", match.index + match[0].length);
      const rest = script.slice(
        match.index + match[0].length,
        lineEnd === -1 ? undefined : lineEnd,
      );
      const swallowed = rest.includes("||") && !FAILING_FALLBACK.test(rest);
      if (!swallowed) gated.add(match[1]);
    }
  }
  return [...gated].sort();
}

const ciYaml = readFileSync(
  join(process.cwd(), ".github", "workflows", "ci.yml"),
  "utf8",
);
const ci = parseWorkflow(ciYaml);
const jobs = ci.jobs;

describe("CI required merge gate (SBS-874)", () => {
  it("puts the required check name on a gate that needs Windows rust and install.ps1", () => {
    const named = jobsWithCheckName(jobs, REQUIRED_CHECK_NAME);
    expect(named).toHaveLength(1);
    const [id, gate] = named[0];
    expect(id).not.toBe("build-test");
    // Without always() the gate is skipped when a dependency fails, and a
    // skipped required check does not block merge.
    expect(gate.if?.trim()).toBe("always()");
    expect(needsOf(gate)).toEqual(expect.arrayContaining(GATED_JOB_IDS));
    expect(needsOf(gate)).toEqual(expect.arrayContaining(["clippy", "rustfmt"]));
  });

  it("passes every dependency to the fail-closed selected-check policy", () => {
    const [, gate] = jobsWithCheckName(jobs, REQUIRED_CHECK_NAME)[0];
    expect(gate["continue-on-error"]).not.toBe(true);
    expect(needsOf(gate)).toEqual(
      expect.arrayContaining(["changes", "frontend", "frontend-smoke", ...GATED_JOB_IDS]),
    );
    const steps = (gate.steps ?? []).filter(
      (step) => step.run === "node .github/scripts/ci-policy.mjs gate",
    );
    expect(steps).toHaveLength(1);
    const step = steps[0];
    expect(step.if).toBeUndefined();
    expect(step["continue-on-error"]).not.toBe(true);
    expect(step.env?.CI_NEEDS).toBe("${{ toJSON(needs) }}");
    expect(runScripts(jobs.changes).join("\n")).toContain(
      "node --test .github/scripts/ci-policy.test.mjs",
    );
  });

  it("requires strict lint commands and pins both Rust lint toolchains", () => {
    const clippy = jobs.clippy;
    expect(clippy["continue-on-error"]).not.toBe(true);
    expect(clippy.strategy?.matrix?.include).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          shell: "headless",
          features: "search-static,test-support",
        }),
        expect.objectContaining({
          shell: "desktop",
          features: "search-static,test-support,desktop",
        }),
        expect.objectContaining({
          shell: "gtk",
          features: "search-static,test-support,gtk-desktop",
        }),
      ]),
    );
    const lint = clippy.steps?.find((step) => step.name === "Clippy");
    expect(lint?.run).toContain(
      "--no-default-features --features ${{ matrix.features }} --all-targets -- -D warnings",
    );
    expect(lint?.["continue-on-error"]).not.toBe(true);
    for (const id of ["clippy", "rustfmt"]) {
      const toolchain = jobs[id].steps?.find((step) =>
        step.uses?.startsWith("dtolnay/rust-toolchain@"),
      );
      expect(toolchain?.with?.toolchain).toBe("1.99.0");
    }
    expect(runScripts(jobs.rustfmt).join("\n")).toContain(
      'python3 scripts/check-rustfmt.py --base "$base"',
    );
    expect(runScripts(jobs.rustfmt).join("\n")).toContain(
      'base="$(git rev-parse HEAD^)"',
    );
    expect(runScripts(jobs.rustfmt).join("\n")).not.toContain("--max-parents=0");
    // The Linux suite is split into disjoint groups that together cover
    // everything `npm run test:rust` runs (--lib --bins --tests).
    expect(runScripts(jobs["build-test"]).join("\n")).toContain(
      "dbus-run-session -- cargo nextest run --manifest-path src-tauri/Cargo.toml --profile ci --features test-support,search-static ${{ matrix.targets }}",
    );
    const groups = (jobs["build-test"].strategy?.matrix?.include ?? []) as {
      targets: string;
    }[];
    expect(groups.map((group) => group.targets)).toEqual(["--lib --bins", "--test '*'"]);
    const manifest = JSON.parse(
      readFileSync(join(process.cwd(), "package.json"), "utf8"),
    );
    expect(manifest.scripts.lint).toBe("eslint . --max-warnings 0");
  });

  it("keeps the Linux suite under a different check name", () => {
    expect(jobs["build-test"]?.name).toBe("Linux build + test (${{ matrix.group }})");
  });

  it("still runs install.ps1 Pester as Installer script tests", () => {
    const job = jobs["installer-script"];
    expect(job).toBeDefined();
    expect(job.name).toBe("Installer script tests");
    expect(job["runs-on"]).toBe("windows-latest");
    expect(runScripts(job).join("\n")).toContain("scripts/install.Tests.ps1");
  });

  // SBS-902: the bash suite existed for months without CI ever running it,
  // so install.sh's download verification had no coverage on the one
  // installer piped into bash. Being in the gate proves the job ran; this
  // proves it runs the suite.
  it("still runs install.sh's bash suite as Installer script tests (bash)", () => {
    const job = jobs["installer-script-bash"];
    expect(job).toBeDefined();
    expect(job.name).toBe("Installer script tests (bash)");
    expect(runsOnLabels(job)).toEqual(["ubuntu-22.04"]);
    expect(runScripts(job).join("\n")).toContain("bash scripts/install.Tests.bash");
  });

  // SBS-894: being in the gate's `needs` only proves the job ran. A job that
  // greps for nothing is green forever, so the gate would keep passing while
  // the control it names does nothing.
  it("still greps every movable ref in the pinned-URL job", () => {
    const job = jobs["pinned-install-urls"];
    expect(job).toBeDefined();
    const script = runScripts(job).join("\n");
    expect(script).toContain("git grep");
    for (const movableRef of ["main", "master", "HEAD"]) {
      expect(script, `${movableRef}/scripts/ is not covered`).toContain(movableRef);
    }
    // The grep is only a gate if a hit exits non-zero.
    expect(script).toMatch(/exit 1/);
  });

  it("still runs Windows keyring tests on a windows-latest matrix cell", async () => {
    const job = jobs["cross-platform-rust"];
    expect(job).toBeDefined();
    // The list itself, not a substring of the block: `windows-latest` also
    // appears in step `if:` guards, so those must not stand in for a cell.
    expect(matrixOs(job, await fullPolicyMatrix())).toContain("windows-latest");
    expect(runScripts(job).join("\n")).toContain("scripts/test-rust-windows.ps1");
  });
});

// Fixtures that reopen the exact holes above. If a helper stops biting, these
// stop failing and this block goes red.
describe("the gate assertions reject a workflow that reopens the hole", () => {
  it("rejects a gate step that only echoes the dependency results", () => {
    const fixture = parseWorkflow(`
jobs:
  merge-gate:
    name: Build + test
    if: always()
    needs: [clippy, rustfmt, build-test, cross-platform-rust, installer-script, installer-script-bash, pinned-install-urls]
    runs-on: ubuntu-22.04
    steps:
      - name: Require everything
        run: |
          echo "clippy=\${{ needs.clippy.result }}"
          echo "rustfmt=\${{ needs.rustfmt.result }}"
          echo "build-test=\${{ needs.build-test.result }}"
          echo "cross-platform-rust=\${{ needs.cross-platform-rust.result }}"
          echo "installer-script=\${{ needs.installer-script.result }}"
          echo "installer-script-bash=\${{ needs.installer-script-bash.result }}"
          echo "pinned-install-urls=\${{ needs.pinned-install-urls.result }}"
`);
    const gate = jobsWithCheckName(fixture.jobs, REQUIRED_CHECK_NAME)[0][1];
    // Passes the name / always() / needs assertions, but gates nothing.
    expect(needsOf(gate)).toEqual(expect.arrayContaining(GATED_JOB_IDS));
    expect(failClosedResultChecks(fixture, gate)).toEqual([]);
  });

  it("rejects result checks parked behind continue-on-error or a skip guard", () => {
    const fixture = parseWorkflow(`
jobs:
  merge-gate:
    name: Build + test
    if: always()
    needs: [build-test, cross-platform-rust, installer-script]
    runs-on: ubuntu-22.04
    steps:
      - name: Soft check
        continue-on-error: true
        run: test "\${{ needs.build-test.result }}" = "success"
      - name: Guarded check
        if: needs.cross-platform-rust.result == 'success'
        run: test "\${{ needs.cross-platform-rust.result }}" = "success"
      - name: Real check
        run: test "\${{ needs.installer-script.result }}" = "success"
`);
    const gate = jobsWithCheckName(fixture.jobs, REQUIRED_CHECK_NAME)[0][1];
    expect(failClosedResultChecks(fixture, gate)).toEqual(["installer-script"]);
  });

  it("rejects a comparison whose failure is swallowed by a fallback", () => {
    const fixture = parseWorkflow(`
jobs:
  merge-gate:
    name: Build + test
    if: always()
    needs: [build-test, cross-platform-rust, installer-script]
    runs-on: ubuntu-22.04
    steps:
      - name: Require everything
        run: |
          test "\${{ needs.build-test.result }}" = "success" || true
          test "\${{ needs.cross-platform-rust.result }}" = "success" || exit 0
          test "\${{ needs.installer-script.result }}" = "success" || exit 1
`);
    const gate = jobsWithCheckName(fixture.jobs, REQUIRED_CHECK_NAME)[0][1];
    // All three compare against success, but only the last one can fail.
    expect(failClosedResultChecks(fixture, gate)).toEqual(["installer-script"]);
  });

  it("rejects comparisons run by a shell where test is not the POSIX builtin", () => {
    const script = `
        run: |
          test "\${{ needs.clippy.result }}" = "success"
          test "\${{ needs.rustfmt.result }}" = "success"
          test "\${{ needs.build-test.result }}" = "success"
          test "\${{ needs.cross-platform-rust.result }}" = "success"
          test "\${{ needs.installer-script.result }}" = "success"
          test "\${{ needs.installer-script-bash.result }}" = "success"
          test "\${{ needs.pinned-install-urls.result }}" = "success"`;
    const gateWith = (extra: string, runsOn = "ubuntu-22.04") =>
      parseWorkflow(`
jobs:
  merge-gate:
    name: Build + test
    if: always()
    needs: [clippy, rustfmt, build-test, cross-platform-rust, installer-script, installer-script-bash, pinned-install-urls]
    runs-on: ${runsOn}
    steps:
      - name: Require everything${extra}${script}
`);

    const posix = gateWith("");
    expect(failClosedResultChecks(posix, posix.jobs["merge-gate"])).toEqual(
      [...GATED_JOB_IDS].sort(),
    );

    // pwsh has no POSIX `test`, so the exit code stops tracking the comparison.
    const pwsh = gateWith("\n        shell: pwsh");
    expect(failClosedResultChecks(pwsh, pwsh.jobs["merge-gate"])).toEqual([]);

    // Same hole with no `shell:` at all: GitHub defaults Windows runners to pwsh.
    const windows = gateWith("", "windows-latest");
    expect(failClosedResultChecks(windows, windows.jobs["merge-gate"])).toEqual([]);
  });

  it("rejects a matrix that mentions windows-latest only in step guards", () => {
    const fixture = parseWorkflow(`
jobs:
  cross-platform-rust:
    name: Headless Rust tests (\${{ matrix.os }})
    strategy:
      matrix:
        os: [ubuntu-22.04, macos-latest]
    runs-on: \${{ matrix.os }}
    steps:
      - name: Rust tests (Windows, no desktop)
        if: matrix.os == 'windows-latest'
        run: powershell -ExecutionPolicy Bypass -File scripts/test-rust-windows.ps1
`);
    const job = fixture.jobs["cross-platform-rust"];
    // The old substring pins both still pass on this workflow.
    expect(JSON.stringify(job)).toContain("windows-latest");
    expect(runScripts(job).join("\n")).toContain("scripts/test-rust-windows.ps1");
    // The parsed matrix does not.
    expect(matrixOs(job)).not.toContain("windows-latest");
  });
});
