import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { Client, OwlError, OwlUnreachableError, isConflict } from "../dist/index.js";
import { TOKEN, serverBinary, startServer, type Running } from "./server.ts";

interface Order {
  id: string;
  customer: string;
  total: number;
  stock: number;
  placed: string;
  items: Array<{ sku: string; qty: number }>;
  note?: string | null;
}

const binary = serverBinary();
const skip = binary ? false : "no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN";

/** A new server with two customers and two orders, for each group of tests. */
function shop(): () => Running {
  let running: Running | undefined;
  before(async () => {
    if (!binary) return;
    running = await startServer(binary);
    const { db } = running;
    await db.script(`
      schema customers { id: String, name: String, email: String unique }
      schema orders {
        id: String,
        customer: Ref(customers),
        total: Float,
        stock: Integer = 0,
        placed: DateTime,
        items: List({ sku: String, qty: Integer }),
        note: Optional(String)
      }
    `);
    assert.deepEqual(
      await db.insert("customers", [
        { id: "c1", name: "Ada", email: "ada@x.org" },
        { id: "c2", name: "Bo", email: "bo@x.org" },
      ]),
      ["c1", "c2"],
    );
    assert.deepEqual(
      await db.insert("orders", [
        { id: "o1", customer: "c1", total: 12.5, stock: 10, placed: new Date(Date.UTC(2026, 0, 5, 10)), items: [{ sku: "a", qty: 2 }] },
        { id: "o2", customer: "c2", total: 40, stock: 10, placed: "2026-02-01T00:00:00Z", items: [], note: "gift" },
      ]),
      ["o1", "o2"],
    );
  });
  after(async () => {
    await running?.stop();
  });
  return () => {
    assert.ok(running, "the server is not running");
    return running;
  };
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

describe("reads and writes", { skip }, () => {
  const running = shop();

  test("the server says it is up", async () => {
    const health = await running().db.health();
    assert.equal(health.status, "ok");
    assert.match(health.version, /^\d+\.\d+/);
  });

  test("rows come back typed, with their fields in the order asked for", async () => {
    const { db } = running();
    const orders = await db.query<Order>(`orders.where { .total >= $least }.sort { .id.asc }`, { least: 10 });
    assert.equal(orders.length, 2);
    assert.equal(orders[0]?.customer, "c1");
    assert.deepEqual(orders[0]?.items, [{ sku: "a", qty: 2 }]);
    assert.equal(new Date(orders[0]?.placed ?? "").toISOString(), "2026-01-05T10:00:00.000Z");
    assert.equal(orders[1]?.note, "gift");

    const rows = await db.query(`orders.sort { .id.asc }.select { who: .customer.name, total, id, lines: .items.count() }`);
    assert.deepEqual(rows, [
      { who: "Ada", total: 12.5, id: "o1", lines: 1 },
      { who: "Bo", total: 40, id: "o2", lines: 0 },
    ]);
    assert.deepEqual(Object.keys(rows[0] ?? {}), ["who", "total", "id", "lines"]);
  });

  test("a parameter is never read as query text", async () => {
    const { db } = running();
    const hostile = `x" } .delete //`;
    assert.deepEqual(await db.query(`customers.where { .name == $name }.count()`, { name: hostile }), [{ count: 0 }]);
    await db.query(`customers.where { .id == $id }.update { name: $name }`, { id: "c2", name: hostile });
    assert.deepEqual(await db.query(`customers.sort { .id.asc }.select { name }`), [{ name: "Ada" }, { name: hostile }]);
  });

  test("a query can be held to reading, and to a budget", async () => {
    const { db } = running();
    const refused = await failureOf(db.query(`orders.delete()`, undefined, { readOnly: true }));
    assert.deepEqual([refused.status, refused.code, refused.problem?.code], [403, "read_only", "read_only"]);
    assert.equal((await db.query(`orders.count()`))[0]?.["count"], 2);

    const stopped = await failureOf(db.query(`orders { a in orders  b in orders  select { id } }`, undefined, { maxRows: 2 }));
    assert.deepEqual([stopped.status, stopped.code], [422, "over_budget"]);
    assert.equal((await db.query(`orders.select { id }`, undefined, { readOnly: true, maxMs: 2000, maxRows: 5000 })).length, 2);
  });

  test("check, the catalogue and a backup", async () => {
    const { db } = running();
    const good = await db.check(`orders.where { .id == $id }.update { stock: 1 }`);
    assert.deepEqual(good, { ok: true, collection: "orders", writes: true, parameters: ["id"] });
    const bad = await db.check(`orders.where { .totl > 1 }`);
    assert.ok(!bad.ok);
    assert.equal(bad.problem.code, "unknown_name");
    assert.equal(bad.problem.suggestion, "total");

    assert.match((await db.catalogue()).text, /schema orders/);

    const backup = await db.backup();
    assert.match(backup.name, /^backup-/);
    assert.ok(backup.bytes > 0 && backup.files > 0);
  });
});

describe("failures", { skip }, () => {
  const running = shop();

  test("a failure carries the server's status, code and message", async () => {
    const { db, url } = running();
    const cases: Array<[string, () => Promise<unknown>, number, string]> = [
      ["parse", () => db.query(`orders.where {`), 400, "parse_error"],
      ["unknown field", () => db.query(`orders.select { nope }`), 422, "rejected"],
      ["missing parameter", () => db.query(`orders.where { .id == $id }`), 400, "invalid_request"],
      ["duplicate id", () => db.insert("customers", [{ id: "c1", name: "Dup", email: "d@x.org" }]), 422, "rejected"],
      [
        "dangling reference",
        () => db.insert("orders", [{ id: "o9", customer: "nobody", total: 1.0, placed: "2026-01-01", items: [] }]),
        422,
        "rejected",
      ],
      ["bad token", () => new Client(url, { token: "wrong" }).script("schema x { id: String }"), 401, "unauthorized"],
      ["no token", () => new Client(url).query(`orders.count()`), 401, "unauthorized"],
    ];
    for (const [name, run, status, code] of cases) {
      const failure = await failureOf(run());
      assert.deepEqual([failure.status, failure.code], [status, code], name);
      assert.notEqual(failure.message, "", name);
      assert.ok(!isConflict(failure) && !(failure instanceof OwlUnreachableError), name);
    }
  });

  test("a failure of a statement says what the problem is", async () => {
    const failure = await failureOf(running().db.query(`orders.where { .totl > 1 }`));
    assert.equal(failure.problem?.suggestion, "total");
    assert.ok(failure.problem?.names?.["orders"]?.includes("total"));
  });

  test("a batch with one bad document inserts none of it", async () => {
    const { db } = running();
    await assert.rejects(
      db.insert("customers", [
        { id: "c7", name: "Fine", email: "f@x.org" },
        { id: "c8", name: "Clash", email: "ada@x.org" },
      ]),
      OwlError,
    );
    assert.deepEqual(await db.query(`customers.count()`), [{ count: 2 }]);
  });

  test("a server that is not there is told apart", async () => {
    const nowhere = new Client("http://127.0.0.1:1", { token: TOKEN });
    const failure = await failureOf(nowhere.health());
    assert.ok(failure instanceof OwlUnreachableError);
    assert.deepEqual([failure.status, failure.code], [0, "owl_unreachable"]);
    assert.match(failure.message, /^the Owl server at http:\/\/127\.0\.0\.1:1 did not answer: ./);
    await assert.rejects(nowhere.transaction(async () => undefined), OwlUnreachableError);
  });

  test("a request that takes too long is given up on", async () => {
    const impatient = new Client(running().url, { token: TOKEN, timeoutMs: 1, fetch: async (input, init) => {
      await sleep(30);
      return fetch(input, init);
    } });
    await assert.rejects(impatient.query(`orders.count()`), OwlUnreachableError);
  });
});

describe("transactions", { skip }, () => {
  const running = shop();
  const customers = async (db: Client): Promise<number> => Number((await db.query(`customers.count()`))[0]?.["count"]);

  test("a transaction commits everything, and gives what the work returned", async () => {
    const { db } = running();
    const seen = await db.transaction(async (tx) => {
      assert.deepEqual(await tx.insert("customers", [{ id: "c3", name: "Cy", email: "cy@x.org" }]), ["c3"]);
      const inside = await tx.query<{ count: number }>(`customers.count()`);
      await tx.query(`orders.where { .id == "o1" }.update { total: 99.0 }`);
      return { inside: inside[0]?.count, outside: await customers(db) };
    });
    assert.deepEqual(seen, { inside: 3, outside: 2 });
    assert.equal(await customers(db), 3);
    assert.deepEqual(await db.query(`orders.where { .id == "o1" }.select { total }`), [{ total: 99 }]);
  });

  test("work that throws leaves nothing, and its error is the one thrown", async () => {
    const { db } = running();
    const changedMyMind = new Error("changed my mind");
    await assert.rejects(
      db.transaction(async (tx) => {
        await tx.query(`customers.where { .id == "c3" }.delete`);
        throw changedMyMind;
      }),
      (error) => error === changedMyMind,
    );
    assert.equal(await customers(db), 3);

    // A statement the server refuses inside the work is thrown on unchanged.
    const refused = await failureOf(db.transaction((tx) => tx.query(`customers.select { nope }`)));
    assert.equal(refused.code, "rejected");
  });

  test("by hand: a committed transaction is over", async () => {
    const { db } = running();
    const tx = await db.begin();
    await tx.query(`customers.where { .id == "c3" }.update { name: "Cyd" }`);
    await tx.commit();
    await tx.rollback();
    await assert.rejects(tx.commit(), /already over/);
    assert.deepEqual(await db.query(`customers.where { .id == "c3" }.select { name }`), [{ name: "Cyd" }]);
  });

  test("a lost commit is a conflict, and the work is run again", async () => {
    const { db, url } = running();
    const first = await db.begin();
    const second = await db.begin();
    for (const tx of [first, second]) {
      await tx.query(`orders.where { .id == "o1" }.update { total: .total + 1 }`);
    }
    await first.commit();
    const lost = await failureOf(second.commit());
    assert.ok(isConflict(lost) && lost.isConflict);
    assert.deepEqual([lost.status, lost.code], [409, "conflict"]);

    let runs = 0;
    await db.transaction(async (tx) => {
      runs++;
      const seen = await tx.query<Order>(`orders.where { .id == "o2" }`);
      if (runs === 1) {
        // Someone else gets in first.
        await db.query(`orders.where { .id == "o2" }.update { total: 500.0 }`);
      }
      await tx.query(`orders.where { .id == "o2" }.update { total: $total }`, { total: (seen[0]?.total ?? 0) + 1 });
    });
    assert.equal(runs, 2);
    assert.deepEqual(await db.query(`orders.where { .id == "o2" }.select { total }`), [{ total: 501 }]);

    // When every attempt loses, the conflict comes back to the caller.
    for (const [client, allowed] of [[db, 3], [new Client(url, { token: TOKEN, transactionAttempts: 1 }), 1]] as const) {
      let attempts = 0;
      const failure = await failureOf(
        client.transaction(async (tx) => {
          attempts++;
          await db.query(`orders.where { .id == "o2" }.update { total: 1.0 }`);
          await tx.query(`orders.where { .id == "o2" }.update { total: 2.0 }`);
        }),
      );
      assert.ok(isConflict(failure));
      assert.equal(attempts, allowed);
    }
  });

  test("many callers at once lose nothing", async () => {
    const { db, url } = running();
    await db.query(`orders.where { .id == "o1" }.update { total: 12.5, stock: 10 }`);
    await db.query(`orders.where { .id == "o2" }.update { total: 40.0 }`);
    const patient = new Client(url, { token: TOKEN, transactionAttempts: 1000 });
    const workers = 12;
    const each = 5;
    let taken = 0;
    await Promise.all(
      Array.from({ length: workers }, async () => {
        for (let round = 0; round < each; round++) {
          // One statement: take one from stock if any is left.
          const took = await db.query(`orders.where { .id == "o1" && .stock > 0 }.update { stock: .stock - 1 }`);
          taken += took.length;
          // A transfer: read two rows, write two rows.
          await patient.transaction(async (tx) => {
            const both = await tx.query<Order>(`orders.sort { .id.asc }`);
            await tx.query(`orders.where { .id == "o1" }.update { total: $t }`, { t: (both[0]?.total ?? 0) - 1 });
            await tx.query(`orders.where { .id == "o2" }.update { total: $t }`, { t: (both[1]?.total ?? 0) + 1 });
          });
        }
      }),
    );
    const moved = workers * each;
    assert.equal(taken, 10);
    assert.deepEqual(await db.query(`orders.sort { .id.asc }.select { id, stock, total }`), [
      { id: "o1", stock: 0, total: 12.5 - moved },
      { id: "o2", stock: 10, total: 40 + moved },
    ]);
  });

  test("an abandoned transaction is rolled back by the server", async () => {
    const { db } = running();
    const tx = await db.begin();
    await tx.query(`orders.where { .id == "o1" }.delete`);
    // The server was started with a one second idle limit.
    await sleep(1800);
    const failure = await failureOf(tx.commit());
    assert.deepEqual([failure.status, failure.code], [404, "no_such_transaction"]);
    assert.deepEqual(await db.query(`orders.count()`), [{ count: 2 }]);
  });
});
