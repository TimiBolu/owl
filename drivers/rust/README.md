# Owl driver for Rust

An async client for [owl-server](../../apps/owl-server). It talks to the
server over HTTP and does not link the engine.

Its dependencies are `hyper` and `reqwest`, which is built on it (both
with no default features: no TLS unless you ask for it), `serde` and
`serde_json` (rows in and out), and `thiserror`. It needs a tokio runtime.

Plain HTTP goes through `hyper`'s client, which takes less CPU a request.
`reqwest` takes an https address, a proxy named by `HTTP_PROXY` or
`ALL_PROXY`, a redirect, and everything when you give the builder a client
of your own.

```toml
[dependencies]
owl-client = { git = "https://github.com/TimiBolu/owl" }
# For a server behind https:
# owl-client = { git = "https://github.com/TimiBolu/owl", features = ["rustls-tls"] }
```

```rust
use owl_client::{Client, Row};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, Deserialize)]
struct Order { id: String, customer: String, total: f64 }

let db = Client::builder("http://127.0.0.1:7878")
    .token(std::env::var("OWL_TOKEN")?)
    .build();

// Declare the schema once.
db.script("
    schema customers { id: String, name: String }
    schema orders { id: String, customer: Ref(customers), total: Float, stock: Integer = 0 }
").await?;

// Insert structs or maps. A reference is the id it points at.
let ids = db.insert("orders", [Order { id: "o1".into(), customer: "c1".into(), total: 12.5 }]).await?;

// Query into structs, with serde. Values go in parameters.
let orders: Vec<Order> = db
    .query(
        "orders.where { .customer == $who && .total >= $least }.sort { .id.asc }",
        json!({ "who": "c1", "least": 10 }),
    )
    .await?;

// Or into rows as the server sent them, with their fields in the order the
// statement asked for. Pass () when there are no parameters.
let rows: Vec<Row> = db.query("orders.select { id, who: .customer.name }", ()).await?;
```

`Row` is `serde_json::Map<String, Value>`; `serde_json::Value` works too.
Both keep the order of a row's fields, also when written out again, because
the driver turns on serde_json's `preserve_order`.

A `Client` is cheap to clone and safe to share between tasks. Requests are
bounded by a timeout, 30 seconds unless `Builder::timeout` says otherwise.

## Limits on a query

```rust
use owl_client::QueryOptions;

// Refused if it would write, and stopped if it costs more than this.
let limits = QueryOptions::new().read_only(true).max_ms(2000).max_rows(5000);
let rows: Vec<Row> = db.query_with(typed_by_a_person, (), limits).await?;
```

## Reading your own write from a replica

Every answer to a query or insert outside a transaction, and to a commit,
carries the number of the database's last commit. The client keeps the
highest it has seen, and `last_lsn()` gives it: nought before any, and
after a write a number at or past that write's own commit.

A query can ask for a server that has reached a commit, with `min_lsn`. A
replica that has not yet reached it refuses, and `error.is_stale()` holds.
The driver does not ask again by itself: wait a moment, or ask the writer.

```rust
let writer = Client::builder("http://writer:7878").token(token).build();
let replica = Client::builder("http://replica:7878").token(token).build();

writer.insert("orders", [order]).await?;
let after = QueryOptions::new().read_only(true).min_lsn(writer.last_lsn());
let rows: Vec<Row> = match replica.query_with("orders.count()", (), after).await {
    Err(error) if error.is_stale() => writer.query("orders.count()", ()).await?,
    answer => answer?,
};
```

## Writes that must not be lost

One statement is atomic by itself, so most updates need no transaction:

```rust
// Takes one from stock only if there is one. rows.len() says whether it did.
let rows: Vec<Row> = db
    .query("orders.where { .id == $id && .stock > 0 }.update { stock: .stock - 1 }", json!({ "id": "o1" }))
    .await?;
```

To make several statements one step, hand the work to `transaction`. It
commits what the closure did, rolls back if the closure gives an error, and
runs the closure again if another commit got there first:

```rust
let (from, to) = (&from, &to);
db.transaction(|tx| async move {
    let accounts: Vec<Account> = tx
        .query("accounts.where { .id == $a || .id == $b }.sort { .id.asc }", json!({ "a": from, "b": to }))
        .await?;
    tx.query::<Row>("accounts.where { .id == $id }.update { balance: $v }", json!({ "id": from, "v": accounts[0].balance - amount })).await?;
    tx.query::<Row>("accounts.where { .id == $id }.update { balance: $v }", json!({ "id": to, "v": accounts[1].balance + amount })).await?;
    Ok::<_, owl_client::Error>(())
})
.await?;
```

Because the closure may run more than once, it must read what it needs
afresh each time and must not send an email or charge a card inside it. It
is tried three times unless `Builder::transaction_attempts` says otherwise;
then the conflict is returned. The closure is given the transaction by
value, and what else it uses it borrows: take references before it, as
`from` and `to` are above.

The closure's error may be your own type, so long as it implements
`From<owl_client::Error>`.

`begin`, `commit` and `rollback` are there for when you need to hold the
transaction yourself.

## Writes sent again

A query or insert outside a transaction, and a commit, are sent with an
`Idempotency-Key` that the driver makes for each call. The server applies
a write once however many times it arrives with the same key. So when no
answer comes, because the connection broke or the request ran out of time,
the driver waits a moment and sends the same request again, twice at most,
and gives the answer of the one time it ran. An answer from the server,
whatever its status, is never sent for again.

A query marked `read_only`, or `reads` (known not to write, and asking
nothing of the server), is sent once and carries no key. The server
does not keep reads, so sending one again after it ran out of time would
only run it again. A query not marked so keeps the key and is sent again,
since the driver cannot tell whether it writes.

```rust
// Send a write once only; nought turns the retry off.
let db = Client::builder(url).write_retries(0).build();
```

A commit sent again may be answered `no_such_transaction`. The commit was
then not made and nothing was applied; `transaction` runs the closure
again, as it does after a conflict, and a `commit` of your own returns the
error. Statements inside a transaction, `begin`, `rollback` and `script`
are sent once.

## One database of many, and following the writer

A server can hold many databases. `Builder::database` names one, and every
request then goes to `/v1/db/{name}/...`. Without it the client talks to
the server's own database.

```rust
let db = Client::builder("http://127.0.0.1:7878").token(token).database("shop").build();
```

Three calls are about the server's databases and go to the server,
whatever database the client was made with. `databases()` lists them, each
with its `name` and whether it is `open`. `create_database(name)` makes one
if it is not there, and says whether it was made now.
`delete_database(name)` removes one and everything in it; the server
refuses with the code `in_use` while a request or an open transaction is
using it.

A database kept in an object store has one writer, and a standby takes its
place when it stops. `Builder::servers` gives the addresses of the other
servers, the standby and the readers, so the client can ask them who the
writer is.

```rust
let db = Client::builder("http://a:7878")
    .token(token)
    .servers(["http://b:7878", "http://c:7878"])
    .build();
```

`find_writer()` asks the server the client talks to, then each of the
others. The first that names a writer at another address is believed: the
client and its clones send every later request there, and `find_writer()`
gives `true`. `url()` is the address the client talks to now.

The client does this by itself in two cases:

- **The server refuses a request with `lease_lapsed`.** It was the writer
  and no longer is, and nothing was done. The client finds the writer and
  sends the same request there once, with the same key. A statement in a
  transaction, a commit and a rollback do not move: a transaction lives on
  the server that opened it, so the refusal is returned.
- **No answer comes**, also after a write was sent again. The client asks
  only the other servers. A request that writes nothing (`catalogue`,
  `check`, and a query marked `read_only` or `reads` outside a
  transaction) is then sent to the new writer. So is a write with a key:
  the key is kept in the same commit as the write, so the new writer has
  it if it has the write, and makes the write once either way. Opening a
  transaction is sent again too, since it writes nothing. A script, a
  backup and a statement in a transaction have no key and may have been
  run: `Unreachable` is returned, and the next request goes to the new
  writer.

`Builder::follow_writer(false)` turns this off. `find_writer()` still
works when called.

## Named queries

Queries can be kept in a file and asked for by name, so that a program
holds no query text:

```text
-- name: order_by_id
-- A line that starts with two dashes is a comment.
orders.where { .id == $id }
```

```rust
let queries = owl_client::load_queries("queries.oql")?;
let rows: Vec<Row> = db.query(queries.get("order_by_id")?, json!({ "id": "o1" })).await?;
queries.names(); // in the order the file gives them
```

A name the file does not hold is an error.

## Queries as functions

`owlgen` reads that file and writes a Rust function for every query in it,
with what the query takes and what it gives as Rust types:

```bash
cargo run -p owl-client --bin owlgen -- --queries queries.oql --out src/shopdb.rs
```

It asks an Owl server that holds the schema (`--url` and `--token`, or
`OWL_URL` and `OWL_TOKEN`) what each query takes and gives. For a file
with `open_orders` and `order_count` it writes:

```rust
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct OpenOrdersParams {
    pub who: String,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct OpenOrdersRow {
    pub id: String,
    pub customer: String,
    pub items: Vec<OpenOrdersRowItems>,
    #[serde(default)]
    pub note: Option<String>,
    pub placed: String,
    pub stock: i64,
    pub total: f64,
}

pub struct OpenOrdersRowItems {
    pub sku: String,
    pub qty: i64,
}

/// Orders of one customer, largest first.
pub async fn open_orders(db: &impl Querier, p: &OpenOrdersParams) -> Result<Vec<OpenOrdersRow>, Error>

pub async fn order_count(db: &impl Querier) -> Result<OrderCountRow, Error>
```

```rust
mod shopdb;

let orders = shopdb::open_orders(&db, &shopdb::OpenOrdersParams { who: "c1".into() }).await?;
for order in &orders {
    println!("{} {} {}", order.id, order.total, order.placed);
}
```

The file is a module of your crate, which needs `owl-client`, `serde`
with `derive`, and `serde_json`. It is written through `rustfmt` when that
is installed.

- **The queries stay in OQL**, in the one file every language reads.
  Nothing here builds a query, and there are no models: the schema is the
  database's.
- **A mistake is found when the code is made.** A query the schema does
  not accept stops `owlgen`, with the server's words: `open_orders:
  'orders' has no field or relationship 'totl'. Did you mean 'total'?`,
  and no file is written. A parameter misspelt in Rust does not compile,
  nor does one left out, unless the rest are asked for with
  `..Default::default()`.
- **`db` is the client or a transaction.** Each function takes a
  `Querier`, which a `Client` and a `Transaction` both are.
- **One row or many.** A query that gives one row at most (it ends in
  `first()` or `count()`, inserts or upserts one row, or asks by `id`)
  returns the row, and `Error::NoRow` when there is none.
- **The row's type can be yours.** Beside each function is one named
  with `_as`, which takes the same parameters and decodes each row as the
  type you name: `open_orders_as::<owl_client::Row>(&db, &p)` gives the
  rows as the server wrote them, to pass on unchanged.
- **A query that reads is sent as one.** The server says which queries
  write. The others are run with `QueryOptions::new().reads(true)`: they
  carry no idempotency key and are sent once. Unlike `read_only`, `reads`
  asks nothing of the server.
- **Types.** `String` is `String`, `Integer` `i64`, `Float` `f64`,
  `Boolean` `bool`, `DateTime` a `String` of RFC 3339 text (the driver
  depends on no time library), a reference the `String` id it points at,
  `List(T)` a `Vec`, `Optional(T)` an `Option`, a vector `Vec<f32>`, and an
  object a struct of its own, named after the struct and the field it is
  in: `OpenOrdersRowItems`. That holds for an object inside a list, inside
  another object, and for one that may not be there, which is an `Option`
  of its struct. A type the server cannot tell is `serde_json::Value`, and
  a query whose rows it cannot tell returns them as
  `Vec<serde_json::Value>`.
- **Names that clash stop `owlgen`.** It writes nothing and ends with
  status 1 when a name is given twice in the queries file, when two
  queries would be written under one name, or when a query would take a
  name the file has for itself. The message names both queries:

  ```text
  owlgen: names clash in queries.oql, and nothing is written:
    order_count is given twice, at lines 1 and 7
    orders and orders_as would both be written as `orders_as`: the function named with `_as` of orders and the function of orders_as
    verify would be written as the function `verify`, which the file has for its check against the schema
  ```

  What is compared is everything a query is written as: its function, the
  one named with `_as`, the constant of its text, its `Params` and `Row`
  structs and the structs of the objects inside them. So `noteGet`
  clashes with `note_get`, and no query can be called `verify`. No name
  is changed to make room; only a word Rust keeps for itself is written
  another way, `type` as `r#type`.

The file also has `verify(&db)`. Call it when the program starts: it asks
the server about every query again and says which ones the schema no
longer accepts, or now takes or gives something else, as
`Error::QueriesChanged`. Then the schema has moved on and the file is to
be made again.

The queries themselves are in the file too, as `QUERIES`: for each its
name, its text and its signature, in the order of the queries file. A
program that lists its queries reads them there and needs no
`queries.oql` when it runs. `verify` asks about the same list.

```rust
for (name, text, _signature) in shopdb::QUERIES {
    println!("{name}: {text}");
}
```

`owl_client::many` and `owl_client::one` are what the functions are
written with, and do the same for a statement you hold yourself.
`db.checked(text)` is what `owlgen` asks: the answer of `check` as a
`Checked`, whose `signature()` is the one line `verify` compares.

## The rest

`check(text)` says whether a statement would be accepted, without running
it; `catalogue()` says what is in the database; `backup()` takes a backup
into the server's backup directory; `health()` says the server is up. Each
gives the server's answer as JSON.

## Failures

Every call gives `Result<_, owl_client::Error>`:

| Variant | When |
| --- | --- |
| `Server { status, code, message, problem }` | The server answered with a failure. The fields are the server's, unchanged. `code` is one of `conflict`, `rejected`, `parse_error`, `invalid_request`, `read_only`, `over_budget`, `no_such_transaction`, `stale_replica`, `lease_lapsed`, `in_use`, `unauthorized`, `not_found`, `internal`. `problem` is the failure as data, when it is one of a statement; `error.problem()` reads it. |
| `Unreachable { url, reason }` | No answer came, also after a write was sent again; a query marked `read_only` was sent once. `code()` is `owl_unreachable`. |
| `Encode`, `Decode` | The request could not be written as JSON, or the answer could not be read into the type asked for. |
| `TransactionOver` | A commit on a transaction that is already over. |
| `NoRow` | A statement that gives one row at most gave none: from `one` and the functions `owlgen` writes. |
| `QueriesChanged` | From `verify`: the queries no longer fit the schema. Each line names a query and what changed. |
| `UnknownQuery`, `ReadQueries` | From named queries. |

`error.is_conflict()` tells a lost commit from any other failure, and
`error.is_stale()` a replica that has not reached the commit asked for;
`status()`, `code()` and `problem()` read the fields whatever the variant.

What Owl refuses in a statement is told by kind. `error.problem_code()` is
the `code` inside the server's `problem`, and empty for any other failure:

| Method | `problem_code()` | When |
| --- | --- | --- |
| `is_not_unique()` | `not_unique` | A write of a value that must be unique and is already there. |
| `is_missing_reference()` | `missing_reference` | A write that refers to a row that is not there. |
| `is_still_referenced()` | `still_referenced` | A delete of a row that other rows still refer to. |
| `is_check_failed()` | `check_failed` | A write refused by a schema's check. |

## Testing

The tests in `tests/server.rs` start a real server on a free port, and
those in `tests/take_over.rs` a writer and a standby that takes over from
it. Those in `tests/writer.rs` use stand-in servers and need none
(`cargo test -p owl-client --test writer`). Build the server first:

```bash
cargo build -p owl-server
```

```bash
cargo test -p owl-client
```

`OWL_SERVER_BIN` names another server binary to test against.
