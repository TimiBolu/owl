import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

import { Client } from "../dist/index.js";

export const TOKEN = "test-token";

/**
 * The server binary: OWL_SERVER_BIN, or the one in this repository's
 * target directory. Undefined if there is none, and the tests are skipped.
 */
export function serverBinary(): string | undefined {
  const named = process.env["OWL_SERVER_BIN"];
  if (named) return named;
  for (const profile of ["release", "debug"]) {
    const candidate = resolve(import.meta.dirname, "..", "..", "..", "target", profile, "owl-server");
    if (existsSync(candidate)) return candidate;
  }
  return undefined;
}

function freePort(): Promise<number> {
  return new Promise((done, failed) => {
    const probe = createServer();
    probe.once("error", failed);
    probe.listen(0, "127.0.0.1", () => {
      const address = probe.address();
      probe.close(() => (typeof address === "object" && address ? done(address.port) : failed(new Error("no port"))));
    });
  });
}

export interface Running {
  url: string;
  db: Client;
  stop(): Promise<void>;
}

/** Run an owl-server on a free port over an empty database. */
export async function startServer(binary: string): Promise<Running> {
  const folder = mkdtempSync(join(tmpdir(), "owl-ts-"));
  const url = `http://127.0.0.1:${await freePort()}`;
  const server: ChildProcess = spawn(
    binary,
    [
      "--data", join(folder, "db.owl"),
      "--listen", url.slice("http://".length),
      "--token", TOKEN,
      "--max-gib", "1",
      "--transaction-idle-seconds", "1",
      "--backup-dir", join(folder, "backups"),
    ],
    { stdio: ["ignore", "inherit", "inherit"] },
  );
  const stop = async (): Promise<void> => {
    if (server.exitCode === null) {
      const gone = new Promise((done) => server.once("exit", done));
      server.kill("SIGKILL");
      await gone;
    }
    rmSync(folder, { recursive: true, force: true });
  };
  const db = new Client(url, { token: TOKEN });
  const deadline = Date.now() + 15_000;
  for (;;) {
    try {
      await db.health();
      return { url, db, stop };
    } catch (error) {
      if (Date.now() > deadline || server.exitCode !== null) {
        await stop();
        throw new Error("owl-server did not come up", { cause: error });
      }
      await sleep(20);
    }
  }
}
