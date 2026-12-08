# Owl driver for TypeScript

A client for [owl-server](../../apps/owl-server), for Node.js 22.18 or later.
It uses the built-in `fetch` and has no dependencies.

The package is not published. Build it here and depend on the folder:

```bash
pnpm install && pnpm build
```

```json
{ "dependencies": { "owl-client": "link:../path/to/drivers/typescript" } }
```

```ts
import { Client } from "owl-client";

const db = new Client("http://127.0.0.1:7878", { token: process.env.OWL_TOKEN });

// Declare the schema once.
await db.script(`
  schema customers { id: String, name: String }
  schema orders { id: String, customer: Ref(customers), total: Float, stock: Integer = 0 }
`);

// Insert plain objects. A reference is the id it points at.
const ids = await db.insert("orders", [{ id: "o1", customer: "c1", total: 12.5 }]);

// Name the shape of a row to have the rows typed. Values go in parameters.
interface Order { id: string; customer: string; total: number; stock: number }
const orders = await db.query<Order>(
  `orders.where { .customer == $who && .total >= $least }.sort { .id.asc }`,
  { who: "c1", least: 10 },
);

// Or leave it out: a row is then a Record<string, unknown>.
const rows = await db.query(`orders.select { id, who: .customer.name }`);
```

The shape given to `query<Row>` is taken on trust; nothing checks the rows
against it. A row's fields are in the order the query asked for them, and a
row passed on with `JSON.stringify` keeps that order.

A query can be held to reading, and to a budget of time and rows:

```ts
await db.query(typed, undefined, { readOnly: true, maxMs: 2000, maxRows: 5000 });
```

## Reading your own write from another server

Every answer to a statement or insert outside a transaction, and to a
commit, says the number of the database's last commit. The client keeps the
highest it has seen in `db.lastLsn`, which is 0 before any. A write the
client made is that commit or an earlier one.

A read-only replica may be a little behind the server that takes the
writes. To read from it what was just written, give the query the writer's
number as `minLsn`:

```ts
const writer = new Client("http://writer:7878", { token });
const replica = new Client("http://replica:7878", { token });

await writer.insert("orders", [{ id: "o2", customer: "c1", total: 40 }]);
const rows = await replica.query(`orders.where { .id == "o2" }`, undefined, {
  readOnly: true,
  minLsn: writer.lastLsn,
});
```

A server that has not reached that commit refuses with the code
`stale_replica`, and `isStale(error)`, or `error.isStale`, says so. The
driver does not ask again by itself: wait a moment and retry, or ask the
writer.

`check(text)` says whether a statement would be accepted without running
it, and for one that would: whether it writes, the parameters it `takes`
and the fields of each row it `gives`, with their types.
`catalogue()` says what is in the database, `backup()` takes a backup into
the server's backup directory, and `health()` says the server is up.

## Writes that must not be lost

One statement is atomic by itself, so most updates need no transaction:

```ts
// Takes one from stock only if there is one. rows.length says whether it did.
const rows = await db.query(
  `orders.where { .id == $id && .stock > 0 }.update { stock: .stock - 1 }`,
  { id: "o1" },
);
```

To make several statements one step, hand the work to `transaction`. It
commits what the function did, rolls back if the function throws, and runs
the function again if another commit got there first:

```ts
await db.transaction(async (tx) => {
  const [a, b] = await tx.query<Account>(
    `accounts.where { .id == $a || .id == $b }.sort { .id.asc }`, { a: from, b: to });
  await tx.query(`accounts.where { .id == $id }.update { balance: $v }`, { id: from, v: a.balance - amount });
  await tx.query(`accounts.where { .id == $id }.update { balance: $v }`, { id: to, v: b.balance + amount });
});
```

Because the function may run more than once, it must read what it needs
afresh each time and must not send an email or charge a card inside it. It
runs up to three times; `new Client(url, { transactionAttempts: n })` changes
that. When every attempt loses, the conflict is thrown. `transaction` gives
back what the function returned.

`begin()`, `tx.commit()` and `tx.rollback()` are there for when you need to
hold the transaction yourself.

## Writes are sent again safely

If the connection drops after a write was sent, the client cannot tell
whether it ran. So `query` and `insert` outside a transaction, and every
commit, carry an `Idempotency-Key` header that the driver makes afresh for
each call. When the server gives no answer (it cannot be reached, the
connection closes early, or `timeoutMs` passes), the same request is sent
again with the same key, after 50 ms and then after 200 ms. The server runs
the write once however many times it arrives, and gives the first answer
again. An answer from the server, whatever its status, is never sent again.

It is sent up to two more times; `new Client(url, { writeRetries: n })`
changes that, and `writeRetries: 0` turns it off. Statements inside a
transaction, `begin`, `rollback` and `script` are sent once.

A query marked `readOnly` is also sent once, with no key. The server does
not keep the answer to a read, so sending one again after `timeoutMs`
passed would only run it again. A query not so marked keeps the key and
the resend, since the driver cannot tell whether it writes.

`{ reads: true }` says so for a statement you know does not write: it is
sent once, with no key, and unlike `readOnly` nothing is asked of the
server. The functions `owlgen` writes use it for the queries the server
said do not write.

If a commit gets no answer and, sent again, is answered with
`no_such_transaction`, the commit was not made and nothing was applied.
`transaction` then runs the function again, as it does for a conflict, and
`tx.commit()` throws the server's error for you to do the same.

## One database of many

A server may hold many databases. Name one when the client is made, and
every request goes to it, at `/v1/db/{name}/...`:

```ts
const shop = new Client("http://127.0.0.1:7878", { token, database: "shop" });
```

Without `database` the client talks to the server's own database.

Three calls are about the server's databases, so they go to the server
whatever `database` the client was made with:

```ts
await db.databases();            // [{ name: "shop", open: true }], in order of name
await db.createDatabase("shop"); // true if it was made now, false if it was there
await db.deleteDatabase("shop"); // removes it and everything in it
```

The server refuses `deleteDatabase`, with the code `in_use`, while a
request or an open transaction is using the database.

## Following the writer

A database kept in an object store has one writer, and a standby takes its
place when it stops. Give the client the addresses of the other servers,
the standby and the readers, and it finds the new writer by itself:

```ts
const db = new Client("http://owl-a:7878", {
  token,
  servers: ["http://owl-b:7878", "http://owl-c:7878"],
});
```

`findWriter()` asks the server the client talks to, then each of
`servers`, who the writer is. The first that names a writer at another
address is believed, and every later request goes there. It gives whether
the client moved, and `db.url` is the address the client talks to now.

The client calls it by itself in two cases:

- **The server refuses a request with `lease_lapsed`.** It was the writer
  and no longer is, and it did nothing. The same request, with the same
  idempotency key, is sent once to the new writer. A statement inside a
  transaction, a commit and a rollback are not: a transaction lives on the
  server that opened it, so the refusal is thrown.
- **The server gives no answer**, after the write was sent again as often
  as `writeRetries` allows. Only the other `servers` are asked. A request
  that is safe to send again is then sent to the new writer. One that
  writes nothing is: `catalogue`, `check`, and a query marked `readOnly`
  or `reads` outside a transaction. So is a write with an idempotency
  key, a `query` or `insert` outside a transaction, sent with the same
  key: the server keeps the key in the same commit as the write, so the
  new writer has the key if it has the write, and makes the write once
  either way. Opening a transaction is sent again too, since it writes
  nothing. A request that may write and has no key is not sent again:
  `script`, `backup` and anything inside a transaction. Its
  `OwlUnreachableError` is thrown, whether it was applied is not known,
  and the next request goes to the new writer.

When no server names another writer the client stays where it is and the
failure is thrown. `followWriter: false` turns the two cases off;
`findWriter()` still moves the client when you call it.

## Failures

A failure reported by the server is thrown as an `OwlError`, unchanged: the
HTTP `status`, the server's `code` (`conflict`, `rejected`, `parse_error`,
`invalid_request`, `read_only`, `over_budget`, `no_such_transaction`,
`stale_replica`, `unauthorized`, `not_found`, `internal`), its `message`, and for a statement
its `problem`: where the mistake is, the name that was probably meant, and
the names that do exist.

A refused write says what kind of refusal it is, so nothing has to read
the message. Each is a function and a property of the error, as
`isNotUnique(error)` and `error.isNotUnique`:

| | The write was refused because |
| --- | --- |
| `isNotUnique` | a value that must be unique is already there |
| `isMissingReference` | it refers to a row that is not there |
| `isStillReferenced` | it would delete a row others refer to |
| `isCheckFailed` | a schema's `check` does not hold |

`problemCode(error)`, or `error.problemCode`, gives the code itself, for
the ones not listed. It is `""` for a failure that has no `problem`.

`isConflict(error)`, or `error.isConflict`, tells a lost commit from any
other failure. `isStale(error)`, or `error.isStale`, tells a query refused
by a server that is behind the `minLsn` asked for.

When the server cannot be reached, or `timeoutMs` passes without an answer,
the error is an `OwlUnreachableError`: an `OwlError` with the code
`owl_unreachable` and the status 0. For a write this comes only after the
write was sent again as often as `writeRetries` allows; whether it was
applied is then not known. A query marked `readOnly` or `reads` is sent
once.

## Queries kept in a file

`loadQueries(path)` reads queries by name from a file, so that an
application holds no query text of its own:

```
-- name: recent_orders
-- Other lines that start with two dashes are comments.
orders.sort { .placed.desc }.limit($n)

-- name: orders_of
orders.where { .customer == $who }
```

```ts
import { loadQueries } from "owl-client";

const queries = loadQueries("queries.oql");
const rows = await db.query(queries.get("recent_orders"), { n: 10 });
queries.names; // ["recent_orders", "orders_of"], in file order
```

A query starts at its `-- name:` line and runs to the next one, trimmed.
`get` throws an `UnknownQueryError` for a name the file does not have.
`Queries.parse(text)` does the same from text already in hand.

## Queries as functions

`owlgen` reads that file and writes a TypeScript function for every query
in it, with what the query takes and what it gives as types:

```bash
node node_modules/owl-client/dist/owlgen.js --queries queries.oql --out src/shopdb.ts
```

The package names it as its `bin`, so where your package manager links
those it is `owlgen`. It asks an Owl server that holds the schema (`--url`
and `--token`, or `OWL_URL` and `OWL_TOKEN`) what each query takes and
gives. For the file above it writes:

```ts
export interface OrdersOfParams {
  who: string;
}

export interface OrdersOfRow {
  id: string;
  customer: string;
  items: { sku: string; qty: number }[];
  note?: string | null;
  placed: string;
  stock: number;
  total: number;
}

export function ordersOf(db: Querier, p: OrdersOfParams): Promise<OrdersOfRow[]>;

export function recentOrders(db: Querier, p: RecentOrdersParams): Promise<RecentOrdersRow[]>;
```

```ts
import { ordersOf } from "./shopdb.js";

for (const order of await ordersOf(db, { who: "c1" })) {
  console.log(order.id, order.total, new Date(order.placed).getFullYear());
}
```

- **The queries stay in OQL**, in the one file every language reads.
  Nothing here builds a query, and there are no models: the schema is the
  database's.
- **A mistake is found when the code is made.** A query the schema does
  not accept stops `owlgen`, with the server's words: `orders_of: 'orders'
  has no field or relationship 'totl'. Did you mean 'total'?`. It exits
  with status 1 and writes nothing. A parameter left out or misspelt in
  TypeScript does not compile.
- **`db` is the client or a transaction.** Each function takes a
  `Querier`, which a `Client` and a `Transaction` both are.
- **One row or many.** A query that gives one row at most (it ends in
  `first()` or `count()`, inserts or upserts one row, or asks by `id`)
  gives the row, and throws an `OwlNoRowError` when there is none.
- **A query that reads is sent as one.** The server says which queries
  write. The others carry no idempotency key and are sent once.
- **Types.** `String` is `string`, `Integer` and `Float` are `number`,
  `Boolean` is `boolean`, `DateTime` is a `string` (RFC 3339 text, as the
  driver gives it), a reference the `string` id it points at, `List(T)` an
  array, a vector `number[]`, and an object type is written out in place,
  with the objects and lists inside it: a select inside a select is
  `{ id: string; tags: string[] }[]`, and an object that may not be there
  is `{ id: string; name: string } | null`.
  An `Optional(T)` field is a property that may be absent or `null`: a
  parameter left out is sent as null, and in a row the server gives an
  optional field with no value as `null` when the query selects it, and
  leaves it out of a whole row. A type the server cannot tell is
  `unknown`, and a query whose rows it cannot tell gives them as `Row[]`.
- **The types are taken on trust at run time.** Nothing checks a row
  against its interface; `verify` is what says the two still agree.

The file also has `verify(db)`. Call it when the program starts: it asks
the server about every query again and throws an error that names the ones
the schema no longer accepts, or that now take or give something else.
Then the schema has moved on and the file is to be made again.

The file has the queries themselves as well, as `queries`: the name and
text of each in the order the queries file has them, with its signature as
it was when the file was written. A program that shows or lists its
queries reads them there, and needs no queries file when it runs:

```ts
import { queries } from "./shopdb.js";

for (const { name, text } of queries) console.log(name, text);
```

`verify` goes through the same list.

### Names

`orders_of` becomes the function `ordersOf`, the interfaces
`OrdersOfParams` and `OrdersOfRow`, and a constant `ordersOfQuery` that
holds its text. `owlgen` renames nothing to make two queries fit. It
stops, with status 1 and nothing written, before it asks the server
anything, when:

- a name is given to two queries in the file: `the name order_count is
  given to two queries, at lines 1 and 4: rename one`;
- two queries come to the same name in TypeScript, as `order_count` and
  `orderCount` do, or `notes` and `notes_query`: `the queries order_count
  and orderCount would both declare orderCount: rename one`;
- a query comes to a name the file uses itself, which are `queries`,
  `verify`, `many`, `one` and `signature`: `the query verify would declare
  verify, a name the file written uses itself: rename it`.

The one name that is changed is a word TypeScript keeps: the function for
a query named `delete` is `deleteQuery`. If there is a query named
`delete_query` too, the two clash and `owlgen` stops as above.

`many<Row>(db, text, params)` and `one<Row>(db, text, params)` are what the
functions are written with, and do the same for a statement you hold
yourself. `signature(checked)` writes what `check` said a statement takes
and gives on one line, the same line in every language's driver; `verify`
compares it.

## What to know about numbers

Rows are read with `JSON.parse`, so every number is a JavaScript `number`: a
whole number beyond 2^53 loses its last digits, and a float that happens to
be whole (`40.0`) is written back out as `40`.

## Testing

The tests start a real server. Build it first, or name one with
`OWL_SERVER_BIN`:

```bash
cargo build -p owl-server
```

```bash
pnpm typecheck && pnpm test
```
