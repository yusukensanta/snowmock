// Starts the snowmock binary once for the whole suite, on a free port.
//
// The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
// root (build it first with `cargo build -p snowmock-server`).
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { createServer } from "node:net";
import { resolve } from "node:path";

const freePort = () =>
  new Promise((ok, fail) => {
    const srv = createServer();
    srv.unref();
    srv.on("error", fail);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => ok(port));
    });
  });

async function waitForHealth(url, child, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`snowmock exited early with code ${child.exitCode}`);
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {
      // not listening yet
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`snowmock did not become healthy at ${url}`);
}

export default async function setup({ provide }) {
  const bin = process.env.SNOWMOCK_BIN ?? resolve(import.meta.dirname, "../../../target/debug/snowmock");
  if (!existsSync(bin)) {
    throw new Error(`snowmock binary not found at ${bin}; run \`cargo build -p snowmock-server\` or set SNOWMOCK_BIN`);
  }
  const port = await freePort();
  const child = spawn(bin, ["--host", "127.0.0.1", "--port", String(port), "--log-format", "pretty"], {
    env: { ...process.env, SNOWMOCK_LOG: process.env.SNOWMOCK_LOG ?? "warn" },
    stdio: ["ignore", "inherit", "inherit"],
  });
  await waitForHealth(`http://127.0.0.1:${port}/healthz`, child);
  provide("snowmockPort", port);

  return async () => {
    child.kill("SIGTERM");
    await new Promise((r) => child.once("exit", r));
  };
}
