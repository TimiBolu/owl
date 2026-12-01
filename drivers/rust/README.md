# Owl driver for Rust

An async client for [owl-server](../../apps/owl-server). It talks to the
server over HTTP and does not link the engine.

Its dependencies are `reqwest` (the HTTP client and its connection pool,
with no default features: no TLS unless you ask for it), `serde` and
`serde_json` (rows in and out), and `thiserror`. It needs a tokio runtime.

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

```rust
// Send a write once only; nought turns the retry off.
let db = Client::builder(url).write_retries(0).build();
```

A commit sent again may be answered `no_such_transaction`. The commit was
then not made and nothing was applied; `transaction` runs the closure
again, as it does after a conflict, and a `commit` of your own returns the
error. Statements inside a transaction, `begin`, `rollback` and `script`
are sent once, as before.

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

## The rest

`check(text)` says whether a statement would be accepted, without running
it; `catalogue()` says what is in the database; `backup()` takes a backup
into the server's backup directory; `health()` says the server is up. Each
gives the server's answer as JSON.

## Failures

Every call gives `Result<_, owl_client::Error>`:

| Variant | When |
| --- | --- |
| `Server { status, code, message, problem }` | The server answered with a failure. The fields are the server's, unchanged. `code` is one of `conflict`, `rejected`, `parse_error`, `invalid_request`, `read_only`, `over_budget`, `no_such_transaction`, `unauthorized`, `not_found`, `internal`. `problem` is the failure as data, when it is one of a statement; `error.problem()` reads it. |
| `Unreachable { url, reason }` | No answer came, also after a write was sent again. `code()` is `owl_unreachable`. |
| `Encode`, `Decode` | The request could not be written as JSON, or the answer could not be read into the type asked for. |
| `TransactionOver` | A commit on a transaction that is already over. |
| `UnknownQuery`, `ReadQueries` | From named queries. |

`error.is_conflict()` tells a lost commit from any other failure;
`status()`, `code()` and `problem()` read the fields whatever the variant.

## Testing

The tests start a real server on a free port. Build it first:

```bash
cargo build -p owl-server
```

```bash
cargo test -p owl-client
```

`OWL_SERVER_BIN` names another server binary to test against.
