import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { Queries, UnknownQueryError, loadQueries } from "../dist/index.js";

const FILE = `-- The queries of an application.
-- Nothing above the first name is a query.
orders.delete()

-- name: recent
-- The newest first.
orders
  .sort { .placed.desc }
  .limit($n)

-- name:   by_customer  
orders.where { .customer == $who }  -- a comment after text is kept: it is OQL's to read

-- name: empty
-- name: count
orders.count()
`;

test("queries are read by name, trimmed, with comment lines dropped", () => {
  const queries = Queries.parse(FILE);
  assert.equal(queries.get("recent"), "orders\n  .sort { .placed.desc }\n  .limit($n)");
  assert.equal(queries.get("by_customer"), "orders.where { .customer == $who }  -- a comment after text is kept: it is OQL's to read");
  assert.equal(queries.get("empty"), "");
  assert.equal(queries.get("count"), "orders.count()");
});

test("the names are given in file order", () => {
  const queries = Queries.parse(FILE.replaceAll("\n", "\r\n"));
  assert.deepEqual(queries.names, ["recent", "by_customer", "empty", "count"]);
  assert.deepEqual(queries.entries()[3], { name: "count", query: "orders.count()" });
  assert.equal(queries.size, 4);
  assert.ok(queries.has("recent") && !queries.has("orders.delete()"));
});

test("an unknown name is an error", () => {
  const queries = Queries.parse(FILE);
  assert.throws(() => queries.get("recnt"), (error) => error instanceof UnknownQueryError && error.queryName === "recnt");
  assert.throws(() => queries.get("toString"), UnknownQueryError);
});

test("a file is loaded from disk", () => {
  const folder = mkdtempSync(join(tmpdir(), "owl-ts-queries-"));
  try {
    const path = join(folder, "queries.oql");
    writeFileSync(path, FILE);
    assert.deepEqual(loadQueries(path).names, ["recent", "by_customer", "empty", "count"]);
    assert.throws(() => loadQueries(join(folder, "missing.oql")), /ENOENT/);
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
});
