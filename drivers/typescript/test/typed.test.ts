import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { pathToFileURL } from "node:url";

import {
  Client,
  OwlError,
  OwlNoRowError,
  OwlUnreachableError,
  isCheckFailed,
  isMissingReference,
  isNotUnique,
  isStillReferenced,
  many,
  one,
  problemCode,
  signature,
  type Querier,
  type Row,
} from "../dist/index.js";
import { functionName, generate, property, readQueries, render, tsType, typeName } from "../dist/generate.js";
import { TOKEN, serverBinary, startProxy, startServer, type Running } from "./server.ts";

const binary = serverBinary();
const skip = binary ? false : "no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN";

const here = import.meta.dirname;
const repository = resolve(here, "..", "..", "..");

const SCHEMA = `
  schema customers { id: String, name: String, email: String unique }
  schema orders {
    id: String,
    customer: Ref(customers),
    total: Float,
    placed: DateTime,
    items: List({ sku: String, qty: Integer }),
    note: Optional(String)
  }
`;

const QUERIES = `-- The shop's queries.

-- name: orders_of
-- Orders of one customer,
-- largest first.
orders.where { .customer == $who }.sort { .total desc }

-- name: order_get
orders.where { .id == $id }.select { id, total, note, who: .customer.name }

-- name: order_count
orders.count()

-- name: by_customer
orders.group_by { .customer }

-- name: order_note
orders.where { .id == $id }.update { note: $note }.select { id, note }
`;

/** What the module written for QUERIES has, as far as these tests use it. */
interface Shop {
  ordersOf(db: Querier, p: { who: string }): Promise<Array<{ id: string; total: number; placed: string; note?: string | null }>>;
  orderGet(db: Querier, p: { id: string }): Promise<{ id: string; total: number; note?: string | null; who: string }>;
  orderCount(db: Querier): Promise<{ count: number }>;
  byCustomer(db: Querier): Promise<Row[]>;
  orderNote(db: Querier, p: { id: string; note?: string | null }): Promise<{ id: string; note?: string | null }>;
  verify(db: Client): Promise<void>;
}

/** A server that holds `schema`, with one customer and two orders. */
async function shopServer(schema: string): Promise<Running> {
  assert.ok(binary);
  const running = await startServer(binary);
  await running.db.script(schema);
  await running.db.insert("customers", [{ id: "c1", name: "Ada", email: "ada@x.org" }]);
  const amount = schema.includes("amount:") ? "amount" : "total";
  await running.db.insert("orders", [
    { id: "o1", customer: "c1", [amount]: 12.5, placed: "2026-01-05T10:00:00Z", items: [{ sku: "a", qty: 2 }] },
    { id: "o2", customer: "c1", [amount]: 40, placed: "2026-02-01T00:00:00Z", items: [], note: "gift" },
  ]);
  return running;
}

/** Run the owlgen command as a program would, against the server at `url`. */
function owlgen(url: string, queries: string, out: string): { status: number | null; stderr: string } {
  const done = spawnSync(process.execPath, [join(here, "..", "dist", "owlgen.js"), "--queries", queries, "--out", out], {
    env: { ...process.env, OWL_URL: url, OWL_TOKEN: TOKEN },
    encoding: "utf8",
  });
  return { status: done.status, stderr: done.stderr };
}

describe("what owlgen writes, without a server", () => {
  test("types as TypeScript writes them", () => {
    for (const [declared, want] of [
      ["String", "string"],
      ["Integer", "number"],
      ["Float", "number"],
      ["Boolean", "boolean"],
      ["DateTime", "string"],
      ["Ref(users)", "string"],
      ["Vector(64)", "number[]"],
      ["List(String)", "string[]"],
      ["List(Optional(Integer))", "(number | null)[]"],
      ["Optional(Ref(notebooks))", "string | null"],
      ["Optional(List(String))", "string[] | null"],
      ["{ text: String, done: Boolean }", "{ text: string; done: boolean }"],
      ["List({ text: String, due: Optional(DateTime) })", "{ text: string; due?: string | null }[]"],
      ["{ at: { x: Float, y: Float }, tags: List(String) }", "{ at: { x: number; y: number }; tags: string[] }"],
      ["Any", "unknown"],
      ["Optional(Any)", "unknown"],
      ["Object", "unknown"],
      ["Something(new)", "unknown"],
    ] as const) {
      assert.equal(tsType(declared), want, declared);
    }
  });

  test("an optional field is a property that may be absent or null", () => {
    assert.equal(property({ name: "id", type: "String" }), "id: string");
    assert.equal(property({ name: "boss", type: "Optional(Ref(people))" }), "boss?: string | null");
    assert.equal(property({ name: "extra", type: "Optional(Any)" }), "extra?: unknown");
    assert.equal(property({ name: "first-name", type: "String" }), `"first-name": string`);
  });

  test("names as TypeScript writes them", () => {
    for (const [name, func, type] of [
      ["notes_list", "notesList", "NotesList"],
      ["id", "id", "Id"],
      ["note-by.id", "noteById", "NoteById"],
      ["k", "k", "K"],
      ["2nd", "x2nd", "X2nd"],
      // A word the language keeps, and a name the file uses itself.
      ["delete", "deleteQuery", "Delete"],
      ["verify", "verifyQuery", "Verify"],
    ] as const) {
      assert.equal(functionName(name), func, name);
      assert.equal(typeName(name), type, name);
    }
  });

  test("a file is read with each query's comment", () => {
    const found = readQueries(
      "-- A file.\n\n-- name: one\n-- What it is for,\n-- on two lines.\nnotes.select { id }\n-- not its comment\n\n-- name: two\r\nnotes.count()\n",
    );
    assert.deepEqual(found, [
      { name: "one", doc: ["What it is for,", "on two lines."], text: "notes.select { id }" },
      { name: "two", doc: [], text: "notes.count()" },
    ]);
    assert.deepEqual(readQueries("-- only a comment\n"), []);
  });

  test("the file says it is generated, and marks only reads as reads", () => {
    const base = { ok: true as const, collection: "notes", parameters: [] };
    const code = render("queries.oql", [
      {
        name: "note_get",
        doc: ["One note."],
        text: "notes.where { .id == $id }.select { id, title }",
        checked: {
          ...base,
          writes: false,
          one: true,
          takes: [{ name: "id", type: "String" }],
          gives: [{ name: "id", type: "String" }, { name: "updated", type: "DateTime" }],
        },
      },
      { name: "tags", doc: [], text: "notes.group_by { .tags }", checked: { ...base, writes: false, one: false, takes: [], gives: null } },
      {
        name: "note_pin",
        doc: [],
        text: "notes.where { .id == $id }.update { pinned: `${1}` }",
        checked: {
          ...base,
          writes: true,
          one: false,
          takes: [{ name: "id", type: "String" }, { name: "why", type: "Optional(String)" }],
          gives: [{ name: "id", type: "String" }],
        },
      },
    ]);
    for (const want of [
      "// Code generated by owlgen from queries.oql; DO NOT EDIT.",
      `import { many, one, signature, type Client, type Querier, type Row } from "owl-client";`,
      " * One note.\n",
      "export function noteGet(db: Querier, p: NoteGetParams): Promise<NoteGetRow> {",
      "return one<NoteGetRow>(db, noteGetQuery, { id: p.id }, { reads: true });",
      "  updated: string;\n",
      "export function tags(db: Querier): Promise<Row[]> {",
      "  why?: string | null;\n",
      // A statement that writes is not marked as a read, and a parameter left out is sent as null.
      "return many<NotePinRow>(db, notePinQuery, { id: p.id, why: p.why ?? null });",
      // What would end the string, or be read as code in it, is escaped.
      "pinned: \\`\\${1}\\` }`;",
      `["note_get", noteGetQuery, "takes(id:String) gives(id:String, updated:DateTime) one"],`,
      `["tags", tagsQuery, "takes() gives rows"],`,
      "export async function verify(db: Client): Promise<void> {",
    ]) {
      assert.ok(code.includes(want), `the code does not have:\n${want}\n\n${code}`);
    }
  });
});

describe("queries as functions", { skip }, () => {
  let running: Running | undefined;
  let folder = "";
  let shop: Shop | undefined;

  before(async () => {
    if (!binary) return;
    running = await shopServer(SCHEMA);
    // Inside this package, so that the file's import of owl-client finds this build of it.
    folder = mkdtempSync(join(here, ".generated-"));
    writeFileSync(join(folder, "queries.oql"), QUERIES);
    const made = owlgen(running.url, join(folder, "queries.oql"), join(folder, "shopdb.ts"));
    assert.equal(made.status, 0, made.stderr);
    shop = (await import(pathToFileURL(join(folder, "shopdb.ts")).href)) as Shop;
  });
  after(async () => {
    await running?.stop();
    if (folder) rmSync(folder, { recursive: true, force: true });
  });
  const server = (): Running => {
    assert.ok(running, "the server is not running");
    return running;
  };
  const functions = (): Shop => {
    assert.ok(shop, "the module was not written");
    return shop;
  };

  test("the file written is TypeScript, and holds a caller to the names and types", () => {
    writeFileSync(
      join(folder, "use.ts"),
      `import { Client, type Row } from "owl-client";
import { byCustomer, orderCount, orderGet, orderNote, ordersOf, verify, type OrderGetRow, type OrdersOfParams } from "./shopdb.ts";

const db = new Client("http://127.0.0.1:1");

export async function use(): Promise<void> {
  const who: OrdersOfParams = { who: "c1" };
  const orders = await ordersOf(db, who);
  for (const order of orders) {
    const total: number = order.total;
    const placed: string = order.placed;
    const items: Array<{ sku: string; qty: number }> = order.items;
    const note: string | null | undefined = order.note;
    void [total, placed, items, note];
  }
  const order: OrderGetRow = await orderGet(db, { id: "o1" });
  const count: number = (await orderCount(db)).count;
  const rows: Row[] = await byCustomer(db);
  // An optional parameter may be left out or null, and a transaction does as well as the client.
  await orderNote(db, { id: "o1" });
  await db.transaction((tx) => orderNote(tx, { id: "o1", note: null }));
  // @ts-expect-error a misspelt parameter
  await ordersOf(db, { whom: "c1" });
  // @ts-expect-error a parameter of another type
  await orderGet(db, { id: 1 });
  // @ts-expect-error a field the row does not have
  void order.totl;
  // @ts-expect-error one row is not a list
  void order.length;
  await verify(db);
  void [count, rows];
}
`,
    );
    writeFileSync(join(folder, "tsconfig.json"), JSON.stringify({ extends: "../../tsconfig.json", include: ["*.ts"] }));
    const tsc = spawnSync(process.execPath, [join(here, "..", "node_modules", "typescript", "bin", "tsc"), "-p", folder], { encoding: "utf8" });
    assert.equal(tsc.status, 0, tsc.stdout + tsc.stderr);

    const code = readFileSync(join(folder, "shopdb.ts"), "utf8");
    assert.match(code, /^\/\/ Code generated by owlgen from queries\.oql; DO NOT EDIT\./);
    assert.match(code, / \* Orders of one customer,\n \* largest first\.\n/);
    assert.deepEqual(code.match(/^import .*$/gm), [`import { many, one, signature, type Client, type Querier, type Row } from "owl-client";`]);
  });

  test("many rows, one row, and no row", async () => {
    const { db } = server();
    const orders = await functions().ordersOf(db, { who: "c1" });
    assert.deepEqual(orders.map((order) => [order.id, order.total, order.note]), [["o2", 40, "gift"], ["o1", 12.5, undefined]]);
    assert.deepEqual(await functions().ordersOf(db, { who: "nobody" }), []);

    assert.deepEqual(await functions().orderGet(db, { id: "o1" }), { id: "o1", total: 12.5, note: null, who: "Ada" });
    assert.deepEqual(await functions().orderCount(db), { count: 2 });
    await assert.rejects(functions().orderGet(db, { id: "nowhere" }), OwlNoRowError);

    // Rows the server could not tell beforehand come as they are.
    assert.equal((await functions().byCustomer(db)).length, 1);
  });

  test("the same function inside a transaction", async () => {
    const { db } = server();
    const noted = await db.transaction((tx) => functions().orderNote(tx, { id: "o1", note: "fragile" }));
    assert.deepEqual(noted, { id: "o1", note: "fragile" });
    assert.equal((await functions().orderGet(db, { id: "o1" })).note, "fragile");
    // Left out, the parameter is null.
    assert.deepEqual(await functions().orderNote(db, { id: "o1" }), { id: "o1", note: null });
  });

  test("a read carries no key and is sent once, and a write carries one", async () => {
    const proxy = await startProxy(server().url);
    try {
      const far = new Client(proxy.url, { token: TOKEN });
      assert.deepEqual(await functions().orderCount(far), { count: 2 });
      await functions().ordersOf(far, { who: "c1" });
      await functions().orderNote(far, { id: "o2", note: "gift" });
      assert.deepEqual(proxy.seen.map((request) => request.key !== undefined), [false, false, true]);

      proxy.seen.length = 0;
      proxy.loseAnswer = () => true;
      await assert.rejects(functions().orderCount(far), OwlUnreachableError);
      await assert.rejects(far.query(`orders.count()`, undefined, { reads: true }), OwlUnreachableError);
      assert.deepEqual(proxy.seen.map((request) => [request.path, request.key]), [["/v1/query", undefined], ["/v1/query", undefined]]);
      // The mark is the client's own: the server is not sent it.
      assert.deepEqual(JSON.parse(proxy.seen[1]?.body ?? ""), { query: "orders.count()" });
    } finally {
      await proxy.stop();
    }
  });

  test("many and one do the same for a statement held by hand", async () => {
    const { db } = server();
    interface Customer { id: string; name: string }
    assert.deepEqual(await many<Customer>(db, `customers.select { id, name }`, undefined, { reads: true }), [{ id: "c1", name: "Ada" }]);
    assert.equal((await one<Customer>(db, `customers.where { .id == $id }.select { id, name }`, { id: "c1" })).name, "Ada");
    await assert.rejects(one(db, `customers.where { .id == "nobody" }`), OwlNoRowError);
  });

  test("a signature says what a statement takes and gives", async () => {
    const { db } = server();
    const checked = await db.check(`orders.where { .customer == $who && .total > $least }.select { id, total, name: .customer.name, note }`);
    assert.ok(checked.ok);
    assert.equal(
      signature(checked),
      "takes(least:Float, who:Ref(customers)) gives(id:String, total:Float, name:String, note:Optional(String))",
    );
    const counted = await db.check(`orders.count()`);
    assert.ok(counted.ok);
    assert.equal(signature(counted), "takes() gives(count:Integer) one");
    const grouped = await db.check(`orders.group_by { .customer }`);
    assert.ok(grouped.ok);
    assert.equal(signature(grouped), "takes() gives rows");
    const written = await db.check(`orders.where { .id == $id }.update { note: $note }.select { id }`);
    assert.ok(written.ok);
    assert.equal(signature(written), "takes(id:String, note:Optional(String)) gives(id:String) one writes");
  });

  test("a query the schema does not accept stops owlgen, and nothing is written", () => {
    const queries = join(folder, "misspelt.oql");
    const out = join(folder, "misspelt.ts");
    writeFileSync(queries, "-- name: fine\norders.count()\n\n-- name: big_orders\norders.where { .totl > $least }\n\n-- name: lost\nordrs.count()\n");
    const refused = owlgen(server().url, queries, out);
    assert.equal(refused.status, 1);
    assert.match(refused.stderr, /^owlgen: the schema does not accept 2 of the queries in /);
    assert.match(refused.stderr, /\n  big_orders: 'orders' has no field or relationship 'totl'\. Did you mean 'total'\?\n/);
    assert.match(refused.stderr, /\n  lost: /);
    assert.doesNotMatch(refused.stderr, /\n  fine:/);
    assert.ok(!existsSync(out));

    // No server to ask is said plainly too.
    const nowhere = owlgen("", join(folder, "queries.oql"), out);
    assert.equal(nowhere.status, 1);
    assert.match(nowhere.stderr, /^owlgen: no server/);
    assert.ok(!existsSync(out));
  });

  test("verify passes on the schema the file was made for, and says when it has moved on", async () => {
    await functions().verify(server().db);

    // A new server on which the orders' total has another name.
    const moved = await shopServer(SCHEMA.replace("total: Float", "amount: Float"));
    try {
      await assert.rejects(functions().verify(moved.db), (error: unknown) => {
        assert.ok(error instanceof Error);
        const lines = error.message.split("\n");
        assert.equal(lines[0], "the queries no longer fit the schema:");
        assert.equal(lines.at(-1), "run owlgen again");
        // Two queries name the field and are refused; one gives it and has changed.
        assert.deepEqual(lines.slice(1, -1).map((line) => line.split(":")[0]), ["  orders_of", "  order_get"]);
        assert.match(lines[1] ?? "", /^  orders_of: the server does not accept it: 'orders' has no field or relationship 'total'/);
        return true;
      });
      const whole = await moved.db.check(`orders.where { .id == $id }`);
      assert.ok(whole.ok);
      assert.match(signature(whole), /amount:Float/);
    } finally {
      await moved.stop();
    }
  });

  test("a query whose rows changed is told by its signature", async () => {
    const queries = join(folder, "whole.oql");
    writeFileSync(queries, "-- name: order_whole\norders.where { .id == $id }\n");
    const code = await generate(server().db, queries);
    const was = "takes(id:String) gives(id:String, customer:Ref(customers), items:List({ sku: String, qty: Integer }), note:Optional(String), placed:DateTime, total:Float) one";
    assert.ok(code.includes(JSON.stringify(was)), code);

    writeFileSync(join(folder, "whole.ts"), code);
    const whole = (await import(pathToFileURL(join(folder, "whole.ts")).href)) as Pick<Shop, "verify">;
    await whole.verify(server().db);
    const moved = await shopServer(SCHEMA.replace("total: Float", "amount: Float"));
    try {
      await assert.rejects(whole.verify(moved.db), {
        message: `the queries no longer fit the schema:\n  order_whole: was ${was}; is ${was.replace("gives(id:String, ", "gives(id:String, amount:Float, ").replace(", total:Float", "")}\nrun owlgen again`,
      });
    } finally {
      await moved.stop();
    }
  });

  test("what Owl refuses is told by kind", async () => {
    const { db } = server();
    const refusal = async (work: Promise<unknown>): Promise<unknown> => work.then(() => assert.fail("nothing was refused"), (error: unknown) => error);

    const twice = await refusal(db.query(`customers.insert { id: "c3", name: "Cy", email: "ada@x.org" }`));
    assert.ok(twice instanceof OwlError && twice.isNotUnique && isNotUnique(twice));
    assert.equal(twice.problemCode, "not_unique");
    assert.equal(problemCode(twice), "not_unique");
    assert.ok(!twice.isMissingReference && !twice.isStillReferenced && !twice.isCheckFailed);

    const lost = await refusal(db.query(`orders.insert { id: "o9", customer: "nobody", total: 1.0, placed: "2026-01-01", items: [] }`));
    assert.ok(lost instanceof OwlError && lost.isMissingReference && isMissingReference(lost), String(lost));

    const held = await refusal(db.query(`customers.where { .id == "c1" }.delete()`));
    assert.ok(held instanceof OwlError && held.isStillReferenced && isStillReferenced(held), String(held));
    assert.ok(!isCheckFailed(held));

    // A failure that is not a refusal of a statement has no kind.
    const unknown = await refusal(new Client(server().url, { token: "wrong" }).query(`orders.count()`));
    assert.ok(unknown instanceof OwlError);
    assert.equal(unknown.problemCode, "");
    assert.equal(problemCode(new Error("unrelated")), "");
    assert.ok(!isNotUnique(new Error("unrelated")));
  });
});

describe("the notes app's module", { skip }, () => {
  test("is what owlgen writes now for the app's schema and queries", async () => {
    assert.ok(binary);
    const notes = join(repository, "apps", "notes");
    const running = await startServer(binary);
    try {
      await running.db.script(readFileSync(join(notes, "schema.oql"), "utf8"));
      const now = await generate(running.db, join(notes, "queries.oql"));
      const committed = readFileSync(join(notes, "backends", "node", "src", "notesdb.ts"), "utf8");
      assert.ok(now === committed, "apps/notes/backends/node/src/notesdb.ts is out of date: run `pnpm generate` there");
    } finally {
      await running.stop();
    }
  });
});
