# Storefront

A commerce workload for Owl, checked and timed against SQLite.

It exists to answer two questions with evidence: does Owl return the right
answers to realistic queries, and how fast is it compared with a mature
embedded engine given the same data, the same indexes and the same
durability?

## What is in it

| File | Purpose |
|---|---|
| `schema.oql` | The data model in OQL: seven collections, typed line items inside orders, constraints and indexes declared with the schema |
| `schema.sql` | The same model for SQLite. Every reference Owl indexes automatically has an explicit index here |
| `queries/*.oql`, `queries/*.sql` | Sixteen queries, each written in both languages |
| `src/data.rs` | A deterministic generator: the same order count always yields the same data |
| `src/engines.rs` | Loading and querying for each engine, and the result comparison |

## Running it

```bash
cargo run --release -p storefront -- check --orders 2000
```

loads both engines with identical data and requires all sixteen queries to
return the same rows. Numbers match within a relative tolerance of one part
in a million, because the engines add floats in different orders.

```bash
cargo run --release -p storefront -- bench --orders 10000,100000 --samples 3
```

times loading and each query. Each query runs once untimed, then `--samples`
times; the median is reported. `--output report.json` saves everything.

```bash
cargo run --release -p storefront -- time --orders 10000 'orders.count()'
```

times ad-hoc OQL against a loaded dataset.

## What the comparison holds equal

- **Data.** One generator feeds both engines.
- **Durability.** Owl syncs each batch before returning. SQLite runs in WAL
  mode with `synchronous=FULL` and one transaction per batch of the same 500
  rows.
- **Indexes.** The same secondary indexes on both sides, and an index for
  every relationship.
- **Statistics.** SQLite runs `ANALYZE` after loading.
- **Allocator.** Owl runs on mimalloc, as its server and `owl-admin` do.
  SQLite uses the system's C allocator.
- **Parsing.** Owl keeps parsed queries by their text, and SQLite keeps its
  prepared statements.
- **Disk.** The databases are made under `target/bench`, not in the system's
  temporary directory, which is often held in memory. `OWL_BENCH_DIR` names
  another place.
- **Result handling.** Both sides convert every row to JSON inside the timed
  region.
- **Loading.** Both sides are handed values, not text: SQLite through
  prepared statements, Owl through `QueryExecutor::insert_documents`, which
  applies the same typing, defaults, checks and constraints as
  `collection.insert [ .. ]` and commits each batch with one durable write.

## Against PostgreSQL

`check --postgres "host=... user=... dbname=..."` checks every query against a
PostgreSQL server as well. You run the server; its database must sort text by
bytes (made with the C collation), and the schema `owl_check_storefront` in it is
dropped and made again. A query PostgreSQL has to be asked differently has a
`name.pg.sql` beside its `name.sql`, listed in `POSTGRES_QUERIES`. For a throwaway server:

```bash
docker run -d --rm --name owl-pg-check -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_INITDB_ARGS=--locale=C -p 127.0.0.1:55432:5432 postgres:18
```

```bash
cargo run --release -p storefront -- check --postgres "host=127.0.0.1 port=55432 user=postgres dbname=postgres"
```

## Against MongoDB

`load --mongodb mongodb://127.0.0.1:57017` loads a MongoDB server beside the
others and sends it the same mix. You run the server; its database
`owl_check_storefront` is dropped and made again. It is modelled for MongoDB: an
order holds its line items and copies of the names it is shown with, so no read
joins anything, and the two lists are answered from their indexes. It is loaded
twice: as `MongoDB`, where a write is acknowledged once it is in the journal on
disk, and as `Mongo j:0`, where it is acknowledged from memory and the last
tenth of a second can be lost in a crash. Before anything is timed, the three
reads must answer as Owl does.

Run it natively: a virtual machine or a forwarded port is timed along with it.

## The load test

`load` also loads SQLite, in the load test's own process, with a connection a
client, writes queued and its memory statistics off, which otherwise have the
connections wait on one lock. SQLite and PostgreSQL get indexes that hold all the
two lists show. The mixes are reads only, one request in ten a write, writes
only, and orders placed and removed. A write changes an order's status; an order
is placed with two lines and only an order the test placed is removed. Before
any mix, one order is placed in every database, read back and removed. Beside throughput it reports the machine's processor time a request, which
is the client's with the server's, and the bytes and flushes the disks were sent
for each write. `--pause` rests before each cell, and the last column counts
the times the processor slowed itself for heat during it. `--mixes` and
`--servers` run only the mixes and servers named, as the table names them.

To see where Owl's commits spend their time during a run, set
`OWL_COMMIT_TRACE` to a file before starting it and give that file to
`tools/commit_trace/report.py` afterwards. The server the test starts writes its
running totals there; nothing is timed without the variable.

To keep a run's figures over time, with charts, give its outputs to
`tools/bench_history/history.py add --label "what changed" run1.out run2.out`,
which writes to `docs/benchmarks/`.

## Results

Run on 2026-12-26 on an 8-core Linux machine (i7-1185G7, 30 GiB), at 100,000
orders (247,048 rows in total). Times are medians of seven runs, in
milliseconds, on a database just loaded.

| Query | Owl | SQLite | Owl ÷ SQLite |
|---|---:|---:|---:|
| q01 one order with customer and items | 0.011 | 0.010 | 1.1× |
| q02 twenty most recent paid orders | 0.033 | 0.021 | 1.6× |
| q03 large orders from one country | 11.45 | 12.82 | 0.9× |
| q04 customers by lifetime spend | 19.32 | 132 | 0.1× |
| q05 three latest orders per gold customer | 0.412 | 1.12 | 0.4× |
| q06 orders and revenue by status | 11.01 | 90.02 | 0.1× |
| q07 paid revenue by month | 38.86 | 35.22 | 1.1× |
| q08 paid revenue by customer country | 18.33 | 77.15 | 0.2× |
| q09 best-selling products from line items | 65.85 | 1009 | 0.1× |
| q10 paid customers with no ticket | 4.11 | 9.84 | 0.4× |
| q11 orders above their customer's average | 341 | 1094 | 0.3× |
| q12 category tree with statistics | 0.352 | 0.651 | 0.5× |
| q13 customers per country | 2.26 | 3.02 | 0.7× |
| q14 countries buying in one month | 5.24 | 9.01 | 0.6× |
| q15 payments by method in a quarter | 3.16 | 13.65 | 0.2× |
| q16 best-reviewed products | 12.78 | 37.21 | 0.3× |

Loading took 5.5 s for Owl (44,837 rows/s, 63 MiB on disk) and 6.1 s for
SQLite (40,353 rows/s, 56 MiB); a second run took 6.9 s and 7.5 s.

Owl is faster than SQLite on thirteen queries. SQLite is faster on three: q01
(1.1×), q02 (1.6×) and q07 (1.1×). All sixteen return the same rows as SQLite.
These times do not show the first run after reopening a database, where q01 and
q02 are slower than later runs
([measurements](../../docs/NESTED_COLUMNS_DESIGN.md#results)).

## How far it scales on this machine

```bash
cargo run --release -p storefront -- memory --orders 100000
```

reports Owl's memory alone (its physical footprint) at each stage. A budget on decoded documents (`RustStore::with_decoded_budget`,
`owl-server --decoded-documents`, or the `OWL_DECODED_DOCUMENTS` environment
variable) bounds what is held:

- only that many rows are held decoded; the rest are decoded when read, and
  a scan decodes only the fields it filters on or returns;
- a row's encoded record is read back from the checkpoint files once they
  hold it, instead of being kept in memory;
- a writer that outruns the background checkpoints waits for them, so what
  has been written but not yet checkpointed stays near 16 MiB of log.

Every answer is the same: the test suites pass with a budget of zero, and so
does the check against SQLite.

The figures from here to the end of this section are older. They were
measured on a laptop with Apple Silicon, before rows with a list, an object or
a vector were stored in column segments, so sizes on disk and in memory have
changed since ([measurements](../../docs/NESTED_COLUMNS_DESIGN.md#results)).

Measured on 2026-11-15 at 100,000 orders (247,048 rows, 137 MiB on disk):

| Budget | Loaded | Checkpointed | Compacted | Reopened |
|---|---:|---:|---:|---:|
| None | 915 MiB | 653 MiB | 545 MiB | 288 MiB |
| 20,000 documents | 227 MiB | 163 MiB | 167 MiB | 83 MiB |
| 0 documents | 186 MiB | 126 MiB | 125 MiB | 78 MiB |

"Loaded" still includes the 55 MiB of generated data the benchmark holds
while it loads. Before this work the same table read 941, 600, 502 and
404 MiB with no budget; 624, 322, 255 and 360 with 20,000 documents; and
654, 283, 219 and 281 with none.

At 250,000 orders (617,329 rows, 336 MiB on disk) with a budget of 20,000
documents: 436 MiB loaded (148 MiB of it generated data), about 300 MiB
settled, 190 MiB reopened. That is roughly 0.5 KB a row, and it grows in
line with the data. By that measure a million orders would load in about
1.2 GB and reopen in under 1 GB. It has not been run: this machine had
3 GiB of disk free, which the database and its checkpoint files would fill.

What the budget costs is speed on reads that go beyond the rows held
decoded. With a budget of zero every row read is decoded from its record,
and a record outside the segments is read from the file: at 100,000 orders
q12 goes from 0.5 ms to 30 ms and the large scans are five to ten times
slower, while loading takes 20 s instead of 16 s. A budget sized to the rows
an application touches often avoids most of that.

What is still held in memory with nothing decoded, in a reopened database:
the directory of ids for rows outside the segments, the index of what
refers to what (one entry per referenced document and field), and the
directory of the checkpoint's records.

## Where the time goes

Most queries run on the general executor, which represents a row as a map of
field names to values and builds one for every row it reads. That is what
the first benchmark measured, and what the work since has been removing.

1. **Aggregating without building rows.** A query that filters and then
   counts, aggregates, or groups is folded straight from storage: each row is
   visited once and none is kept. Storage evaluates the filters it can. The
   rest (a filter through a reference, a computed group key such as
   `format_date(.placed, "%Y-%m")`, a key reached through a reference such as
   `.customer.country`, an aggregate of an expression, an aggregate over part
   of a group, a `having`) is evaluated by the same evaluator the general
   path uses, against the stored document. A value reached through a
   reference is looked up once per distinct reference. This is q06, q07,
   q08, q13, q15 and q16.
2. **Shaping rows as they are read.** `where { .. }.select { .. }` builds
   each result row from the stored document, with no intermediate row.
3. **One pass for a question asked of every row.** When many rows of one
   statement ask the same thing of their related rows (`.orders.count()`,
   `.orders.where { .. }.sum(.total)`, `.tickets.exists()`), Owl reads the
   referring collection once and answers each row from the tally. The first
   64 rows still use the index, so a query about a few rows does not pay for
   a scan. This is q04 and q10.
4. **Starting from the smaller side.** A leading filter on a field of a
   referenced document (`.customer.country == "NG"`) starts from the
   documents that pass and follows the relationship back. This is q03.
5. **Using the order an index gives.** A sort with a tie-breaker takes its
   first page in index order and re-sorts only the rows tied at the page
   boundary (q02), and timestamp text compared with a `DateTime` field is
   typed when the query is planned, so the index applies (q14, q15).

Each of these returns `None` when a query does not fit and leaves it to the
general executor, which defines what every query means. The conformance
suite runs each shape both ways and requires identical rows.

What is still behind: q01 and q02 take well under a millisecond, where fixed
work such as planning and shaping rows counts for most; q07 folds many rows
through the general evaluator.

## What this work already fixed

Measured at 10,000 orders unless noted.

| Change | Effect |
|---|---|
| A filter on `id` is a lookup, not a scan | q01: 58 ms to 0.05 ms |
| A group's rows are shared by its aggregates instead of copied per aggregate | q06: 240 ms to 31 ms |
| A scan decodes only the fields the query reads | q13: 20 ms to 3.5 ms |
| A batch of scattered records is read in nearby runs, not one span from first to last | q02 at 100,000 orders: 3.9 s to 0.48 s; q04: 10.3 s to 1.2 s |
| A sort with a tie-breaker takes its first page from the index | q02: 52 ms to 0.6 ms; at 100,000 orders 483 ms to 1.2 ms |
| A timestamp filter uses the field's index | q14: 27 ms to 4 ms; q15: 24 ms to 0.8 ms |
| Simple aggregates and groupings read column batches without building rows | q06: 31 ms to 5 ms |
| A referenced document is fetched once per statement | q08: 44 ms to 31 ms |
| Rows reached through a relationship are shared and trimmed to the fields read | q04: 105 ms to 62 ms; q10: 62 ms to 40 ms |
| A filter on a referenced document's field starts from that document | q03 at 100,000 orders: 403 ms to 112 ms |
| Per-row counts and existence tests over a relationship are answered from one pass | q10 at 100,000 orders: 566 ms to 219 ms |
| Grouping and aggregating fold storage directly for computed keys, keys through a reference, filtered aggregates and `having` | At 100,000 orders: q07 398 ms to 130 ms; q08 419 ms to 100 ms; q13 82 ms to 9 ms; q16 328 ms to 58 ms |
| A scan reads rows in the id order they are already kept in, instead of copying and sorting every id | q06 at 100,000 orders: 104 ms to 58 ms |
| A per-row aggregate over a relationship is answered from one pass | q04 at 100,000 orders: 706 ms to 298 ms |
| Reading a field no longer times itself: a built-in profiler took two clock readings and a process-wide lock on every field read, and is now off unless asked for | At 30,000 orders, with the two changes below: q03 77 ms to 20 ms |
| A lookup by id searches the ordered directory by borrowed text instead of building a key from two new strings | (with the above) |
| Rows reached through a relationship are filtered before they are copied, and name themselves without copying | q12 at 100,000 orders: 9.4 ms to 4.3 ms; q05: 9.7 ms to 7.0 ms |
| A relationship tally accumulates per referenced document directly, building no group rows | q10 at 100,000 orders: 142 ms to 93 ms; q04: 298 ms to 200 ms |
| A relationship count whose filters are equalities is answered from an index on those fields and the reference, reading no row; the index was added to both engines | q10 at 100,000 orders: 93 ms to 28 ms (SQLite: 18 ms to 6 ms) |
| A unique index is consulted for a new key, instead of reading every document in the database | Loading 100,000 orders: 42 s to 18 s |
| A reference is checked by looking its target up rather than copying it, a `check` constraint is parsed once, and loading hands Owl values through a prepared insert | Loading 100,000 orders: 18 s to 16 s |
| The first rows in order of id are read in that order and the read stops at the limit, instead of filtering every row and sorting | q05 at 100,000 orders: 8.0 ms to 1.2 ms |
| A count or aggregate over one document's related rows reads them where they lie, through one relationship or several, without copying them into a collection | q12 at 100,000 orders: 2.7 ms to 0.5 ms |
| `sort { .. }.limit(n)` finds the best n rows without sorting the rest, and through a reference chooses them before copying any | q03 at 100,000 orders: 67 ms to 20 ms (with the two rows below) |
| An index finds a key's page, and the key within it, by bisection instead of looking at every page and entry; a range of an index is walked in place without copying keys | (q03, and every index lookup) |
| A sort with a tie-breaker asks for one row past the page, and looks the ties up only when that row ties | q02 at 100,000 orders: 0.15 ms to 0.12 ms |
| Each key of an in-memory index holds its objects in place, not in a tree of its own | 112 bytes a key; 50 MiB of the load peak at 100,000 orders |
| With a memory budget, records are read back from the checkpoint files, a writer waits for overdue checkpoints, and reopening decodes nothing beyond the budget | Load peak at 100,000 orders with a 20,000-document budget: 624 MiB to 227 MiB |
| Declaring a schema again exactly as it stands writes nothing; before, every start of an application rebuilt each index in memory beside the checkpointed one | Reopened database at 100,000 orders: 404 MiB to 288 MiB without a budget, 360 MiB to 83 MiB with one |
| A selected field a row has no value for is `null` in rows read through an index, as it already was in rows read by a scan | Same answer whether or not an index is used |

Loading 100,000 orders took 98 s in the first benchmark.

The fourth of these was a quadratic cost in the storage engine: every batch of
index-ordered lookups read nearly the whole segment.
