import assert from "node:assert/strict";
import { after, before, describe, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";

import { Client, OwlError, OwlUnreachableError, isConflict, isStale } from "../dist/index.js";
import { TOKEN, serverBinary, startProxy, startServer, type Proxy, type Running, type Seen } from "./server.ts";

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

/**
 * A new server with two customers and two orders, for each group of tests.
 * It rolls back a transaction left untouched for `idleSeconds`.
 */
function shop(idleSeconds = 1): () => Running {
  let running: Running | undefined;
  before(async () => {
    if (!binary) return;
    running = await startServer(binary, idleSeconds);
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
    assert.ok(good.ok);
    const { gives, ...rest } = good;
    assert.deepEqual(rest, {
      ok: true,
      collection: "orders",
      writes: true,
      one: true,
      parameters: ["id"],
      takes: [{ name: "id", type: "String" }],
    });
    assert.deepEqual(gives?.find((field) => field.name === "note"), { name: "note", type: "Optional(String)" });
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

describe("callers at once", { skip }, () => {
  // On a busy machine a transaction here can wait more than a second for
  // its turn. The one second idle limit of the other groups would roll it
  // back, and its commit would be refused with `no_such_transaction`.
  const running = shop(60);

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
});

describe("the commit number", { skip }, () => {
  const running = shop();

  test("it rises with a write, an insert and a commit, and not inside a transaction", async () => {
    const db = new Client(running().url, { token: TOKEN });
    assert.equal(db.lastLsn, 0);

    await db.query(`orders.where { .id == "o1" }.update { stock: 9 }`);
    const written = db.lastLsn;
    assert.ok(written > 0);

    await db.insert("customers", [{ id: "c7", name: "Gus", email: "gus@x.org" }]);
    const inserted = db.lastLsn;
    assert.ok(inserted > written);

    // A read gives the number too, and it does not go back.
    await db.query(`orders.count()`, undefined, { readOnly: true });
    assert.equal(db.lastLsn, inserted);

    const tx = await db.begin();
    await tx.query(`orders.where { .id == "o1" }.update { stock: 8 }`);
    await tx.insert("customers", [{ id: "c8", name: "Hal", email: "hal@x.org" }]);
    assert.equal(db.lastLsn, inserted);
    await tx.commit();
    assert.ok(db.lastLsn > inserted);
  });

  test("a query can ask for a commit, and a server behind it is told apart", async () => {
    const { url } = running();
    const writer = new Client(url, { token: TOKEN });
    const reader = new Client(url, { token: TOKEN });
    await writer.query(`orders.where { .id == "o2" }.update { stock: 7 }`);

    const rows = await reader.query(`orders.where { .id == "o2" }.select { stock }`, undefined, { readOnly: true, minLsn: writer.lastLsn });
    assert.deepEqual(rows, [{ stock: 7 }]);
    assert.equal(reader.lastLsn, writer.lastLsn);

    const stale = await failureOf(reader.query(`orders.count()`, undefined, { minLsn: writer.lastLsn + 1 }));
    assert.deepEqual([stale.status, stale.code], [503, "stale_replica"]);
    assert.ok(stale.isStale);
    assert.ok(isStale(stale));
    assert.ok(!stale.isConflict);
    assert.ok(!isStale(new Error("stale_replica")));
    assert.equal(reader.lastLsn, writer.lastLsn);
  });
});

describe("writes sent again", { skip }, () => {
  const running = shop();
  let proxy: Proxy | undefined;
  before(async () => {
    if (binary) proxy = await startProxy(running().url);
  });
  after(async () => {
    await proxy?.stop();
  });

  /** The proxy with nothing seen and losing nothing, and a client that goes through it. */
  function through(options: { writeRetries?: number; transactionAttempts?: number; timeoutMs?: number } = {}): { lossy: Proxy; far: Client } {
    assert.ok(proxy, "the proxy is not running");
    proxy.seen.length = 0;
    proxy.loseRequest = () => false;
    proxy.loseAnswer = () => false;
    proxy.delayAnswer = () => 0;
    return { lossy: proxy, far: new Client(proxy.url, { token: TOKEN, ...options }) };
  }

  /** True for the first request `which` picks, and for no other. */
  function once(which: (request: Seen) => boolean): (request: Seen) => boolean {
    let done = false;
    return (request) => {
      if (done || !which(request)) return false;
      done = true;
      return true;
    };
  }

  /** Roll a transaction back behind the client's back. */
  async function forget(rollback: string): Promise<void> {
    const answer = await fetch(running().url + rollback, {
      method: "POST",
      headers: { Authorization: `Bearer ${TOKEN}`, "Content-Type": "application/json" },
      body: "{}",
    });
    assert.equal(answer.status, 200);
  }

  const stock = async (): Promise<unknown> => (await running().db.query(`orders.where { .id == "o1" }.select { stock }`))[0]?.["stock"];

  test("a write whose answer is lost is applied once", async () => {
    const { db } = running();
    const { lossy, far } = through();
    const before = Number(await stock());

    lossy.loseAnswer = once((request) => request.path === "/v1/query");
    const rows = await far.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`);
    assert.equal(rows.length, 1);
    assert.equal(await stock(), before - 1);
    assert.equal(lossy.seen.length, 2);
    assert.match(lossy.seen[0]?.key ?? "", /^[\x21-\x7e]{1,128}$/);
    assert.equal(lossy.seen[1]?.key, lossy.seen[0]?.key);
    assert.equal(lossy.seen[1]?.body, lossy.seen[0]?.body);

    // Twice lost is still once applied, and an insert is no different.
    let lost = 0;
    lossy.seen.length = 0;
    lossy.loseAnswer = (request) => request.path === "/v1/insert" && lost++ < 2;
    assert.deepEqual(await far.insert("customers", [{ id: "c5", name: "Eve", email: "eve@x.org" }]), ["c5"]);
    assert.deepEqual(await db.query(`customers.where { .id == "c5" }.count()`), [{ count: 1 }]);
    assert.equal(lossy.seen.length, 3);
    assert.equal(new Set(lossy.seen.map((request) => request.key)).size, 1);

    // Each call has a key of its own.
    lossy.seen.length = 0;
    await far.query(`orders.count()`);
    await far.query(`orders.count()`);
    assert.equal(new Set(lossy.seen.map((request) => request.key)).size, 2);
  });

  test("a write whose answer comes after the timeout is sent again, and applied once", async () => {
    const { lossy, far } = through({ timeoutMs: 1000 });
    const before = Number(await stock());

    // The server applies the first and answers; the answer is held past the
    // client's patience, so what the client has is a timeout and no answer.
    lossy.delayAnswer = (request) => (request.path === "/v1/query" && lossy.seen.length === 1 ? 3000 : 0);
    const began = Date.now();
    const rows = await far.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }.select { id, stock }`);
    const took = Date.now() - began;
    // The answer is the one the first try was given, kept by the server under the key.
    assert.deepEqual(rows, [{ id: "o1", stock: before - 1 }]);
    assert.equal(await stock(), before - 1);
    assert.equal(lossy.seen.length, 2);
    assert.notEqual(lossy.seen[0]?.key, undefined);
    assert.equal(lossy.seen[1]?.key, lossy.seen[0]?.key);
    assert.equal(lossy.seen[1]?.body, lossy.seen[0]?.body);
    // It was the timeout that ended the first try, not the held answer arriving.
    assert.ok(took >= 1000 && took < 3000, `took ${took} ms`);

    // With no try left the timeout is the failure, and the write was still applied once.
    const { lossy: slow, far: once } = through({ timeoutMs: 1000, writeRetries: 0 });
    slow.delayAnswer = () => 3000;
    await assert.rejects(once.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`), OwlUnreachableError);
    assert.equal(slow.seen.length, 1);
    assert.equal(await stock(), before - 2);
  });

  test("with retries turned off the failure is thrown", async () => {
    const { lossy, far } = through({ writeRetries: 0 });
    const before = Number(await stock());
    lossy.loseAnswer = once((request) => request.path === "/v1/query");
    await assert.rejects(far.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`), OwlUnreachableError);
    assert.equal(lossy.seen.length, 1);
    assert.notEqual(lossy.seen[0]?.key, undefined);
    // It was applied, which the caller cannot know.
    assert.equal(await stock(), before - 1);
  });

  test("when every try is lost the failure is thrown", async () => {
    const { lossy, far } = through();
    lossy.loseRequest = (request) => request.path === "/v1/insert";
    await assert.rejects(far.insert("customers", [{ id: "c6", name: "Fay", email: "fay@x.org" }]), OwlUnreachableError);
    assert.equal(lossy.seen.length, 3);
    assert.deepEqual(await running().db.query(`customers.where { .id == "c6" }.count()`), [{ count: 0 }]);
  });

  test("an answer from the server is not sent again", async () => {
    const { lossy, far } = through();
    const refused = await failureOf(far.insert("customers", [{ id: "c1", name: "Dup", email: "d@x.org" }]));
    assert.deepEqual([refused.status, refused.code], [422, "rejected"]);
    const broken = await failureOf(far.query(`orders.where {`));
    assert.deepEqual([broken.status, broken.code], [400, "parse_error"]);
    assert.deepEqual(lossy.seen.map((request) => request.path), ["/v1/insert", "/v1/query"]);
  });

  test("a commit whose answer is lost is made once", async () => {
    const { lossy, far } = through();
    const before = Number(await stock());
    lossy.loseAnswer = once((request) => request.path.endsWith("/commit"));
    let runs = 0;
    await far.transaction(async (tx) => {
      runs++;
      await tx.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`);
    });
    assert.equal(runs, 1);
    assert.equal(await stock(), before - 1);
    const commits = lossy.seen.filter((request) => request.path.endsWith("/commit"));
    assert.equal(commits.length, 2);
    assert.notEqual(commits[0]?.key, undefined);
    assert.equal(commits[1]?.key, commits[0]?.key);
  });

  test("a commit found not to have been made has its work run again", async () => {
    // The first commit never arrives, and by the time it is sent again the
    // server has let the transaction go.
    const loseCommit = (): ((request: Seen) => Promise<boolean>) => {
      const first = once((request) => request.path.endsWith("/commit"));
      return async (request) => {
        if (!first(request)) return false;
        await forget(request.path.replace(/commit$/, "rollback"));
        return true;
      };
    };

    const { lossy, far } = through();
    const before = Number(await stock());
    lossy.loseRequest = loseCommit();
    let runs = 0;
    await far.transaction(async (tx) => {
      runs++;
      await tx.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`);
    });
    assert.equal(runs, 2);
    assert.equal(await stock(), before - 1);
    const commits = lossy.seen.filter((request) => request.path.endsWith("/commit"));
    assert.equal(commits.length, 3);
    assert.equal(commits[1]?.key, commits[0]?.key);
    assert.notEqual(commits[2]?.key, commits[0]?.key);

    // It counts as an attempt.
    const single = through({ transactionAttempts: 1 });
    single.lossy.loseRequest = loseCommit();
    runs = 0;
    const failure = await failureOf(
      single.far.transaction(async (tx) => {
        runs++;
        await tx.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`);
      }),
    );
    assert.equal(runs, 1);
    assert.deepEqual([failure.status, failure.code], [404, "no_such_transaction"]);
    assert.equal(await stock(), before - 1);

    // By hand, the server's error is thrown as it is.
    const hand = through();
    hand.lossy.loseRequest = loseCommit();
    const tx = await hand.far.begin();
    await tx.query(`orders.where { .id == "o1" }.update { stock: .stock - 1 }`);
    const thrown = await failureOf(tx.commit());
    assert.deepEqual([thrown.status, thrown.code], [404, "no_such_transaction"]);
    assert.ok(!isConflict(thrown) && !(thrown instanceof OwlUnreachableError));
    assert.equal(await stock(), before - 1);
  });

  test("a transaction that is gone at the first try is not run again", async () => {
    const { far } = through();
    let runs = 0;
    const failure = await failureOf(
      far.transaction(async (tx) => {
        runs++;
        await forget(`/v1/transactions/${tx.id}/rollback`);
      }),
    );
    assert.equal(runs, 1);
    assert.deepEqual([failure.status, failure.code], [404, "no_such_transaction"]);
  });

  test("a query marked read-only carries no key and is sent once", async () => {
    const { lossy, far } = through();
    lossy.loseAnswer = (request) => request.path === "/v1/query";
    await assert.rejects(far.query(`orders.count()`, undefined, { readOnly: true }), OwlUnreachableError);
    assert.deepEqual(lossy.seen.map((request) => [request.path, request.key]), [["/v1/query", undefined]]);

    // One not so marked may write, so it keeps its key and is sent again.
    lossy.seen.length = 0;
    lossy.loseAnswer = once((request) => request.path === "/v1/query");
    assert.deepEqual(await far.query(`orders.count()`), [{ count: 2 }]);
    assert.equal(lossy.seen.length, 2);
    assert.notEqual(lossy.seen[0]?.key, undefined);
    assert.equal(lossy.seen[1]?.key, lossy.seen[0]?.key);

    lossy.seen.length = 0;
    await far.query(`orders.count()`, undefined, { readOnly: false });
    assert.notEqual(lossy.seen[0]?.key, undefined);
  });

  test("only a write outside a transaction, and a commit, carry a key", async () => {
    const { lossy, far } = through();
    await far.health();
    await far.script(`schema extras { id: String }`);
    await far.check(`orders.count()`);
    await far.catalogue();
    const kept = await far.begin();
    await kept.query(`orders.where { .id == "o2" }.update { stock: 3 }`);
    await kept.insert("extras", [{ id: "e1" }]);
    await kept.commit();
    const dropped = await far.begin();
    await dropped.query(`orders.count()`);
    await dropped.rollback();
    await far.query(`orders.count()`);
    await far.insert("extras", [{ id: "e2" }]);

    const keyed = lossy.seen.map((request) => [request.path.replace(/\/\d+\//, "/N/"), request.key !== undefined]);
    assert.deepEqual(keyed, [
      ["/v1/health", false],
      ["/v1/script", false],
      ["/v1/check", false],
      ["/v1/catalogue", false],
      ["/v1/transactions", false],
      ["/v1/query", false],
      ["/v1/insert", false],
      ["/v1/transactions/N/commit", true],
      ["/v1/transactions", false],
      ["/v1/query", false],
      ["/v1/transactions/N/rollback", false],
      ["/v1/query", true],
      ["/v1/insert", true],
    ]);

    // A statement inside a transaction is sent once, answered or not.
    lossy.seen.length = 0;
    lossy.loseAnswer = (request) => request.path === "/v1/query";
    const tx = await far.begin();
    await assert.rejects(tx.query(`orders.count()`), OwlUnreachableError);
    assert.equal(lossy.seen.filter((request) => request.path === "/v1/query").length, 1);
    lossy.loseAnswer = () => false;
    await tx.rollback();
  });
});
