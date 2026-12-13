// The acceptance run's server: the built page, the room document, and the native relay it dials.
//
// It starts `collab_e2e_room` (a RelayHost carrying the production FormatCodec), serves the trunk
// `dist/web` output at the origin the page is loaded from, and answers the small control endpoints
// the harness and the test use to read what the relay and each replica actually hold. Everything
// stays on 127.0.0.1; nothing is logged that carries a document.

import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { readFile } from "node:fs/promises";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, extname, join, normalize, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "..", "..", "..");
const dist = process.env.PC_E2E_DIST || resolve(root, "dist", "web");
const relayBin = process.env.PC_RELAY_BIN || resolve(root, "target", "debug", "examples", "collab_e2e_room");
const port = Number(process.env.PC_E2E_PORT || 8788);

const workdir = await mkdtemp(join(tmpdir(), "photocraft-e2e-"));
const docPath = resolve(workdir, "room.pcraft");

const relay = spawn(relayBin, ["--doc", docPath, "--addr", "127.0.0.1:0"], { stdio: ["pipe", "pipe", "inherit"] });
relay.on("error", (error) => {
  console.error("the relay did not start:", error.message);
  process.exit(1);
});

let wsUrl = null;
let resolveReady;
const ready = new Promise((resolve) => (resolveReady = resolve));
let chain = Promise.resolve();
let pending = null;

createInterface({ input: relay.stdout }).on("line", (line) => {
  if (line.startsWith("ws=")) {
    wsUrl = line.slice(3).trim();
    resolveReady();
    return;
  }
  if (pending) {
    const resolve = pending;
    pending = null;
    resolve(line);
  }
});

function command(text) {
  // One command at a time, so a reply cannot land on the wrong request.
  const run = chain.then(
    () =>
      new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`the relay did not answer ${text}`)), 15000);
        pending = (line) => {
          clearTimeout(timer);
          resolve(line);
        };
        relay.stdin.write(`${text}\n`);
      }),
  );
  chain = run.catch(() => {});
  return run;
}

const mime = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".wasm": "application/wasm",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".svg": "image/svg+xml",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".ico": "image/x-icon",
  ".map": "application/json; charset=utf-8",
};

async function body(request) {
  const chunks = [];
  for await (const chunk of request) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
}

function send(response, status, type, data) {
  response.writeHead(status, { "content-type": type, "cache-control": "no-store" });
  response.end(data);
}

await ready;

const server = createServer(async (request, response) => {
  try {
    const url = new URL(request.url, `http://127.0.0.1:${port}`);
    if (url.pathname === "/api/relay-url") {
      return send(response, 200, "application/json", JSON.stringify({ url: wsUrl }));
    }
    if (url.pathname === "/api/dump") {
      return send(response, 200, "application/json", await command("dump"));
    }
    if (url.pathname === "/api/decode" && request.method === "POST") {
      return send(response, 200, "application/json", await command(`decode ${await body(request)}`));
    }
    if (url.pathname === "/room.pcraft") {
      return send(response, 200, "application/octet-stream", await readFile(docPath));
    }
    if (url.pathname === "/" || url.pathname === "/harness.html") {
      return send(response, 200, mime[".html"], await readFile(join(here, "harness.html")));
    }
    // Everything else is a trunk asset under dist/web. Keep the path inside it.
    const target = normalize(join(dist, url.pathname));
    if (!target.startsWith(dist)) {
      return send(response, 403, "text/plain", "outside the build");
    }
    const data = await readFile(target);
    send(response, 200, mime[extname(target)] || "application/octet-stream", data);
  } catch (error) {
    send(response, 404, "text/plain", String(error));
  }
});

server.listen(port, "127.0.0.1", () => {
  console.log(`photocraft e2e: http://127.0.0.1:${port}/harness.html  relay ${wsUrl}`);
});

function stop() {
  try { relay.stdin.write("stop\n"); } catch {}
  relay.kill();
  server.close();
  process.exit(0);
}
process.on("SIGINT", stop);
process.on("SIGTERM", stop);
