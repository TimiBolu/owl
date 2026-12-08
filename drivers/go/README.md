# Owl driver for Go

A client for [owl-server](../../apps/owl-server). Standard library only.

```bash
go get github.com/TimiBolu/owl/drivers/go
```

```go
import owl "github.com/TimiBolu/owl/drivers/go"

db := owl.New("http://127.0.0.1:7878", owl.WithToken(os.Getenv("OWL_TOKEN")))

// Declare the schema once.
err := db.Script(ctx, `
    schema customers { id: String, name: String }
    schema orders { id: String, customer: Ref(customers), total: Float, stock: Integer = 0 }
`)

// Insert structs or maps. A reference is the id it points at.
ids, err := db.Insert(ctx, "orders", []Order{{ID: "o1", Customer: "c1", Total: 12.5}})

// Query into structs, matched by their json tags. Values go in parameters.
var orders []Order
err = db.QueryInto(ctx, &orders,
    `orders.where { .customer == $who && .total >= $least }.sort { .id.asc }`,
    owl.Params{"who": "c1", "least": 10})

// Or into rows: whole numbers are int64, other numbers float64.
rows, err := db.Query(ctx, `orders.select { id, who: .customer.name }`, nil)
```

`owl.New` also takes `owl.WithTransactionAttempts(n)` (16 unless set) and
`owl.WithHTTPClient(client)` for your own timeouts and connection pool.

## Rows in the order asked for

The server writes a row's fields in the order the statement asked for them.
A Go map does not keep an order, so `Query` loses it. `QueryRaw` gives each
row as the JSON the server wrote: pass it on unchanged, or decode the
fields you need from it.

```go
rows, err := db.QueryRaw(ctx, `orders.select { total, id }`, nil)
// rows[0] is json.RawMessage(`{"total":12.5,"id":"o1"}`)
```

`QueryInto` with a `*[]json.RawMessage` does the same. `Tx` has all three.

## Limits on a query

`Query`, `QueryRaw` and `QueryInto` take options after the parameters, for
a statement you did not write yourself:

```go
rows, err := db.QueryRaw(ctx, typed, nil, owl.ReadOnly(), owl.MaxMs(2000), owl.MaxRows(5000))
```

`ReadOnly` has the server refuse a statement that would write (`read_only`,
403). `MaxMs` and `MaxRows` stop one that costs more (`over_budget`, 422).
`MinLSN` is for reading from a replica: see below.

## Queries kept in a file

A program need not hold query text. Keep the statements in a file under
names and send them by name:

```
-- name: open_orders
-- Orders of one customer, largest first.
orders.where { .customer == $who }.sort { .total.desc }

-- name: order_count
orders.count()
```

```go
queries, err := owl.LoadQueries("queries.oql")
text, err := queries.Get("open_orders") // an unknown name is an error
rows, err := db.Query(ctx, text, owl.Params{"who": "c1"})
names := queries.Names()                // in the order of the file
```

A query runs from its `-- name:` line to the next one. Other lines that
start with `--` are comments and are left out. `owl.ParseQueries` reads the
same from a string.

## Queries as functions

`owlgen` reads that file and writes a Go function for every query in it,
with what the query takes and what it gives as Go types:

```bash
go run github.com/TimiBolu/owl/drivers/go/cmd/owlgen -queries queries.oql -out shopdb/queries.go
```

It asks an Owl server that holds the schema (`-url` and `-token`, or
`OWL_URL` and `OWL_TOKEN`) what each query takes and gives. For the file
above it writes:

```go
type OpenOrdersParams struct {
	Who string
}

type OpenOrdersRow struct {
	ID       string    `json:"id"`
	Customer string    `json:"customer"`
	Items    []struct {
		Sku string `json:"sku"`
		Qty int64  `json:"qty"`
	} `json:"items"`
	Note   *string   `json:"note"`
	Placed time.Time `json:"placed"`
	Stock  int64     `json:"stock"`
	Total  float64   `json:"total"`
}

// Orders of one customer, largest first.
func OpenOrders(ctx context.Context, db owl.Querier, p OpenOrdersParams) ([]OpenOrdersRow, error)

func OrderCount(ctx context.Context, db owl.Querier) (OrderCountRow, error)
```

```go
orders, err := shopdb.OpenOrders(ctx, db, shopdb.OpenOrdersParams{Who: "c1"})
for _, order := range orders {
	fmt.Println(order.ID, order.Total, order.Placed.Year())
}
```

- **The queries stay in OQL**, in the one file every language reads.
  Nothing here builds a query, and there are no models: the schema is the
  database's.
- **A mistake is found when the code is made.** A query the schema does
  not accept stops `owlgen`, with the server's words: `open_orders:
  'orders' has no field or relationship 'totl'. Did you mean 'total'?`. A
  parameter left out or misspelt in Go does not compile.
- **`db` is the client or a transaction.** Each function takes an
  `owl.Querier`, which a `*owl.Client` and a `*owl.Tx` both are.
- **One row or many.** A query that gives one row at most (it ends in
  `first()` or `count()`, inserts or upserts one row, or asks by `id`)
  returns the row, and `owl.ErrNoRow` when there is none.
- **The row's type can be yours.** Beside each function is one named
  with `As`, which takes the same parameters and decodes each row as the
  type you name: `OpenOrdersAs[json.RawMessage](ctx, db, p)` gives the
  rows as the server wrote them, to pass on unchanged.
- **A query that reads is sent as one.** The server says which queries
  write. The others carry no idempotency key and are sent once.
- **Types.** `String` is `string`, `Integer` `int64`, `Float` `float64`,
  `Boolean` `bool`, `DateTime` `time.Time`, a reference the `string` id it
  points at, `List(T)` a slice, `Optional(T)` a pointer, a vector
  `[]float32`. An object is a struct, to any depth: a select inside a
  select, `List({ id: String, name: String })`, is a slice of structs, an
  object can hold lists and other objects, and an optional object is a
  pointer to its struct. A type the server cannot tell is
  `json.RawMessage` in a row and `any` in a parameter, and a query whose
  rows it cannot tell returns them as `[]json.RawMessage`.
- **Field names.** A field is named in Go by its words: `notebook_id` is
  `NotebookID`, `first name` is `FirstName`. Two fields of one object
  that come out the same are told apart by a number, `FirstName` and
  `FirstName2`, and each is still read under the name the server gives
  it. An object with a field name a `json` tag cannot hold, such as one
  with a quote or a comma in it, is not taken apart: it is
  `json.RawMessage`.

The file also has `Queries()`, which gives the queries themselves: the
name and text of each, in the order of the queries file. A program that
lists or shows its queries reads them there, and has no need of the file
when it runs:

```go
for _, query := range shopdb.Queries() {
	fmt.Println(query.Name, len(query.Text))
}
```

Each is a `shopdb.Query`, with `Name` and `Text`. The slice is yours to
sort or change; the functions do not read it.

**Every name is one thing.** `owlgen` stops with exit status 1, and
writes no file, when:

- a name is given twice in the queries file (the lines are named);
- two queries would have the same Go name. A query `order_get` has five:
  `OrderGet`, `OrderGetAs`, `OrderGetParams`, `OrderGetRow` and
  `orderGetQuery`, the constant that holds its text. So `order_get` and
  `order-get` clash, and so do `order` and `order_row`. All five count
  whether or not the query takes parameters or has typed rows;
- a query would have a name the file keeps for itself: `Verify`,
  `Queries` or `Query`.

The message names both queries and the name they would share:
`the queries order_get (line 1) and order.get (line 4) would both have
the Go name OrderGet, the first for its function and the second for its
function: give one of them another name`. A file from an earlier run is
left as it was.

The file also has `Verify(ctx, db)`. Call it when the program starts: it
asks the server about every query again and says which ones the schema no
longer accepts, or now takes or gives something else. Then the schema has
moved on and the file is to be made again.

`owl.Many[T]` and `owl.One[T]` are what the functions are written with,
and do the same for a statement you hold yourself.

## Checking, the catalogue, backups and health

```go
checked, err := db.Check(ctx, `orders.where { .totl > 1 }`)
// checked.OK is false and checked.Problem says why, with a suggestion.
// For a statement that would be accepted: Collection, Writes, Parameters.

catalogue, err := db.Catalogue(ctx) // the schema as JSON; "text" holds it as OQL
backup, err := db.Backup(ctx)       // Name, CommittedLSN, Files, Bytes
health, err := db.Health(ctx)       // Status, Version; Ping only says yes or no
```

`Check` runs nothing. A statement that would be refused is an answer, not
an error. `Catalogue` and `Checked.Raw` are the server's JSON unchanged.

## Writes that must not be lost

One statement is atomic by itself, so most updates need no transaction:

```go
// Takes one from stock only if there is one. len(rows) says whether it did.
rows, err := db.Query(ctx,
    `orders.where { .id == $id && .stock > 0 }.update { stock: .stock - 1 }`,
    owl.Params{"id": "o1"})
```

To make several statements one step, hand the work to `Transaction`. It
commits what the function did, rolls back if the function returns an error,
and runs the function again if another commit got there first:

```go
err := db.Transaction(ctx, func(tx *owl.Tx) error {
    var accounts []Account
    if err := tx.QueryInto(ctx, &accounts, `accounts.where { .id == $a || .id == $b }.sort { .id.asc }`, owl.Params{"a": from, "b": to}); err != nil {
        return err
    }
    if _, err := tx.Query(ctx, `accounts.where { .id == $id }.update { balance: $v }`, owl.Params{"id": from, "v": accounts[0].Balance - amount}); err != nil {
        return err
    }
    _, err := tx.Query(ctx, `accounts.where { .id == $id }.update { balance: $v }`, owl.Params{"id": to, "v": accounts[1].Balance + amount})
    return err
})
```

Because the function may run more than once, it must read what it needs
afresh each time and must not send an email or charge a card inside it.

`Begin`, `Commit` and `Rollback` are there for when you need to hold the
transaction yourself. `owl.IsConflict(err)` tells a lost commit from any
other failure.

## Writes that are sent again

A request can be cut off after the server has made the write and before
the answer arrives. So that sending it again is safe, a statement or insert
outside a transaction, and a commit, goes with an `Idempotency-Key` header
that the driver makes anew for each call. The server makes a write with a
key once and gives the first answer again.

When such a request gets no answer (connection refused, reset or closed
early, or the HTTP client's timeout) the driver sends it again with the
same key, up to 2 more times, after pauses of about 50 and 200
milliseconds. An answer from the server, whatever its status, is never sent
again, and nothing is once the context is done.

```go
db := owl.New(address, owl.WithWriteRetries(0)) // off; any other number sets how many
```

A query marked `owl.ReadOnly()` is sent once, with no key. The server does
not keep the answer to a read, so sending again one that ran into the
client's timeout would only run it again. A query without the mark keeps
the key and the resend, since the driver cannot tell whether it writes.

Statements inside a transaction, `Script` and the rest are sent once, as
before. If a commit got no answer and the server then says it was never
made, `Transaction` runs the function again, as it does on a conflict. A
`Commit` you call yourself returns that as `no_such_transaction`: nothing
was applied, so run the work again in a new transaction.

## Reading your own write from a replica

Every answer to a statement or insert outside a transaction, and to a
commit, carries the number of the database's last commit. The client keeps
the highest it has seen: `db.LastLSN()`, 0 before any. A write's own commit
is that one or an earlier one. Answers inside a transaction carry none.

A read-only replica may be a little behind the writer. `owl.MinLSN(n)` has
a server answer a query only if it has reached commit `n`:

```go
writer := owl.New(writerAddress, owl.WithToken(token))
replica := owl.New(replicaAddress, owl.WithToken(token))

_, err := writer.Insert(ctx, "orders", []Order{{ID: "o2", Customer: "c1"}})

rows, err := replica.Query(ctx, `orders.where { .id == "o2" }`, nil,
    owl.ReadOnly(), owl.MinLSN(writer.LastLSN()))
if owl.IsStale(err) {
    // The replica is not there yet: ask again shortly, or ask the writer.
}
```

A server that has not reached the commit refuses with `stale_replica`
(503), and `owl.IsStale(err)` says so. Nothing was run, and the driver does
not ask again by itself.

## A named database, and following the writer

A server can hold many databases. `owl.WithDatabase` names the one the
client talks to, and every request then goes to `/v1/db/{name}/...`.
Without it the client talks to the server's own database.

```go
db := owl.New(address, owl.WithToken(token), owl.WithDatabase("shop"))

databases, err := db.Databases(ctx)           // Name and Open, in order of name
created, err := db.CreateDatabase(ctx, "eu")  // false if it was there already
err = db.DeleteDatabase(ctx, "eu")            // and everything in it
```

These three ask the server itself, whatever database the client was made
with. The server refuses a delete with `in_use` while a request or an open
transaction is using the database.

A database kept in an object store has one writer, and a standby takes its
place when it stops. Give the client the other servers and it goes to the
new writer by itself:

```go
db := owl.New(writerAddress, owl.WithToken(token),
    owl.WithServers(standbyAddress, readerAddress))

moved := db.FindWriter(ctx) // ask now; true if the client went elsewhere
db.Address()                // the server the client talks to now
```

`FindWriter` asks the server the client talks to, then each of the others,
who the writer is. The first that names a writer at another address is
believed, and every later request goes there.

The client does the same without being asked in two cases:

- Its server refuses a request with `lease_lapsed` (503): it was the writer
  and no longer is. Nothing was done, so the request is sent once more to
  the new writer, under the same key. A statement in a transaction, a
  commit and a rollback are not: a transaction lives on the server that
  opened it, and the refusal is returned.
- Its server does not answer, after the tries `WithWriteRetries` allows.
  Only the other servers are asked. A request that is safe to send again
  is then sent to the new writer. One that writes nothing is: `Catalogue`,
  `Check`, and a query marked `owl.ReadOnly()` or `owl.Reads()` outside a
  transaction. So is a write with a key: a statement or insert outside a
  transaction, and a commit. The key is kept in the same commit as the
  write, so the new writer has it if it has the write, and makes the write
  once either way. Opening a transaction is sent again too, since it
  writes nothing. A script, a backup and a statement in a transaction
  have no key and may have been run. They are not sent again:
  the caller gets the error for which `owl.IsUnreachable` holds, and the
  next request goes to the new writer.

`owl.WithFollowWriter(false)` turns both off. `FindWriter` still works.

## Failures

Every failure is an `*owl.Error`:

| Field | Holds |
| --- | --- |
| `Status` | The HTTP status. 0 when the server did not answer. |
| `Code` | `conflict`, `rejected`, `parse_error`, `invalid_request`, `read_only`, `over_budget`, `no_such_transaction`, `stale_replica`, `lease_lapsed`, `unauthorized`, `not_found`, `backups_disabled`, `internal`, or `owl_unreachable`. |
| `Message` | The server's words. |
| `Problem` | For a refused statement, the server's `problem` as JSON: where the mistake is, which names exist, a suggestion. Otherwise nil. |

```go
var failure *owl.Error
if errors.As(err, &failure) { ... }
```

A refused write says what kind of refusal it is, so nothing has to read
the message:

| | The write was refused because |
| --- | --- |
| `owl.IsNotUnique(err)` | a value that must be unique is already there |
| `owl.IsMissingReference(err)` | it refers to a row that is not there |
| `owl.IsStillReferenced(err)` | it would delete a row others refer to |
| `owl.IsCheckFailed(err)` | a schema's `check` does not hold |

`owl.ProblemCode(err)` gives the code itself, for the ones not listed.

`owl.IsConflict(err)` is a commit that lost to another one. Nothing was
applied; `Transaction` has already tried again the configured number of
times.

`owl.IsUnreachable(err)` is a server that did not answer: nothing
listening, a dropped connection, a timeout, after the tries described
above. Whether the request was applied is then not known. A context that was cancelled or ran out is returned as
the context's own error, not as this.

## Testing

The tests start a real server. Build it first:

```bash
cargo build -p owl-server
```

or point `OWL_SERVER_BIN` at an owl-server binary. Without either, the tests
that need a server are skipped.

```bash
go test ./...
```
