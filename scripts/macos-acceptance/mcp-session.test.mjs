// Tests for mcp-session.mjs against mock-mcp.mjs. Run: node --test scripts/macos-acceptance/mcp-session.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import {
  copyFileSync,
  existsSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import { once } from "node:events";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));

async function until(file) {
  const deadline = Date.now() + 20_000;
  while (!existsSync(file)) {
    assert.ok(Date.now() < deadline, `${file} never appeared`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  return readFileSync(file, "utf8");
}

async function session() {
  const dir = mkdtempSync(path.join(tmpdir(), "mcp-session-"));
  const mock = path.join(dir, "mock-mcp.mjs"); // hold keeps its files beside the script
  copyFileSync(path.join(here, "mock-mcp.mjs"), mock);
  const entry = path.join(dir, "entry.json");
  writeFileSync(
    entry,
    JSON.stringify({
      command: process.execPath,
      args: [mock],
      env: { MOCK_API_TOKEN: "abc" },
    }),
  );
  const child = spawn(process.execPath, [path.join(here, "mcp-session.mjs"), entry, dir]);
  const exited = once(child, "exit").then(([code]) => code);
  const { pid, serverInfo } = JSON.parse(await until(path.join(dir, "ready")));
  assert.equal(serverInfo.name, "mock-acceptance");
  return {
    dir,
    exited,
    pid,
    send(name, request) {
      writeFileSync(path.join(dir, "draft"), JSON.stringify(request));
      renameSync(path.join(dir, "draft"), path.join(dir, `${name}.request`));
    },
    result: async (name) => JSON.parse(await until(path.join(dir, `${name}.result`))),
  };
}

test("answers other calls while one is held, then closes cleanly", async () => {
  const s = await session();
  s.send("long", { tool: "hold", arguments: { message: "held" } });
  await until(path.join(s.dir, "holding"));
  s.send("quick", { tool: "echo", arguments: { message: "hi" } });
  assert.deepEqual(await s.result("quick"), { ok: true, text: "hi" });
  s.send("list", {});
  assert.match((await s.result("list")).text, /^check_secret$/m);
  assert.equal(existsSync(path.join(s.dir, "long.result")), false);
  writeFileSync(path.join(s.dir, "release-hold"), "");
  assert.deepEqual(await s.result("long"), { ok: true, text: "held" });
  writeFileSync(path.join(s.dir, "close"), "");
  assert.equal(await s.exited, 0);
});

test("reports an unknown tool and a connection that breaks mid-call", async () => {
  const s = await session();
  s.send("missing", { tool: "missing" });
  assert.equal((await s.result("missing")).ok, false);
  s.send("long", { tool: "hold", arguments: { message: "held" } });
  await until(path.join(s.dir, "holding"));
  process.kill(s.pid, "SIGKILL");
  assert.deepEqual(await s.result("long"), {
    ok: false,
    text: "gateway exited (SIGKILL)",
  });
  assert.equal(await s.exited, 1);
});
