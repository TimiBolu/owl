# Owl driver for Python

A client for [owl-server](../../apps/owl-server). Standard library only,
Python 3.10 or later, with type hints.

```bash
pip install ./drivers/python
```

```python
from owl_client import Client

db = Client("http://127.0.0.1:7878", os.environ["OWL_TOKEN"])

# Declare the schema once.
db.script("""
    schema customers { id: String, name: String }
    schema orders { id: String, customer: Ref(customers), total: Float, stock: Integer = 0 }
""")

# Insert dicts. A reference is the id it points at. It returns the ids.
ids = db.insert("orders", [{"id": "o1", "customer": "c1", "total": 12.5}])

# Query for rows. Values go in parameters, and are never read as OQL.
rows = db.query(
    "orders.where { .customer == $who && .total >= $least }.select { id, who: .customer.name }",
    {"who": "c1", "least": 10},
)
```

A row is a `dict` with its fields in the order the query asked for them. A
whole number is an `int`, any other number a `float`, a timestamp RFC 3339
text, and a reference the id of the document it points at.

`query` takes these options: `read_only=True` refuses a statement that
would write, and `max_ms` and `max_rows` stop one that costs more.
`min_lsn` is under [Reading your own write from another server](#reading-your-own-write-from-another-server).

```python
rows = db.query(typed_by_a_person, read_only=True, max_ms=2000, max_rows=5000)
```

Also there: `check(text)` says whether a statement would be accepted
without running it, and what it takes and gives, `catalogue()` says what is in the database, `backup()`
takes a backup into the server's backup directory, and `health()` says the
server is up.

## One client, many threads

A `Client` is safe to share between threads, and one for the whole program
is the intended use. It keeps connections open and reuses them, one request
on a connection at a time, and opens more when more threads ask at once.
`Client(url, token, timeout=30.0, max_idle_connections=16)` sets how long to
wait on the server and how many open connections are kept between requests.
`close()` drops them; so does leaving a `with Client(...) as db:` block.

## Writes that must not be lost

One statement is atomic by itself, so most updates need no transaction:

```python
# Takes one from stock only if there is one. len(rows) says whether it did.
rows = db.query("orders.where { .id == $id && .stock > 0 }.update { stock: .stock - 1 }", {"id": "o1"})
```

To make several statements one step, hand the work to `transaction`. It
commits what the function did and returns what the function returned, rolls
back if the function raises, and runs the function again if another commit
got there first:

```python
def transfer(tx):
    a, b = tx.query("accounts.where { .id == $a || .id == $b }.sort { .id.asc }", {"a": source, "b": target})
    tx.query("accounts.where { .id == $id }.update { balance: $v }", {"id": source, "v": a["balance"] - amount})
    tx.query("accounts.where { .id == $id }.update { balance: $v }", {"id": target, "v": b["balance"] + amount})

db.transaction(transfer)
```

Because the function may run more than once, it must read what it needs
afresh each time and must not send an email or charge a card inside it. It
is run at most `transaction_attempts` times, three unless the client was
made with another number, and then the conflict is raised.

`begin()`, and the `commit()` and `rollback()` of what it returns, are there
for when you need to hold the transaction yourself.

## One database of many

A server started with `--databases-dir` holds more databases than one. A client made with `database` talks to that one: every request goes to `/v1/db/{name}/...`.

```python
db = Client("http://127.0.0.1:7878", token)
db.create_database("acme")          # True if it was made now
db.databases()                      # [{"name": "acme", "open": True}]

acme = Client("http://127.0.0.1:7878", token, database="acme")
acme.insert("orders", [{"id": "o1"}])

db.delete_database("acme")          # refused, "in_use", while something is using it
```

`databases`, `create_database` and `delete_database` ask the server, whatever `database` the client was made with.

## Following the writer

A database kept in an object store has one writer, and a standby takes its place when it stops. Give the client the addresses of the other servers, and it finds the new writer by itself.

```python
db = Client("http://10.0.0.1:7878", token, servers=["http://10.0.0.2:7878"])
```

- **The server says it is no longer the writer** (`lease_lapsed`). Nothing was done. The client asks it and then the other servers who the writer is, moves there, and sends the request again. A statement in a transaction does not move: a transaction lives on the server that opened it.
- **The server does not answer.** The client asks the other servers. If one names a new writer the client moves there. A request that writes nothing is sent again, and so is a write with a key: the server keeps the key in the same commit as the write, so the new writer has the key if it has the write, and makes the write once either way. Opening a transaction is sent again too, since it writes nothing. A script has no key, so its failure is raised and the next request goes to the new writer.

`db.url` is where the client talks now. `db.find_writer()` asks and moves when called, and `follow_writer=False` stops the client doing so by itself.

## Failures

A failure reported by the server is an `OwlError`, with the server's answer
unchanged: the HTTP `status`, a `code` (`conflict`, `rejected`,
`parse_error`, `invalid_request`, `read_only`, `over_budget`,
`no_such_transaction`, `stale_replica`, `unauthorized`, `not_found`,
`internal`), a `message` and, for a statement's failure, the `problem`: the
same failure as data, with where it is and which names do exist.
`error.is_conflict` tells a lost commit from any other failure, and
`error.is_stale` a server that has not yet reached the commit asked for.

What Owl refused a statement for is told by kind, without reading the
message:

| | The write was refused because |
| --- | --- |
| `error.is_not_unique` | a value that must be unique is already there |
| `error.is_missing_reference` | it refers to a row that is not there |
| `error.is_still_referenced` | it would delete a row others refer to |
| `error.is_check_failed` | a schema's `check` does not hold |

`error.problem_code` gives the code itself, for the ones not listed
(`type_mismatch`, `unknown_name` and the rest), and is `""` when the
failure has no `problem`. What `insert` is refused for is told the same
way as a statement run with `query`.

When the server cannot be reached, or does not answer in time, the error is
an `OwlUnreachable`: an `OwlError` with the code `owl_unreachable` and the
status 0. Catch it before `OwlError` to treat it differently.

A connection the server has closed is noticed before it is used again. If
one fails all the same in the middle of a request, a read sent with GET is
asked once more.

## Writes are sent again safely

When a connection fails or times out after a write was sent, the client
cannot tell whether the write was carried out. So `query` and `insert`
outside a transaction, and every commit, carry an `Idempotency-Key` header
with a new random key for each call. If no answer comes back, the same
request is sent again with the same key, after 50 ms and then 200 ms, and
the server carries the write out once however many times it arrives. If
there is still no answer, the failure is raised as `OwlUnreachable`.

A `query` marked `read_only=True` carries no key and is sent once. The
server does not keep the answers to reads, so sending one again after the
client's timeout would only run it again. So does one marked `reads=True`,
which says the same to the client alone. A query marked neither way keeps
the key and is sent again, because the client cannot tell whether it
writes.

An answer from the server is never sent for again, whatever its status.
Statements inside a transaction, `begin`, `rollback`, `script` and the
rest are sent once, as before.

`Client(url, token, write_retries=2)` sets how many more times a write is
sent. `write_retries=0` turns it off.

If a commit had to be sent again and the server answers
`no_such_transaction`, the commit was not made and nothing was applied.
`transaction` runs its function again, as it does on a conflict, and
counts it as an attempt. A `commit()` you call yourself raises that error,
and the remedy is to run the work again in a new transaction.

## Reading your own write from another server

Every answer to a `query` or `insert` outside a transaction, and to a
commit, comes with the number of the database's last commit. The client
keeps the highest it has seen in `last_lsn`, which is 0 before any. After a
write it is that write's commit or a later one.

`query(..., min_lsn=n)` asks for an answer no older than commit `n`. A
server that has not reached it runs nothing and answers with an `OwlError`
whose `is_stale` is true (code `stale_replica`, status 503). The client
does not ask again by itself: wait a little and ask again, or ask the
writer.

```python
writer = Client("http://writer:7878", token)
replica = Client("http://replica:7878", token)

writer.insert("orders", [{"id": "o2", "customer": "c1", "total": 40.0}])
try:
    rows = replica.query("orders.count()", read_only=True, min_lsn=writer.last_lsn)
except OwlError as error:
    if not error.is_stale:
        raise
    rows = writer.query("orders.count()", read_only=True)
```

## Named queries

Queries can be kept in a file by name, so that none is written in code:

```
-- name: orders_of
-- Lines that start with two dashes are comments.
orders.where { .customer == $who }

-- name: order_count
orders.count()
```

```python
from owl_client import load_queries

queries = load_queries("queries.oql")
rows = db.query(queries["orders_of"], {"who": "c1"})
queries.names  # ["orders_of", "order_count"], in the order of the file
```

A query starts at a line `-- name: <name>` and runs to the next such line.
Other lines that start with `--` are dropped, and each query is trimmed. An
unknown name raises `UnknownQuery`, which is a `KeyError`. A name given
twice in the file is a `ValueError`.

## Queries as functions

`owl_client.gen` reads that file and writes a Python function for every
query in it, with what the query takes and what it gives as types:

```bash
python -m owl_client.gen --queries queries.oql --out shopdb.py
```

It asks an Owl server that holds the schema (`--url` and `--token`, or
`OWL_URL` and `OWL_TOKEN`) what each query takes and gives. For the file
above it writes:

```python
class _OrdersOfRowRequired(TypedDict):
    id: str
    customer: str
    items: list[dict[str, Any]]
    placed: str
    stock: int
    total: float


class OrdersOfRow(_OrdersOfRowRequired, total=False):
    note: str | None


def orders_of(db: Querier, *, who: str) -> list[OrdersOfRow]:
    """Lines that start with two dashes are comments."""


def order_count(db: Querier) -> OrderCountRow: ...
```

```python
import shopdb

for order in shopdb.orders_of(db, who="c1"):
    print(order["id"], order["total"], order["placed"][:4])
```

- **The queries stay in OQL**, in the one file every language reads.
  Nothing here builds a query, and there are no models: the schema is the
  database's.
- **A mistake is found when the code is made.** A query the schema does
  not accept stops the generator with status 1 and the server's words:
  `orders_of: 'orders' has no field or relationship 'totl'`. No file is
  written. A parameter left out or misspelt in Python is a `TypeError`
  when the call is made, and a type checker finds it before.
- **Parameters are given by name**, the required ones first. An
  `Optional` one may be left out and is then null.
- **A row is the dict the server sent**, typed as a `TypedDict`. Nothing
  is converted, so a row can be passed on as it is.
- **`db` is the client or a transaction.** A `Querier` is either.
- **One row or many.** A query that gives one row at most (it ends in
  `first()` or `count()`, inserts or upserts one row, or asks by `id`)
  returns the row, and raises `NoRow`, a `LookupError`, when there is
  none.
- **A query that reads is sent as one.** The server says which queries
  write. The others are run with `reads=True`: they carry no idempotency
  key and are sent once. `query(..., reads=True)` does the same for a
  statement you know does not write. Unlike `read_only`, it asks nothing
  of the server.
- **Types.** `String` is `str`, `Integer` `int`, `Float` `float`,
  `Boolean` `bool`, `DateTime` the RFC 3339 text the driver returns, a
  reference the `str` id it points at, `List(T)` a `list[T]`, a vector
  `list[float]`, `Optional(T)` `T | None`, and an object a
  `dict[str, Any]`. A type the server cannot tell is `Any`, and a query
  whose rows it cannot tell returns them as `list[Row]`.
  An object's own fields are not typed, whatever is in it: the rows of a
  select inside a select, `List({ id: String, name: String })`, are a
  `list[dict[str, Any]]`, and an object that may not be there,
  `Optional({ ... })`, is a `dict[str, Any] | None`.
- **An optional field may be absent or null.** The server gives an
  optional field with no value as null, or leaves its key out of the row,
  so read one with `row.get("note")`. A row with such fields is written as
  two classes, the required keys and then the row with the optional ones
  added, which is how a `TypedDict` says so on Python 3.10. The file
  written needs nothing newer.

The file also has the queries themselves. `QUERIES` is a dict of every
query's text by its name, in the order of the queries file, so a program
that lists or shows its queries need not read `queries.oql` when it runs:

```python
for name, text in shopdb.QUERIES.items():
    print(name, text)
```

The text is what `load_queries` gives for the file, and what the functions
send. Read it and do not change it.

The file also has `verify(db)`. Call it when the program starts: it asks
the server about every query in `QUERIES` again and raises
`QueriesChanged`, naming the ones the schema no longer accepts, or that now
take or give something else. Then the schema has moved on and the file is
to be generated again.

### Names that clash

A query's name is written as it is where Python allows: `note-get` is the
function `note_get`, its row is `NoteGetRow`, and its text is kept in
`_NOTE_GET`. A word Python keeps for itself gets an underscore, so `class`
is the function `class_`. Nothing else is renamed. The generator stops
with status 1, says why and writes no file when:

- a name is given twice in the queries file:
  `queries.oql: the query order_get is named twice`;
- two queries would be written under the same Python name, a function, a
  row class or the constant for the text:
  `queries.oql: the queries order_get and order-get would both be written
  as the function order_get: give one of them another name`. So do
  `note_get` and `noteGet`, which would both have the row `NoteGetRow`;
- a query would take a name the file has for itself: `verify`, `QUERIES`,
  `_signatures`, or one it imports, which are `Any`, `TypedDict`, `Client`,
  `Querier`, `Row`, `many`, `one` and `verify_queries`:
  `queries.oql: the query verify would be written as the function verify,
  which is the function that checks the queries in every written module:
  give the query another name`.

The row classes count whether or not the server can tell a query's rows,
so a clash does not come and go with the schema. The remedy is always to
rename a query in the queries file. The generators for the other languages
keep the same rule.

`many` and `one` are what the functions are written with, and do the same
for a statement you hold yourself. `signature(db.check(text))` is the line
`verify` compares: `takes(who:Ref(customers)) gives(id:String) one writes`.

## Testing

The tests start a real server. Build it first, or name one with
`OWL_SERVER_BIN`:

```bash
cargo build -p owl-server
```

```bash
cd drivers/python && python3 -m unittest discover -t . -s tests
```
