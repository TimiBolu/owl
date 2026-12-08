// Following the writer through a take-over, with real servers.
//
// A writer and a standby share a directory that stands for the object
// store. The writer is stopped, the standby takes the database over, and
// the client is expected to find it and lose nothing it was told was
// written.

import assert from "node:assert/strict";
import { afterEach, describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { Client, OwlError, OwlUnreachableError, type ClientOptions } from "../dist/index.js";
import { TOKEN, serverBinary, startPair, type Pair } from "./server.ts";

const binary = serverBinary();
const skip = binary ? false : "no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN";

const SCHEMA = "schema notes { id: String, n: Integer }";

interface Note {
  id: string;
  n: number;
}

describe("taking over", { skip }, () => {
  const running: Pair[] = [];

  async function pairOf(): Promise<Pair> {
    assert.ok(binary);
    const pair = await startPair(binary);
    running.push(pair);
    return pair;
  }

  function client(pair: Pair, options: ClientOptions = {}): Client {
    return new Client(pair.writer, { token: TOKEN, timeoutMs: 3000, servers: [pair.standby], ...options });
  }

  afterEach(async () => {
    await Promise.all(running.splice(0).map((pair) => pair.close()));
  });

  test("writes go on after the writer dies", async () => {
    const pair = await pairOf();
    const db = client(pair);
    await db.script(SCHEMA);
    const written: string[] = [];
    for (let n = 0; n < 20; n++) written.push(...(await db.insert("notes", [{ id: `n${n}`, n }])));

    await pair.stop();
    // Until the standby has taken over there is no writer to find, and
    // the client says so. After it, the same call lands on the new one.
    const deadline = Date.now() + 30_000;
    for (;;) {
      try {
        written.push(...(await db.insert("notes", [{ id: "n20", n: 20 }])));
        break;
      } catch (error) {
        if (!(error instanceof OwlUnreachableError)) throw error;
        assert.ok(Date.now() < deadline, "no writer was found in 30 seconds");
        await sleep(200);
      }
    }
    assert.equal(db.url, pair.standby);
    for (let n = 21; n < 40; n++) written.push(...(await db.insert("notes", [{ id: `n${n}`, n }])));

    const rows = await db.query<Note>("notes.sort{n}");
    assert.deepEqual(rows.map((row) => row.n), Array.from({ length: 40 }, (_, n) => n));
    assert.deepEqual(rows.map((row) => row.id).sort(), [...written].sort());
  });

  test("a writer that was replaced while it slept sends the client on", async () => {
    const pair = await pairOf();
    const db = client(pair);
    await db.script(SCHEMA);
    await db.insert("notes", [{ id: "n0", n: 0 }]);

    pair.halt();
    await pair.takenOver();
    pair.resume();
    // The old writer is running again and is no longer the writer: it
    // refuses, or has gone. Either way the write is not the caller's to
    // send again.
    await db.insert("notes", [{ id: "n1", n: 1 }]);
    assert.equal(db.url, pair.standby);
    assert.deepEqual((await db.query<Note>("notes.sort{n}")).map((row) => row.n), [0, 1]);
  });

  test("a transaction is run on the new writer", async () => {
    const pair = await pairOf();
    const db = client(pair);
    await db.script(SCHEMA);
    pair.halt();
    await pair.takenOver();
    pair.resume();

    await db.transaction(async (tx) => {
      await tx.insert("notes", [{ id: "n7", n: 7 }]);
    });
    assert.equal(db.url, pair.standby);
    assert.deepEqual((await db.query<Note>("notes")).map((row) => row.n), [7]);
  });

  test("a client told not to follow stays where it is", async () => {
    const pair = await pairOf();
    const db = client(pair, { followWriter: false });
    await db.script(SCHEMA);
    await pair.stop();
    await pair.takenOver();
    await assert.rejects(db.insert("notes", [{ id: "n1", n: 1 }]), OwlError);
    assert.equal(db.url, pair.writer);
    assert.equal(await db.findWriter(), true);
    assert.equal(db.url, pair.standby);
    assert.equal((await db.insert("notes", [{ id: "n1", n: 1 }])).length, 1);
  });
});
