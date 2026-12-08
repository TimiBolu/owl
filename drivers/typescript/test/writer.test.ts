// Following the writer of a database kept in an object store.
//
// The servers here are stand-ins that answer as an owl-server does: one that
// was the writer and refuses, one that only knows who the writer is, and the
// writer itself. No owl-server binary is needed.

import assert from "node:assert/strict";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, describe, test } from "node:test";

import { Client, OwlError, OwlUnreachableError, type ClientOptions } from "../dist/index.js";
import { freePort } from "./server.ts";

type Answer = [status: number, body: unknown];

/** One request a stand-in was sent. */
interface Seen {
  request: string;
  /** Its `Idempotency-Key` header, if it had one. */
  key: string | undefined;
}

/**
 * Answers each request with what `answers` holds for its method and path,
 * and keeps the requests it saw.
 */
class StandIn {
  url = "";
  readonly answers: Record<string, Answer>;
  readonly seen: Seen[] = [];
  readonly #server: Server;

  constructor(answers: Record<string, Answer>) {
    this.answers = answers;
    this.#server = createServer(async (request, response) => {
      for await (const _ of request) {
        // The body is not looked at.
      }
      const asked = `${request.method} ${request.url}`;
      const key = request.headers["idempotency-key"];
      this.seen.push({ request: asked, key: typeof key === "string" ? key : undefined });
      const [status, body] = this.answers[asked] ?? [404, { error: { code: "not_found", message: "nothing here" } }];
      response.writeHead(status, { "content-type": "application/json" });
      response.end(JSON.stringify(body));
    });
  }

  /** The requests it saw, as `METHOD path`. */
  get requests(): string[] {
    return this.seen.map((seen) => seen.request);
  }

  async start(): Promise<this> {
    await new Promise<void>((done) => this.#server.listen(0, "127.0.0.1", done));
    this.url = `http://127.0.0.1:${(this.#server.address() as AddressInfo).port}`;
    return this;
  }

  stop(): Promise<void> {
    return new Promise((done) => {
      this.#server.close(() => done());
      this.#server.closeAllConnections();
    });
  }
}

const LAPSED: Answer = [503, { error: { code: "lease_lapsed", message: "this server is no longer the writer" } }];
const INSERTED: Answer = [200, { ids: ["a"], lsn: 8 }];

function names(address: string): Answer {
  return [200, { writer: 2, address, lease_ms: 10000, beat: 1, publication: 3, commit: 7 }];
}

async function failureOf(work: Promise<unknown>): Promise<OwlError> {
  try {
    await work;
  } catch (error) {
    assert.ok(error instanceof OwlError, `not an OwlError: ${String(error)}`);
    return error;
  }
  assert.fail("nothing was refused");
}

describe("following the writer", () => {
  const running: StandIn[] = [];

  async function standIn(answers: Record<string, Answer>): Promise<StandIn> {
    const server = await new StandIn(answers).start();
    running.push(server);
    return server;
  }

  function client(url: string, options: ClientOptions = {}): Client {
    return new Client(url, { token: "token", timeoutMs: 5000, ...options });
  }

  afterEach(async () => {
    await Promise.all(running.splice(0).map((server) => server.stop()));
  });

  test("a write refused by the old writer goes to the new one", async () => {
    const fresh = await standIn({ "POST /v1/insert": INSERTED });
    const old = await standIn({ "POST /v1/insert": LAPSED, "GET /v1/writer": names(fresh.url) });
    const db = client(old.url);
    assert.deepEqual(await db.insert("notes", [{ id: "a" }]), ["a"]);
    assert.equal(db.url, fresh.url);
    // The new writer is sent the key the old one refused.
    assert.ok(old.seen[0]?.key);
    assert.equal(fresh.seen[0]?.key, old.seen[0].key);
    // From here on the old server is not asked at all.
    const seen = old.requests.length;
    await db.insert("notes", [{ id: "a" }]);
    assert.equal(old.requests.length, seen);
  });

  test("the refusal is thrown when nobody names another writer", async () => {
    const old = await standIn({ "POST /v1/insert": LAPSED });
    old.answers["GET /v1/writer"] = names(old.url);
    const db = client(old.url);
    const failure = await failureOf(db.insert("notes", [{ id: "a" }]));
    assert.equal(failure.status, 503);
    assert.equal(failure.code, "lease_lapsed");
    assert.equal(db.url, old.url);
    assert.equal(await db.findWriter(), false);
  });

  test("following can be turned off", async () => {
    const fresh = await standIn({ "POST /v1/insert": INSERTED });
    const old = await standIn({ "POST /v1/insert": LAPSED, "GET /v1/writer": names(fresh.url) });
    const db = client(old.url, { followWriter: false });
    const failure = await failureOf(db.insert("notes", [{ id: "a" }]));
    assert.equal(failure.code, "lease_lapsed");
    assert.deepEqual(fresh.requests, []);
    // Asked to, it still goes.
    assert.equal(await db.findWriter(), true);
    assert.equal(db.url, fresh.url);
  });

  test("a statement in a transaction does not move", async () => {
    const fresh = await standIn({});
    const old = await standIn({
      "POST /v1/transactions": [200, { transaction: 4 }],
      "POST /v1/query": LAPSED,
      "GET /v1/writer": names(fresh.url),
    });
    const db = client(old.url);
    const tx = await db.begin();
    const failure = await failureOf(tx.query("notes"));
    assert.equal(failure.code, "lease_lapsed");
    assert.deepEqual(fresh.requests, []);
    assert.equal(db.url, old.url);
  });

  test("when the writer is gone another server says who is", async () => {
    const fresh = await standIn({
      "POST /v1/insert": INSERTED,
      "POST /v1/query": [200, { rows: [{ id: "a" }] }],
    });
    const reader = await standIn({ "GET /v1/writer": names(fresh.url) });
    const gone = `http://127.0.0.1:${await freePort()}`;
    let db = client(gone, { servers: [reader.url], writeRetries: 0 });
    // A read writes nothing, so it is asked of the new writer at once.
    assert.deepEqual(await db.query("notes", undefined, { readOnly: true }), [{ id: "a" }]);
    assert.equal(db.url, fresh.url);

    // A write with a key goes there too: the key is kept with the write,
    // so the new writer makes it once whether or not the old one did.
    db = client(gone, { servers: [reader.url], writeRetries: 0 });
    assert.deepEqual(await db.insert("notes", [{ id: "a" }]), ["a"]);
    assert.deepEqual(fresh.requests, ["POST /v1/query", "POST /v1/insert"]);
    assert.ok(fresh.seen[1]?.key);

    // A script has no key, and may have been run: it is not sent again.
    // The client has moved, so the next request is.
    db = client(gone, { servers: [reader.url], writeRetries: 0 });
    const failure = await failureOf(db.script("schema notes { id: String }"));
    assert.ok(failure instanceof OwlUnreachableError);
    assert.equal(db.url, fresh.url);
    assert.equal(fresh.requests.length, 2);
  });

  test("a named database is asked for under its name", async () => {
    const fresh = await standIn({
      "POST /v1/db/shop%201/insert": INSERTED,
      "GET /v1/db": [200, { databases: [{ name: "shop 1", open: true }] }],
      "PUT /v1/db/shop%202": [200, { name: "shop 2", created: true }],
      "DELETE /v1/db/shop%202": [200, { name: "shop 2", deleted: true }],
    });
    const old = await standIn({
      "POST /v1/db/shop%201/insert": LAPSED,
      "GET /v1/db/shop%201/writer": names(fresh.url),
    });
    const db = client(old.url, { database: "shop 1" });
    assert.deepEqual(await db.insert("notes", [{ id: "a" }]), ["a"]);
    assert.deepEqual(fresh.requests, ["POST /v1/db/shop%201/insert"]);

    // The server's databases are asked for at the server, not under the name.
    assert.deepEqual(await db.databases(), [{ name: "shop 1", open: true }]);
    assert.equal(await db.createDatabase("shop 2"), true);
    await db.deleteDatabase("shop 2");
    assert.deepEqual(fresh.requests.slice(1), ["GET /v1/db", "PUT /v1/db/shop%202", "DELETE /v1/db/shop%202"]);
  });
});
