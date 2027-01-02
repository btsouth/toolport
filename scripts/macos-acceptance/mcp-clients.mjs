#!/usr/bin/env node
// Clients that stay connected: one stdio MCP connection per entry, until this
// process is killed. GET /<n>/<tool>?message=... calls a tool on connection <n>
// and answers with the text of the result or the error.
//
// usage: mcp-clients.mjs <port> <entry.json>...

import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import process from "node:process";
import { createInterface } from "node:readline";

async function connect(file) {
  const entry = JSON.parse(readFileSync(file, "utf8"));
  const child = spawn(entry.command, entry.args || [], {
    env: { ...process.env, ...entry.env },
    stdio: ["pipe", "pipe", "inherit"],
  });
  const send = (msg) =>
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...msg })}\n`);
  const waiting = new Map();
  createInterface({ input: child.stdout }).on("line", (line) => {
    const msg = JSON.parse(line);
    waiting.get(msg.id)?.(msg);
  });
  let id = 0;
  const request = (method, params) =>
    new Promise((resolve) => {
      waiting.set(++id, resolve);
      send({ id, method, params });
    });
  await request("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "macos-acceptance", version: "1.0.0" },
  });
  send({ method: "notifications/initialized" });
  return request;
}

const [port, ...entries] = process.argv.slice(2);
const clients = await Promise.all(entries.map(connect));
createServer(async (req, res) => {
  const { pathname, searchParams } = new URL(req.url, "http://localhost");
  const [, n, name] = pathname.split("/");
  const args = Object.fromEntries(searchParams);
  const reply = await clients[n]("tools/call", { name, arguments: args });
  res.end(reply.error?.message ?? reply.result.content[0].text);
}).listen(Number(port), "127.0.0.1");
