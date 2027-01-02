// A stdio MCP client connection for the macOS acceptance scripts: spawn the
// command in a client config entry the way the client would, and exchange
// JSON-RPC lines with it.

import { spawn } from "node:child_process";
import process from "node:process";

export function connect(entry) {
  const child = spawn(entry.command, entry.args || [], {
    env: { ...process.env, ...(entry.env || {}) },
    stdio: ["pipe", "pipe", "pipe"],
  });
  const client = { child, stderr: "", invalidStdout: [] };
  child.stderr.on("data", (d) => {
    client.stderr = `${client.stderr}${d}`.slice(-8192);
  });

  const pending = new Map();
  let nextId = 1;
  let buffer = "";
  child.stdout.on("data", (chunk) => {
    buffer += chunk;
    let nl;
    while ((nl = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        msg = undefined;
      }
      if (!msg || typeof msg !== "object" || msg.jsonrpc !== "2.0") {
        client.invalidStdout.push(line.slice(0, 200));
        continue;
      }
      if (msg.id !== undefined && pending.has(msg.id)) {
        pending.get(msg.id)(msg);
        pending.delete(msg.id);
      }
    }
  });

  const send = (msg) =>
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...msg })}\n`);

  client.request = (method, params) => {
    const id = nextId++;
    send({ id, method, params });
    return new Promise((resolve, reject) => {
      pending.set(id, (msg) =>
        msg.error
          ? reject(new Error(`${method}: ${msg.error.message}`))
          : resolve(msg.result),
      );
    });
  };
  client.initialize = async () => {
    const init = await client.request("initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "macos-acceptance", version: "1.0.0" },
    });
    send({ method: "notifications/initialized" });
    return init;
  };
  return client;
}

export function resultText(result) {
  return (result?.content || []).map((c) => c.text || "").join("\n");
}
