#!/usr/bin/env node
// Keep one MCP client connection open over stdio, the way a running AI client
// does, and make calls on it when asked.
//
// usage: mcp-session.mjs <entry.json> <dir>
//   <dir>/ready            written once connected: {"serverInfo": ..., "pid": ...}
//   <dir>/<name>.request   {"tool": "...", "arguments": {...}}, or {} to list tools
//   <dir>/<name>.result    the answer: {"ok": true, "text": "..."}
//   <dir>/close            disconnects, then the process exits
// Requests may overlap. When the connection breaks, every request without an
// answer gets {"ok": false} and the process exits 1.

import {
  existsSync,
  readFileSync,
  readdirSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import process from "node:process";
import { connect, resultText } from "./mcp-client.mjs";

const [entryPath, dir] = process.argv.slice(2);
if (!entryPath || !dir) {
  process.stderr.write("usage: mcp-session.mjs <entry.json> <dir>\n");
  process.exit(2);
}

// Renamed into place, so a reader never sees half a file.
function write(name, value) {
  const file = path.join(dir, name);
  writeFileSync(`${file}.tmp`, `${JSON.stringify(value)}\n`);
  renameSync(`${file}.tmp`, file);
}

const client = connect(JSON.parse(readFileSync(entryPath, "utf8")));
const seen = new Set();
const open = new Set();
let closing = false;

async function answer(name) {
  open.add(name);
  let result;
  try {
    const { tool, arguments: args = {} } = JSON.parse(
      readFileSync(path.join(dir, `${name}.request`), "utf8"),
    );
    if (tool) {
      const reply = await client.request("tools/call", { name: tool, arguments: args });
      result = { ok: !reply?.isError, text: resultText(reply) };
    } else {
      const reply = await client.request("tools/list", {});
      result = { ok: true, text: (reply?.tools || []).map((t) => t.name).join("\n") };
    }
  } catch (e) {
    result = { ok: false, text: e.message };
  }
  if (open.delete(name)) write(`${name}.result`, result);
}

function ended(why) {
  const ok = closing && client.invalidStdout.length === 0;
  for (const name of open) write(`${name}.result`, { ok: false, text: why });
  open.clear();
  process.stdout.write(
    `${JSON.stringify({ ok, why, invalidStdout: client.invalidStdout.slice(0, 10), stderr: client.stderr.trim().split("\n").slice(-20) }, null, 2)}\n`,
  );
  process.exit(ok ? 0 : 1);
}
client.child.on("error", (e) => ended(`spawn failed: ${e.message}`));
client.child.on("exit", (code, signal) => ended(`gateway exited (${code ?? signal})`));
client.child.stdin.on("error", () => {}); // the exit handler reports it

const init = await client.initialize();
write("ready", { serverInfo: init?.serverInfo, pid: client.child.pid });
setInterval(() => {
  if (closing) return;
  if (existsSync(path.join(dir, "close"))) {
    closing = true;
    client.child.stdin.end();
    return;
  }
  for (const file of readdirSync(dir)) {
    if (!file.endsWith(".request") || seen.has(file)) continue;
    seen.add(file);
    void answer(file.slice(0, -".request".length));
  }
}, 100);
