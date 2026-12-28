#!/usr/bin/env node
// Exercise the actual Vite proxy against a private mock admin listener.
import assert from "node:assert/strict";
import http from "node:http";
import { fileURLToPath } from "node:url";
import { createServer } from "../web/node_modules/vite/dist/node/index.js";

const web = fileURLToPath(new URL("../web/", import.meta.url));
process.chdir(web);
let requests = 0;
const admin = http.createServer((req, res) => {
  requests++;
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify({ method: req.method, url: req.url }));
});
await new Promise((resolve) => admin.listen(0, "127.0.0.1", resolve));
process.env.ORBWEB_ADMIN = `http://127.0.0.1:${admin.address().port}`;
let vite;
try {
  vite = await createServer({
    root: web,
    configFile: `${web}vite.config.ts`,
    server: { host: "127.0.0.1", port: 0 },
    logLevel: "error",
  });
  await vite.listen();
  const base = `http://127.0.0.1:${vite.httpServer.address().port}`;
  for (const [method, path] of [["POST", "/login"], ["GET", "/config"], ["PUT", "/config"]]) {
    const response = await fetch(base + path, { method });
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { method, url: path });
  }
  const count = requests;
  await fetch(base + "/ui/");
  await fetch(base + "/ui/assets/missing.js");
  assert.equal(requests, count, "UI paths must remain with Vite");
  console.log("Vite forwards admin reads and writes to ORBWEB_ADMIN, not UI assets");
} finally {
  if (vite) await vite.close();
  await new Promise((resolve) => admin.close(resolve));
}
