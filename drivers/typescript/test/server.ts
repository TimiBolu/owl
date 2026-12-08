import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer, type AddressInfo } from "node:net";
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

/** A port nothing listens on. */
export function freePort(): Promise<number> {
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

/**
 * Run an owl-server on a free port over an empty database. It rolls back
 * a transaction left untouched for `idleSeconds`.
 */
export async function startServer(binary: string, idleSeconds = 1): Promise<Running> {
  const folder = mkdtempSync(join(tmpdir(), "owl-ts-"));
  const url = `http://127.0.0.1:${await freePort()}`;
  const server: ChildProcess = spawn(
    binary,
    [
      "--data", join(folder, "db.owl"),
      "--listen", url.slice("http://".length),
      "--token", TOKEN,
      "--max-gib", "1",
      "--transaction-idle-seconds", String(idleSeconds),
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

/** One request the proxy was sent. */
export interface Seen {
  method: string;
  path: string;
  /** Its `Idempotency-Key` header, if it had one. */
  key: string | undefined;
  body: string;
}

export interface Proxy {
  url: string;
  /** Every request sent to the proxy, in order, lost or not. */
  seen: Seen[];
  /** Called before a request is passed on. True closes the connection without passing it on. */
  loseRequest: (request: Seen) => boolean | Promise<boolean>;
  /** Called after the server answered. True closes the connection without giving the answer. */
  loseAnswer: (request: Seen) => boolean;
  /** Called after the server answered. The answer is held back this many milliseconds; 0 gives it at once. */
  delayAnswer: (request: Seen) => number;
  stop(): Promise<void>;
}

/** Stand in front of the server at `target`, to lose requests and answers on the way, or hold answers back. */
export async function startProxy(target: string): Promise<Proxy> {
  const proxy: Proxy = {
    url: "",
    seen: [],
    loseRequest: () => false,
    loseAnswer: () => false,
    delayAnswer: () => 0,
    stop: async () => undefined,
  };
  const server = createHttpServer(async (request, response) => {
    try {
      const chunks: Buffer[] = [];
      for await (const chunk of request) chunks.push(chunk as Buffer);
      const key = request.headers["idempotency-key"];
      const seen: Seen = {
        method: request.method ?? "",
        path: request.url ?? "",
        key: typeof key === "string" ? key : undefined,
        body: Buffer.concat(chunks).toString(),
      };
      proxy.seen.push(seen);
      if (await proxy.loseRequest(seen)) {
        request.socket.destroy();
        return;
      }
      const headers: Record<string, string> = {};
      for (const name of ["authorization", "content-type", "idempotency-key"]) {
        const value = request.headers[name];
        if (typeof value === "string") headers[name] = value;
      }
      const init: RequestInit = { method: seen.method, headers };
      if (seen.method !== "GET") init.body = seen.body;
      const answer = await fetch(target + seen.path, init);
      const text = await answer.text();
      if (proxy.loseAnswer(seen)) {
        request.socket.destroy();
        return;
      }
      const held = proxy.delayAnswer(seen);
      if (held > 0) await sleep(held);
      // Whoever asked may have given up by now; the answer then goes nowhere.
      if (response.destroyed) return;
      response.writeHead(answer.status, { "content-type": answer.headers.get("content-type") ?? "application/json" });
      response.end(text);
    } catch {
      request.socket.destroy();
    }
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  proxy.url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  proxy.stop = () =>
    new Promise((done) => {
      server.close(() => done());
      server.closeAllConnections();
    });
  return proxy;
}

/**
 * A writer and a standby of one database kept in a directory that stands
 * for the object store, both real servers.
 */
export interface Pair {
  /** The address of the server that starts as the writer. */
  writer: string;
  /** The address of the standby. */
  standby: string;
  /** The writer is gone, with no word to anyone. */
  stop(): Promise<void>;
  /** The writer stops running, and does not know it. */
  halt(): void;
  /** The halted writer runs again. */
  resume(): void;
  /** Waits until the standby says it is the writer. */
  takenOver(): Promise<void>;
  /** Both servers are gone, and their files with them. */
  close(): Promise<void>;
}

/** The writer's lease, in seconds. The standby takes over after the writer has been silent for twice this. */
const LEASE = 1;

/** Run a writer and a standby on free ports over one empty database. */
export async function startPair(binary: string): Promise<Pair> {
  const folder = mkdtempSync(join(tmpdir(), "owl-ts-"));
  const servers: ChildProcess[] = [];

  const gone = async (server: ChildProcess): Promise<void> => {
    if (server.exitCode !== null || server.signalCode !== null) return;
    const exited = new Promise((done) => server.once("exit", done));
    // A halted process is killed all the same.
    server.kill("SIGKILL");
    await exited;
  };
  const close = async (): Promise<void> => {
    await Promise.all(servers.map(gone));
    rmSync(folder, { recursive: true, force: true });
  };
  const start = async (name: string, more: string[]): Promise<[string, ChildProcess]> => {
    const address = `127.0.0.1:${await freePort()}`;
    const server = spawn(
      binary,
      [
        "--data", join(folder, name, "db.owl"),
        "--objects-dir", join(folder, "objects"),
        "--replicate-wal",
        "--lease-seconds", String(LEASE),
        "--advertise", `http://${address}`,
        "--listen", address,
        "--token", TOKEN,
        "--max-gib", "1",
        ...more,
      ],
      { stdio: "ignore" },
    );
    servers.push(server);
    return [`http://${address}`, server];
  };
  /** Ask `ready` of the server at `url` until it holds. */
  const wait = async (url: string, ready: (db: Client) => Promise<boolean>): Promise<void> => {
    const db = new Client(url, { token: TOKEN, timeoutMs: 2000, followWriter: false });
    const deadline = Date.now() + 30_000;
    for (;;) {
      if (await ready(db).catch(() => false)) return;
      if (Date.now() > deadline) throw new Error(`${url} was not ready in 30 seconds`);
      await sleep(50);
    }
  };
  const up = (db: Client): Promise<boolean> => db.health().then(() => true);

  try {
    const [writer, writing] = await start("a", []);
    await wait(writer, up);
    const [standby] = await start("b", ["--standby", "--refresh-seconds", "1"]);
    await wait(standby, up);
    return {
      writer,
      standby,
      stop: () => gone(writing),
      halt: () => void writing.kill("SIGSTOP"),
      resume: () => void writing.kill("SIGCONT"),
      takenOver: () =>
        wait(standby, async () => {
          const answer = await fetch(`${standby}/v1/writer`, {
            headers: { Authorization: `Bearer ${TOKEN}` },
            signal: AbortSignal.timeout(2000),
          });
          if (answer.status !== 200) return false;
          return ((await answer.json()) as { address?: unknown } | null)?.address === standby;
        }),
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}
