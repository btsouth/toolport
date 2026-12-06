// Build the toolport-gateway binary and stage it where Tauri's `externalBin`
// bundler expects it: `src-tauri/binaries/toolport-gateway-<target-triple><ext>`.
// Runs as part of `beforeBuildCommand`, so a packaged app always ships a gateway
// matching the target.
//
// By default it builds for the host triple. Set CONDUIT_SIDECAR_TARGET to a target
// triple (e.g. "x86_64-apple-darwin") to cross-build the gateway for that target.
// Pass `--debug` to stage a debug build instead.
import { execSync } from "node:child_process";
import {
  mkdirSync,
  copyFileSync,
  existsSync,
  writeFileSync,
  chmodSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { join } from "node:path";

function hostTriple() {
  const out = execSync("rustc -vV", { encoding: "utf8" });
  const line = out.split("\n").find((l) => l.startsWith("host:"));
  if (!line) throw new Error("could not determine host target triple from `rustc -vV`");
  return line.split(":")[1].trim();
}

const debug = process.argv.includes("--debug");
const profile = debug ? "debug" : "release";
const ext = process.platform === "win32" ? ".exe" : "";
const requested = process.env.CONDUIT_SIDECAR_TARGET || "";

const destDir = join("src-tauri", "binaries");
mkdirSync(destDir, { recursive: true });

function gatewayPathFor(triple) {
  const sub = triple ? join(triple, profile) : profile;
  return join("src-tauri", "target", sub, `toolport-gateway${ext}`);
}

// Windows machines without the Visual C++ runtime cannot start a gateway that
// links VCRUNTIME140.dll, and the installer preflight runs it. Tauri links the
// app statically; do the same for the sidecar.
const windowsMsvc = (triple) => /windows-msvc$/.test(triple);
const appleDarwin = (triple) => /-apple-darwin$/.test(triple);

// Match @tauri-apps/cli's MACOSX_DEPLOYMENT_TARGET (merged bundle.macOS.minimumSystemVersion,
// defaulting to "10.13", taking precedence over an inherited shell env var just as
// tauri build does) so the sidecar targets the same macOS floor as the app bundle and
// Cargo does not recompile C/crypto crates (such as ring) twice per build.
function macosDeploymentTarget() {
  let resolved = "10.13";
  for (const name of [
    "tauri.conf.json",
    "tauri.macos.conf.json",
    "tauri.bundle.conf.json",
  ]) {
    const file = join("src-tauri", name);
    if (!existsSync(file)) continue;
    try {
      const conf = JSON.parse(readFileSync(file, "utf8"));
      const macos = conf?.bundle?.macOS;
      if (macos && Object.prototype.hasOwnProperty.call(macos, "minimumSystemVersion")) {
        const min = macos.minimumSystemVersion;
        if (min === null) {
          resolved = undefined;
        } else if (typeof min === "string" && min.trim()) {
          resolved = min.trim();
        } else {
          resolved = "10.13";
        }
      }
    } catch {
      // Ignore malformed optional override files; Tauri validates them during build.
    }
  }
  return resolved ?? process.env.MACOSX_DEPLOYMENT_TARGET;
}

function buildGateway(triple) {
  const targetArg = triple ? `--target ${triple} ` : "";
  const effectiveTriple = triple || hostTriple();
  const staticCrt = windowsMsvc(effectiveTriple);
  const env = { ...process.env };
  if (staticCrt) {
    env.RUSTFLAGS = [process.env.RUSTFLAGS, "-C target-feature=+crt-static"]
      .filter(Boolean)
      .join(" ");
  }
  if (appleDarwin(effectiveTriple)) {
    const deploymentTarget = macosDeploymentTarget();
    if (deploymentTarget) env.MACOSX_DEPLOYMENT_TARGET = deploymentTarget;
  }
  console.log(
    `[sidecar] building toolport-gateway (${profile}) ${triple ? "for " + triple : "(host)"}`,
  );
  execSync(
    `cargo build ${debug ? "" : "--release "}${targetArg}--bin toolport-gateway --no-default-features --features search-static`,
    {
      cwd: "src-tauri",
      stdio: "inherit",
      env,
    },
  );
  const src = gatewayPathFor(triple);
  if (!existsSync(src)) throw new Error(`built gateway not found at ${src}`);
  if (staticCrt && readFileSync(src).includes("VCRUNTIME140.dll", 0, "latin1"))
    throw new Error(
      `${src} still imports VCRUNTIME140.dll; it would not start without the VC++ runtime`,
    );
  return src;
}

// The staged file must carry the triple Tauri will look for at bundle time.
const stagedTriple = requested || hostTriple();
const dest = join(destDir, `toolport-gateway-${stagedTriple}${ext}`);

// Seed a placeholder so Tauri's externalBin check passes at bundle time; we
// overwrite it with the real binary below.
if (!existsSync(dest)) {
  writeFileSync(dest, "");
}

try {
  const src = buildGateway(requested || undefined);
  copyFileSync(src, dest);
} catch (e) {
  // Don't leave the empty placeholder behind - it would ship as a 0-byte gateway.
  rmSync(dest, { force: true });
  throw e;
}

// On macOS/Linux the bundled sidecar must be executable.
if (process.platform !== "win32") {
  chmodSync(dest, 0o755);
}
console.log(`[sidecar] staged -> ${dest}`);
