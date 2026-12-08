# owl-server

Owl as a network service. One process owns the database file and answers
JSON over HTTP, so programs in any language can use it.

```bash
cargo run --release -p owl-server -- --data shop.owl --listen 127.0.0.1:7878 --token "$OWL_TOKEN"
```

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--data` | `OWL_DATA` | `owl.db` | The database file, created if absent |
| `--listen` | `OWL_LISTEN` | `127.0.0.1:7878` | Address to serve on |
| `--token` | `OWL_TOKEN` | none | Bearer token every request but the health check must carry |
| `--max-gib` | | 64 | The most the database may grow to |
| `--transaction-idle-seconds` | | 60 | Roll back a transaction left untouched this long |
| `--idempotency-hours` | | 24 | Keep the answer to a write sent with an `Idempotency-Key` this long |
| `--query-ms`, `--query-rows` | | none | Stop any statement that runs longer or holds more rows at once |
| `--assistant-ms`, `--assistant-rows` | | 5000, 100000 | The same for statements sent through `/mcp` |
| `--decoded-documents` | `OWL_DECODED_DOCUMENTS` | none | Hold at most this many documents decoded in memory. The rest are decoded when read, from records read back from the checkpoint files, and a writer waits for overdue checkpoints so that memory stays bounded while loading |
| `--backup-dir` | `OWL_BACKUP_DIR` | none | Where `POST /v1/backups` writes backups |
| `--restore-from` | | none | Restore this backup as `--data` before serving; `--data` must not exist |
| `--s3-bucket` and others | | none | Keep the database in an object store; see below |

The server refuses to listen on anything but loopback without a token. It
speaks plain HTTP: put it behind a TLS-terminating proxy to cross a network
you do not trust.

## Requests

| Request | Body | Answer |
|---|---|---|
| `GET /v1/health` | | `{"status": "ok", "version": ..}` |
| `POST /v1/query` | `{"query": "..", "params": {..}, "transaction": id}` | `{"rows": [..], "lsn": n}` |
| `POST /v1/insert` | `{"collection": "..", "documents": [..], "transaction": id}` | `{"inserted": n, "ids": [..], "lsn": n}` |
| `POST /v1/script` | `{"source": ".."}` | counts of what ran |
| `POST /v1/transactions` | `{}` | `{"transaction": id}` |
| `POST /v1/transactions/{id}/commit` | `{}` | `{"committed": true, "lsn": n}` |
| `POST /v1/transactions/{id}/rollback` | `{}` | `{"rolled_back": true}` |
| `POST /v1/backups` | `{}` | `{"name": .., "committed_lsn": n, "files": n, "bytes": n}` |
| `GET /v1/catalogue` | | what is in the database; see below |
| `GET /v1/writer` | | `{"writer": n, "address": "..", "lease_ms": n, ..}`: who writes a database kept in an object store |
| `POST /v1/check` | `{"query": ".."}` | `{"ok": true, ..}` or `{"ok": false, "problem": {..}}` |
| `POST /mcp` | one JSON-RPC message | the tools a language model uses; see below |

| `GET /v1/db` | | `{"databases": [{"name": .., "open": bool}]}`; see "More databases than one" |
| `PUT /v1/db/{name}` | | `{"name": .., "created": bool}` |
| `DELETE /v1/db/{name}` | | `{"name": .., "deleted": true}`; refused, `409 in_use`, while a request or an open transaction is using it |
| any of the above at `/v1/db/{name}/..` | the same | the same, of the database `name` |

`params` and `transaction` are optional.

- **Values go in `params`.** A query names them as `$name`. A parameter is
  never read as OQL, whatever text it holds.
- **JSON in.** A whole number is an integer, and becomes a float where the
  field is a `Float`. Text becomes a timestamp or a reference where the
  schema says the field is one, as in OQL: a reference is written as the id
  it points at.
- **JSON out.** A timestamp is RFC 3339 text and a reference is the id of
  its target.
- **`/v1/script`** runs schema declarations, functions and statements in
  order. It is how a schema is created or changed.
- **`lsn`** is the number of the database's last commit when the answer
  was given. A write's own commit is that one or an earlier one. An answer
  inside a transaction has none: nothing is committed until the commit,
  whose answer carries it.
- **A write can be sent again.** With an `Idempotency-Key` header it is
  made once however many times it arrives; see
  [Sending a write again](#sending-a-write-again).

## For a program that writes queries

A person reads a schema file and an error message. A program that writes
OQL, a language model above all, needs the same things as data.

**The catalogue.** `GET /v1/catalogue` gives every collection with its
fields and their types, which field refers to which collection, the name
each relationship is followed by from the other end, its indexes and its
row count, and the functions defined in the database. `"text"` in the
answer is the same as a schema, short enough to put in a prompt:

```text
schema people {  // 300 rows
  id: String
  manager: Optional(Ref(people))
  name: String
  // .reports: the people whose .manager is this row
  // index, ordered: level
}
```

It reads schemas, index definitions and counts, and no rows.

**The check.** `POST /v1/check` says whether a statement would be
accepted, and runs nothing: nothing is read and nothing is written, so it
costs the same on any amount of data. A statement that passes comes back
with whether it would write and which `$name` parameters it needs:

```json
{ "ok": true, "collection": "people", "writes": false, "one": false,
  "parameters": ["least"],
  "takes": [{ "name": "least", "type": "Integer" }],
  "gives": [{ "name": "id", "type": "String" }, { "name": "boss", "type": "Optional(String)" },
            { "name": "team", "type": "Integer" }] }
```

- **`takes`** is each parameter with the type the statement uses it as:
  that of the field it is stored in or compared with. One compared with
  `null`, or the first choice of a `coalesce`, is `Optional`.
- **`gives`** is the fields of each row, in order: what its `select`
  names, or the whole row of its collection. Rows are followed through a
  grouping (its keys, and what is counted or added up), a walk (`_depth`),
  a search for the nearest (`_score`), a scoped block's names, and a
  `select` inside a `select`, which is a list of objects. It is `null`
  only where there is no `select` to name the rows after a step that
  changes them, as after a bare grouping.
- **`one`** is whether it gives one row at most: it ends in `first()` or
  `count()`, inserts or upserts one row, or asks for a row by its `id`.
- A type is written as a schema writes it. One that cannot be told is
  `Any`. A function kept in the database gives what its body gives for
  what it is called with. What is said is read off the names and the
  schema and is never a guess: on the notes app's forty queries, run on
  its seeded notes, every value that came back was of the type said, and
  3 fields of 151 are `Any`.
- A statement that stores a value in a field the schema does not have is
  refused, as one that reads a name that is not there is.

This is what a driver's generator reads to write a typed function for
each query in a file of named queries. Every driver has one: see "Queries
as functions" in the README of each of [`drivers/`](../../drivers).

One that does not pass comes back with a problem:

```json
{ "ok": false, "problem": {
  "code": "unknown_name",
  "message": "'people' has no field or relationship 'levle'. Did you mean 'level'?",
  "suggestion": "level",
  "names": { "people": ["id", "level", "manager", "name", "reports"] } } }
```

| Code | The statement |
|---|---|
| `parse_error` | is not OQL; `line` and `column` say where |
| `unknown_collection` | names a collection that is not there |
| `unknown_name` | reads a field or relationship that is not there |
| `unknown_function` | calls a function that is not defined |
| `type_mismatch` | compares kinds that could never be equal, or gives a field a value of the wrong kind |
| `read_only` | would write, where only reads are taken |
| `over_budget` | was stopped at its budget |
| `still_referenced` | would delete a row that others refer to |
| `missing_reference` | refers to a row that is not there |
| `not_unique` | repeats a value that must be unique |
| `check_failed` | breaks a `check` rule of the schema |
| `rejected` | was refused for another reason; see the message |

These are the checks every statement gets before it runs, so the check
refuses nothing that would have run. A statement that passes can still
fail on a value: a division by zero, a constraint, a budget.

A statement that fails at `/v1/query` keeps the `code` it always had and
now carries the same `problem` beside it, under `error`.

**Reads that cannot write, and a budget.** `/v1/query` takes three more
fields:

| Field | Does |
|---|---|
| `"read_only": true` | Refuses a statement that would write, with `403` and `read_only`. Sent outside a transaction, the statement is also run in one that is rolled back, so nothing it calls can write either |
| `"max_ms": n` | Stops the statement once it has run that long |
| `"max_rows": n` | Stops the statement once it holds more rows than that at one time |

A statement stopped at its budget fails with `over_budget` and has written
nothing. `--query-ms` and `--query-rows` set a budget for every statement;
a request can ask for less and never for more. The budget bounds the work
that grows faster than the data: the rows a block's captures make and the
queries nested in a row. One read of a collection is not interrupted part
way.

### Tools for a language model

`POST /mcp` speaks the Model Context Protocol, so an assistant that takes
MCP servers can use the database directly. It is the protocol's HTTP
transport answered with plain JSON: one message in, one out, nothing kept
between them. It carries the same bearer token as every other request.

```bash
claude mcp add --transport http owl http://127.0.0.1:7878/mcp --header "Authorization: Bearer $OWL_TOKEN"
```

| Tool | Does |
|---|---|
| `language` | OQL on one page, `docs/OQL_CARD.md`: every example on it is run by the test suite |
| `describe` | The catalogue as text |
| `check` | The check |
| `explain` | How a query would run |
| `query` | Runs a query that reads; at most 100 rows come back unless `limit` asks for more, up to 1000 |

Nothing sent to `/mcp` can change the database: every statement is run
read-only, as above. Every statement is held to a budget of five seconds
and 100,000 rows, which `--assistant-ms` and `--assistant-rows` change. A
refusal comes back to the model as the problem above, so it can correct
the query itself.

A request to `/mcp` that names an `Origin` other than this machine is
refused, so a page in a browser cannot reach a server on loopback.

## Transactions

A statement sent without a transaction is its own commit and is atomic by
itself: `update { stock: .stock - 1 }` from two clients takes two off, and
`where { .version == 3 }.update { .. }` is a compare-and-set.

A transaction makes several statements one step. What it writes is seen
only by statements sent with its id until it commits. Its reads see what is
committed at the time of each read, plus its own writes.

A commit answered `409` with the code `conflict` applied nothing: another
commit changed a document this transaction wrote after it began. The
transaction is over, and the client runs it again from the start. Only
documents a transaction wrote are checked, not ones it only read.

An answer is given only from what is safe. A commit can be read a moment
before it is on disk, so that commits made together share one sync. An
answer read in that moment is held until the sync is done, and with
`--replicate-wal` until the log is shipped: a client is never shown a row
that a restart would not have. When nothing is waiting to be synced, which
is nearly always, a read is not held at all.

## Sending a write again

A client that sent a write and heard no answer, because the connection
dropped or its own timeout ran out, cannot tell whether the write was made.
Sent with an `Idempotency-Key` header, the write can simply be sent again:
it is made once however many times it arrives.

```
POST /v1/query
Idempotency-Key: 7c1e0d1c5b0a4f6e9d2a8f4b3c6e1a90

{"query": "orders.where { .id == $id }.update { stock: .stock - 1 }", "params": {"id": "o1"}}
```

The key is the client's to choose: 1 to 128 visible ASCII characters, new
for each write. A random one is enough.

- **Where it is taken.** `/v1/query` and `/v1/insert` sent without a
  transaction, and `/v1/transactions/{id}/commit`. A statement inside a
  transaction and `/v1/script` take no key and answer `400` to one: inside
  a transaction nothing is applied until the commit, so the commit is what
  carries the key.
- **What the server keeps.** The answer, in the same commit as the write.
  Either both are in the database or neither is, also when the server stops
  between the two, and the answer is there after a restart and in a
  backup. The same key again is given that answer, with the header
  `Idempotent-Replayed: true`, and the write is not made again. A second
  request that arrives while the first is being made waits for it.
- **What it does not keep.** A failure: a write that failed changed
  nothing, so it is made again and fails again or succeeds. And a read:
  with a key or without, it is run each time, so a client can send a key
  with every statement without knowing which of them write.
- **A commit sent again** is answered `{"committed": true}` if that commit
  was made, and `404 no_such_transaction` if it was not. Then nothing of
  the transaction was applied, and it is run again from the start.
- **One key, one request.** The same key with a different request is
  `422 key_reused`.
- **For how long.** A day, or `--idempotency-hours`. After that the key is
  forgotten, and sending it again would make the write again.

Each keyed write stores one small document more, in a collection of the
server's own that the catalogue does not list, until it is forgotten.
Forgetting looks at every answer kept, a chunk at a time, twenty-four
times in the time one is kept: hourly, by default. It holds only the ids
of the old ones and deletes them a few thousand to a commit. Thirty
thousand old answers took two seconds to forget on a laptop, in a debug
build.

The Go, Python, TypeScript and Rust drivers send a key with every write
made outside a transaction and with every commit, and send it again
themselves when the connection fails.

## Backup and restore

Start the server with `--backup-dir` and `POST /v1/backups` copies the
database, as of its last commit, into a new directory there. Commits wait
while the files are copied; reads do not. The server chooses the directory's
name, so a client cannot write anywhere else on its disk. A transaction that
has not committed is not in the backup.

A backup is a directory of the database's files and a manifest of their
sizes and checksums. Copy it wherever backups are kept.

To come back from one, start a server with `--restore-from <backup>` and a
`--data` path that does not exist. The backup is checked against its
manifest, copied, opened and audited before the server answers anything. A
backup that is damaged or incomplete is refused, and nothing is ever
restored over an existing database.

## More databases than one

Started with `--databases-dir`, a server keeps other databases beside the
one at `--data`: each a file `name.owl` in that directory.

```bash
owl-server --data main.owl --databases-dir dbs --token "$OWL_TOKEN" --database-token acme=only-acme
```

```bash
curl -X PUT -H "Authorization: Bearer $OWL_TOKEN" localhost:7878/v1/db/acme
```

```bash
curl -H "Authorization: Bearer only-acme" -d '{"query": "orders.count()"}' localhost:7878/v1/db/acme/query
```

`/v1/db/acme/query` is to `acme` what `/v1/query` is to the first
database, and so for `insert`, `script`, `transactions`, `backups`,
`catalogue`, `check`, `health`, `writer` and `mcp`. Every path that worked before works as it
did, against the database at `--data`.

| Flag | What it does |
|---|---|
| `--databases-dir` | Where the other databases are kept |
| `--database-idle-seconds` | Close one that no request has touched for this long; 300 by default |
| `--open-databases` | Keep at most this many open; 64 by default |
| `--database-requests` | Let each do at most this many requests at a time |
| `--database-memory-mib` | Let each hold at most this much in decoded rows |
| `--databases-memory-mib` | Let all of them together hold at most this much in decoded rows |
| `--database-token name=token` | A token that opens that database and no other; may be repeated |

- **Each is a database of its own.** It has its own file, its own log,
  its own writer and its own commits. A write to one never waits for a
  write to another, a transaction is one database's, and a query cannot
  name a collection of another. A backup is of one, under its name in
  `--backup-dir`.
- **Opened when asked for, closed when quiet.** The first request for a
  database opens it; a request that comes while it is being opened waits
  for that and is then served. One no request has touched for
  `--database-idle-seconds`, with no transaction open, is checkpointed
  and closed, and the next request opens it again. So a server can keep
  many more databases than it holds open: a closed one costs its file and
  nothing else.
- **Only so many open.** Past `--open-databases`, opening one closes the
  one left quiet longest. If every open one is in use the request is
  refused, `503 too_many_open`, and can be sent again.
- **What they share and what each is held to.** They share the process,
  its threads and the memory for packed columns, which has one limit for
  all. `--database-memory-mib` bounds the decoded rows of each, so the
  most the server holds for them is that times `--open-databases`.
  `--databases-memory-mib` bounds what they hold together: no one
  database is given more, and when the open ones hold more between them
  the one left quiet longest is closed, and then the next, until they do
  not. That is looked at as requests arrive, ten times a second at most,
  and a database in use is never closed for it, so the bound on each is
  hard and the bound on all is one the server returns to.
  `--database-requests` bounds how many requests one database is doing at
  once; one more is refused, `429 busy`, so that a busy database cannot
  take every thread from the others.
- **Tokens.** `--token` opens every database, and is what `GET /v1/db`,
  `PUT /v1/db/{name}` and `DELETE /v1/db/{name}` ask for. A `--database-token` opens its one
  database: not another, not the first, and not the list. A request
  without a token that would let it in is told `401` whether or not the
  database exists.
- **Names** are lower-case letters, digits, `-` and `_`, at most 64,
  beginning with a letter or a digit. A database is made only by `PUT`:
  asking for one that is not there is `404 no_such_database`.
- **Removing one.** `DELETE /v1/db/{name}` removes the database's files
  and, where it is kept in an object store, its objects, the pointer
  first. It is refused while a request is under way or a transaction is
  open. The name is then free for a new database.
- **In an object store.** When the database at `--data` is kept in an
  object store, so are these, in the same bucket, each under its own
  name: claimed when opened, published after its checkpoints, and with
  `--replicate-wal` its log shipped before a commit is acknowledged. The
  directory holds only what this machine needs to write them. `GET
  /v1/db` lists the ones in the bucket, with or without a file here. A
  database may not have the name of the file at `--data`, `409
  name_taken`, since objects are named by it.
- **Who writes them.** They have no lease of their own: the lease of the
  database at `--data` says which machine is the writer, and a writer
  that loses it stops. While its lease has run out it answers nothing
  for them either, `503 lease_lapsed`. A server started with
  `--take-over`, and a standby once it has taken over, takes each of
  these over when it is first asked for, with every commit that was
  shipped. A second writer that was not told to take over is refused the
  claim. `GET /v1/db/{name}/writer` answers as `GET /v1/writer` does:
  one server writes them all.
- **Who reads them.** A reader, and a standby while it stands by, serves
  each for reading from what was published: fetched when it is first
  asked for, with what was shipped since if `--replicate-wal` is given,
  and looked at again every `--refresh-seconds` while it is open. A write
  to one is refused, `403 read_only`, and so is making or removing one,
  `503 not_the_writer`. One its writer removed is closed at the next
  look. A database is published when it is made, so a reader has it
  before anything is written to it.

On a laptop, a debug build made a hundred databases and wrote a row to
each in 16 seconds with eight open at a time, held 21 MiB, and read every
one back.

## A database in an object store

A server can keep the database's large files, its checkpoint parts, in an
S3 bucket as well as on its own disk. Other servers can then serve the same
database for reading, with nothing but the bucket.

| Option | Environment | What it does |
|---|---|---|
| `--s3-bucket` | `OWL_S3_BUCKET` | Keep the parts in this bucket |
| `--s3-region` | `OWL_S3_REGION` | The bucket's region; `us-east-1` by default |
| `--s3-endpoint` | `OWL_S3_ENDPOINT` | Host and port of a server that speaks S3 and is not AWS |
| `--s3-insecure` | | Reach `--s3-endpoint` over plain HTTP |
| `--s3-prefix` | `OWL_S3_PREFIX` | What every key begins with in the bucket |
| `--objects-dir` | `OWL_OBJECTS_DIR` | Use a directory as the object store, one file an object |
| `--read-only` | | Serve what was last published; take no writes |
| `--take-over` | | Become the writer, starting from what was last published |
| `--object-cache-mib` | | Most the local cache of parts may hold; 256 by default |
| `--checkpoint-seconds` | `OWL_CHECKPOINT_SECONDS` | Checkpoint this often when something has been written |
| `--refresh-seconds` | `OWL_REFRESH_SECONDS` | With `--read-only` or `--standby`: look this often for a newer publication, of the database and of each other one that is open |
| `--replicate-wal` | `OWL_REPLICATE_WAL` | Ship the log to the object store before a commit is acknowledged; see below |
| `--lease-seconds` | `OWL_LEASE_SECONDS` | On a writer: keep a lease this long. On a standby: the least silence before it takes over |
| `--advertise` | `OWL_ADVERTISE` | The address clients reach this server at, given out by `GET /v1/writer` |
| `--standby` | | Serve as `--read-only` does, and take over when the writer goes silent; see below |

The access key and secret are read from `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY`.

**One server writes.** Started with a bucket and neither `--read-only` nor
`--take-over`, a server claims the database. It publishes once when it
first claims it, so that a reader or a standby can be started beside it
at once, and then after every checkpoint, which is when readers can see
what it has written. A second
server started the same way against the same bucket is refused.

Left alone, a server checkpoints by size: at about 16 MB of log or 10,000
commits. Give the writer `--checkpoint-seconds` to checkpoint on a timer
as well, whenever something has been written. That is what bounds how far
behind readers can be.

**Any number read.** A server started with `--read-only` fetches the last
publication and serves it. It refuses writes with `403` and the code
`read_only`. With `--refresh-seconds` it looks that often for a newer
publication and serves it when there is one, without restarting; without
it, it shows the database as published when the server started.

A reader keeps its copies of publications in `<data>.copies`, each in a
directory of its own, and removes one once two newer ones have been
fetched. A request under way when a newer one is swapped in finishes
against the copy it began with.
The parts it has read from the bucket are cached in one place for all of
them, so a newer publication reads again only what is new. The cache is
kept when the server stops: started again, a reader has what it had
fetched, and each block is checked against a sum of its bytes the first
time it is read, so one a crash cut short is fetched again. Blocks that
are wanted together are asked for together, up to eight megabytes to a
request and eight requests at once, and a part read in order is fetched a
few blocks ahead. A request the bucket refuses or does not answer is sent
again after a wait that doubles each time.

A look that finds nothing new costs one request to the bucket: the reader
asks for the pointer only if it has changed. With `--replicate-wal` it
costs two, the pointer and a listing of the shipped log, and each new
piece of log is one more.

With both timers, a reader is behind the writer by at most about the two
intervals added together, plus the time to publish and fetch.

**Taking over.** If the writer is gone, start another with `--take-over`.
It begins from the last publication, so whatever the old writer committed
after its last checkpoint is not carried over. If the old writer is still
running it keeps answering from its own disk, but it can no longer publish
and cannot be started again as the writer.

**Taking over without being told.** Start the writer with
`--lease-seconds` and one or more others with `--standby`, all with
`--replicate-wal`.

```bash
owl-server --data a/shop.owl --s3-bucket shop --replicate-wal --lease-seconds 10 --advertise http://a:7878
```

```bash
owl-server --data b/shop.owl --s3-bucket shop --replicate-wal --lease-seconds 10 --advertise http://b:7878 --standby
```

- The writer says it is alive by changing the database's pointer in the
  object store three times in each lease. Nothing else is needed between
  the servers: they never speak to each other, and there is no third one
  to run.
- A standby serves reads from what was published. It asks the object
  store whether the pointer has moved, and times how long it has not by
  its own clock, so the clocks of two machines are never compared. Once
  the pointer has been still for twice the writer's lease, it takes over
  as `--take-over` does and is the writer from then on, with a lease of
  its own. With several standbys the first to change the pointer is the
  writer and the rest go on standing by.
- A writer that has not renewed within its lease answers nothing, `503
  lease_lapsed`, until a renewal is taken: by then a standby may be about
  to replace it. So the old writer has stopped answering before the new
  one starts, by a whole lease. A writer that finds another has the
  database exits, to be started again as a standby.
- `GET /v1/writer` on any server of the database, a reader or one whose
  lease has run out included, reads the pointer and says where the
  writer is. A client that is refused asks it and goes there.
- With a lease of ten seconds a dead writer is replaced in twenty to
  about twenty-five. A shorter lease is a quicker take-over and more
  requests to the object store: three a lease from the writer, and the
  same number of cheap ones from each standby.
- Without `--replicate-wal` a take-over begins from the last publication
  and loses what was committed after it, as below.

**Shipping the log.** With `--replicate-wal` the writer also puts each
commit's part of the log in the object store, and acknowledges the commit
only once it is there. Two things follow.

- A writer that takes over begins from the last publication and then
  applies the shipped log, so every commit the old writer acknowledged is
  carried over, published or not. This holds whether or not the new writer
  is itself started with the flag.
- A reader started with the flag applies the shipped log each time it
  looks, so it follows the writer commit by commit between publications.

The price is that every commit waits for one request to the object store:
one for each commit, or for each group of commits made at once.

That one request is also how a writer that has been replaced finds out
before it acknowledges. A piece of log is named for the commit it begins
at, so the name of a writer's next piece is known before it is written,
and a piece is put only if nothing is under its name. A writer that takes
over reads the log and then puts an empty object under the name of the
old writer's next piece. Whichever is first is the one there: the old
writer shipped the piece, and the new one reads it and closes the log
after it, or the old writer is refused and acknowledges nothing. The
empty object stays, one for each take-over. Only the first piece a writer
ships, its log as it found it, is followed by a look at the pointer.

Against Cloudflare R2 from a laptop a long way from it, in a debug build,
one insert at a time: a single request to the bucket took about 235 ms,
and a commit about 300 ms, 270 to 580 over twenty. Before a commit was
one request it was two and took about 1.2 s there with a checkpoint every
two seconds. A standby with a six-second lease took a write 20 seconds
after the writer was killed, with every acknowledged row.

Measured on a laptop, in a debug build, one update at a time:

| Object store | Without the flag | With it |
|---|---|---|
| MinIO on the same machine | 6 to 8 ms | about 9 ms |
| A directory (`--objects-dir`) | 5 ms | about 15 ms |

A directory costs more than MinIO because each put to it is synced to
disk twice, the file and then its directory. With eight clients writing at once the server made 420 to 500
updates a second with the flag and 510 to 530 without, since commits made
together are shipped together: 400 such commits went in about a hundred
pieces. A bucket across a network adds its round trip twice to every
commit or group, and that has not been measured.

A writer that has been replaced may still put a piece of its log before it
finds out; the new writer records in the pointer where it began, and
nothing a replaced writer put after that is ever applied. Shipped log that
a publication has covered is deleted when it is published.

`/v1/query` takes `"min_lsn": n`. A server that has not reached commit `n`
answers `503` with the code `stale_replica`. Every answer to a write
carries `"lsn"`, the commit number to ask for: a client that wrote to the
writer sends it as `min_lsn` to a reader, and is either given an answer
that holds its write or told to ask again.

```bash
owl-server --data /var/owl/shop.owl --s3-bucket my-bucket --s3-prefix shop/ --checkpoint-seconds 10
```

```bash
owl-server --data /var/owl-reader/shop.owl --s3-bucket my-bucket --s3-prefix shop/ --read-only --refresh-seconds 10 --listen 127.0.0.1:7879
```

Checked against MinIO. Not yet run against AWS itself.

## Failures

Every failure is `{"error": {"code": .., "message": ..}}`.

| Status | Code | Meaning |
|---|---|---|
| 400 | `parse_error` | The query or script is not valid OQL |
| 400 | `invalid_request` | A parameter is missing or a value cannot be held |
| 401 | `unauthorized` | The bearer token is missing or wrong |
| 404 | `no_such_transaction` | The transaction is not open: finished, expired or never begun |
| 409 | `conflict` | The commit lost to another; run the transaction again |
| 409 | `backups_disabled` | The server was started without `--backup-dir` |
| 422 | `key_reused` | The `Idempotency-Key` was used before, for a different request |
| 422 | `rejected` | Owl refused the statement: a type, a constraint, an unknown field |
| 404 | `no_such_database` | `/v1/db/{name}/..` names a database that has not been made |
| 409 | `in_use` | `DELETE /v1/db/{name}` while a request or an open transaction is using the database |
| 409 | `name_taken` | The name is the one the server's own database has in the object store |
| 503 | `not_the_writer` | This server is not the writer, and only the writer makes and removes the other databases |
| 429 | `busy` | The database is doing as many requests as `--database-requests` allows |
| 503 | `too_many_open` | As many databases are open as may be, and every one is in use |
| 503 | `stale_replica` | The server has not reached the `min_lsn` asked for |
| 503 | `lease_lapsed` | The writer could not renew its lease, or another server has taken the database; ask `GET /v1/writer` |
| 500 | `internal` | The storage engine failed |
