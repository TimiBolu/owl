# Gauntlet

Hard queries over a data model built to be hard, each checked against SQLite
for the same answer and timed against it. Where the storefront shows what Owl
is like on an ordinary application, this is where Owl is supposed to struggle.

## The data

A workspace of tenants, units, people, projects, tasks and activity, generated
from one number (`--people`, default 2000, which gives about 75,000 rows).

| What makes it hard | Where |
|---|---|
| Hierarchies of unknown depth | units under units, people under managers, tasks under tasks |
| Many-to-many relationships | `assignments` (people and projects), `links` (tasks blocking tasks) |
| Skew | the first tenant holds about a third of everything; a few people and projects hold most assignments and tasks |
| Optional references | a quarter of tasks have no assignee; most have no parent |
| Lists of text | skills, tags, labels |
| A wide embedded list | each task's work log: usually under five entries, fifty to two hundred for one task in fifty |
| Bursty time series | each person's events come in sessions separated by hours or days |

The schema is [schema.oql](schema.oql); SQLite gets the same model in
[schema.sql](schema.sql), with lists as child tables and an index on every
reference.

## The queries

Each query in [queries](queries) is a pair. The `.sql` file defines the answer
and the `.oql` file has to produce the same rows.

- **`h` queries** use what OQL had before this suite existed: deep traversal,
  nested results, correlated conditions, anti-joins, grouping through
  references, aggregates over embedded lists.
- **`g` queries** need what the suite showed was missing: distinct counts and
  percentiles, set operations, recursion (`walk`), position functions
  (`partition_by`, `prev`, `so_far()`, `rank`), routes and paths, and reaching the parent row
  from a list element.

An `.oql` file that holds only comments marks a query OQL cannot express; the
run reports it as `NO OQL`. There are none at present.

## Names and scope, at random

The queries above ask hard questions, one each. `scope` asks one question in
many shapes: what does a name mean here? It makes queries from a seed, writes
each one twice from one description, as OQL and as SQL, and requires:

- the same rows from Owl as from SQLite, in any order;
- the same rows in the same order from Owl whether its planner arranges a
  block's conditions or runs the block exactly as written.

| Shape | What it holds the engine to |
|---|---|
| block of captures | one to three `name in path` captures, some optional, from the block's row or an earlier capture, with conditions written between them and after them, and the block's row written bare, with a dot and by its collection's name |
| name read in a nested query | `n = value` read inside a query on another collection |
| name for a collection | `mine = .path`, counted, filtered, and read inside a nested query |
| captured row read in a nested query | `c.field` inside a query on another collection |
| name read two queries deep | the block's row named inside a query inside a query, through a query, through a path, and where a nearer row of the same collection takes the name |
| row a path began at | `people.events.select { from: people.id, .. }`, with filters between the steps and paths that come back to their own collection |
| rows of a walk | every row a walk reaches, each once for the row it started from, in a block and in a chain |
| grouping, and sort and limit, after captures | the operations a block applies to its combinations |
| members of a list | `x in .labels`, `w in .worklog`, optional or not, and the row a list member came from |
| place in a partition | `row_number()` and a running total after `partition_by`, and the first places kept |
| rows updated, rows deleted | a write made on both engines, through a filter on the row or on a row it refers to, and the collection read back after it |
| filtered read, and sorted read, in order | a filter keeps the order of a scan, by id, whether or not an index serves it, and a sort keeps it among equal rows; these are held to SQLite row for row, not only as a set |

```bash
./target/release/gauntlet scope --count 400 --seed 2
```

`!=` is written `IS NOT` in the SQL: in OQL an absent value is unequal to
every value, where SQL calls the comparison unknown.

It uses 120 people by default, about 4,500 rows: the questions are about
meaning, and small data answers them quickly. A query that fails is printed
with its SQL. `--verbose` prints every query.

What it has found so far, all fixed:

- The block's row named two queries deep was read when the innermost query
  ran, against a row of another collection, and so meant every row's value.
- Arranging a block's conditions could change the order of its answer.
- Two filters and a `select`, with an index serving the first filter, lost
  every row: the record was decoded without the field the index's own test
  reads.
- Rows a sort found equal came in the index's order when an index had read
  them.

## Can a program learn OQL from one page?

A language model has read a great deal of SQL and almost no OQL. `ask`
measures what that costs. It holds 35 questions in plain English over this
data, from a filter to a walk down the management chain, each with the
answer SQLite gives to a reference query. A model is handed
`docs/OQL_CARD.md`, the catalogue of this database and the questions, and
nothing else. What it writes is checked, run on Owl and compared with
SQLite's answer.

```bash
./target/release/gauntlet ask
```

```bash
./target/release/gauntlet ask --prompt prompt.md
```

```bash
./target/release/gauntlet ask --answers first.json --feedback again.md
```

With no file named, the questions are held to their own reference OQL,
which must give the key's answers: 35 of 35. `--prompt` writes what the
model is given. `--answers` scores a JSON object from question id to OQL,
and `--feedback` writes what the database said about each answer it did
not accept, to give the model once. A wrong answer earns no hint, because
in use nobody is there to give one. The harness never calls a model, so
any model can sit between the two files.

Each answer is right, wrong, refused by the check before anything ran, or
failed when run. The split matters: a refusal costs the model one more
try, and a wrong answer costs the person who trusted it.

A first sitting, on 2026-11-28, 300 people, one run of each model with no
tools and no other reading:

| Model | Right at the first try | Refused by the check | Wrong | Right after one round of the database's own messages |
|---|---|---|---|---|
| Claude Sonnet | 29 of 30 | 1 | 0 | 30 of 30 |
| Claude Haiku | 29 of 30 | 1 | 0 | 30 of 30 |

The two refusals were `big: .where { .. }.count()`, an operation on a
group's rows written with a dot before it, and `.hired.year` for
`.hired.year()`. The second message already said what to write. The first
said only that a literal was expected; it now says how the operation is
written, and that is the message the model was given.

A second sitting, on 2026-11-29, after vectors were added to the card and
five questions about them to the set: the nearest notes to a vector, the
nearest among those of one topic, each person's nearest note, a count by
similarity within each topic, and the notes within a distance. SQLite has
no vectors, so the key to those five is worked out in the harness in plain
arithmetic, from the same notes, and the reference OQL must agree with it.

| Model | Right at the first try | Refused by the check | Wrong | The five on vectors |
|---|---|---|---|---|
| Claude Sonnet | 34 of 35 | 0 | 1 | 5 of 5 |
| Claude Haiku | 35 of 35 | 0 | 0 | 5 of 5 |

The one wrong answer named a field `id` where the question asked for
`org`: a slip in reading the question, in a query that was otherwise
right.

What this does not show: both models are Claude, each sat once at each
sitting, and the questions and the card have one author, so the card may
suit the questions better than it would suit a stranger's. At 34 and 35 of
35 the questions no longer tell models apart. Harder questions and other
models are the next sitting.

Both checkers now also hold the check to its promise: every query `check`
and `scope` run must pass it, since it must refuse nothing that runs.

## Running it

```bash
cargo build --release -p gauntlet
```

```bash
./target/release/gauntlet check
```

```bash
./target/release/gauntlet bench --samples 5
```

```bash
./target/release/gauntlet show h04
```

```bash
./target/release/gauntlet scale --people 20000
```

`scale` times one database as it grows: loading, checkpointing, compacting,
committing one row at a time, reopening and looking rows up by id, with what
it holds in memory and on disk at each step. `--at <directory>` keeps the
database there; run again with the same directory and it is only reopened,
`--reopens` times. `--copies <n>` loads the generated rows n times over,
each copy under ids of its own, for a database larger than the generator
could hold in memory: `scale --people 5000 --copies 20` is 3.7 million rows. Each
copy's ids come after the ones already loaded, as ids that grow with time do;
`--scattered` puts them in between, as random ids would, which is the harder
case.

`check` fails if any query differs. `bench` adds the median time on each
engine. `show` prints both answers for a named query, or runs an OQL statement
given in full on Owl alone, which is the quick way to try a new one. All three
take `--people` to change the size and `check` and `bench` take `--only` to
pick queries by name.

## Against PostgreSQL

`check --postgres "host=... user=... dbname=..."` checks every query against a
PostgreSQL server as well. You run the server; its database must sort text by
bytes (made with the C collation), and the schema `owl_check_gauntlet` in it is
dropped and made again. A query PostgreSQL has to be asked differently has a
`name.pg.sql` beside its `name.sql`. For a throwaway server:

```bash
docker run -d --rm --name owl-pg-check -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_INITDB_ARGS=--locale=C -p 127.0.0.1:55432:5432 postgres:18
```

```bash
cargo run --release -p gauntlet -- check --postgres "host=127.0.0.1 port=55432 user=postgres dbname=postgres"
```

## Timing over the network

`wire` times every query as an application would see it: one client, over
localhost, against a running `owl-server` and a running PostgreSQL. The
storefront has the same command.

```bash
cargo build --release -p owl-server -p gauntlet -p storefront
```

```bash
cargo run --release -p gauntlet -- wire --postgres "host=127.0.0.1 port=55432 user=postgres dbname=postgres"
```

It prints four times for a query: Owl by HTTP, as its drivers ask; Owl by its
binary protocol, prepared; PostgreSQL, prepared, answering one JSON array as
Owl does; and PostgreSQL, prepared, answering rows the client does not decode.
The ratio is Owl's binary time over the sooner of PostgreSQL's two.

Run PostgreSQL natively. In a container that runs inside a virtual machine, as
Docker Desktop's do, its times carry the machine's cost and `owl-server`'s do
not. PostgreSQL is timed twice, as installed and with these settings, chosen
for the 8-core, 30 GiB machine before anything was timed:

```
shared_buffers = 8GB
effective_cache_size = 20GB
work_mem = 64MB
random_page_cost = 1.1
max_parallel_workers_per_gather = 4
jit = off
```

Measured on 2026-12-26 on that machine against PostgreSQL 18.7: the gauntlet at
2,000 people and the storefront at 100,000 orders, 15 timed runs a query. Owl
is timed by its binary protocol, PostgreSQL by the sooner of its two ways.
Tuned was run twice, and both runs are given.

| Suite | PostgreSQL | Owl, total ms | PostgreSQL, total ms | Owl slower on |
|---|---|---|---|---|
| Gauntlet, 44 queries | as installed | 263 | 450 | 8 |
| Gauntlet, 44 queries | tuned | 257, 264 | 400, 401 | 11, 10 |
| Storefront, 16 queries | as installed | 548 | 1014 | 6 |
| Storefront, 16 queries | tuned | 565, 562 | 659, 722 | 6, 7 |

The storefront totals rest on one long query, q11_above_own_average: about
367 ms on Owl and 471 on tuned PostgreSQL, and without it the two totals are
about level. PostgreSQL's totals moved by about
10% from one session to another on the same day.

Where Owl is furthest behind (tuned, first run):

| Query | Owl ms | PostgreSQL ms |
|---|---|---|
| g18_moving_window | 1.90 | 1.08 |
| h16_worklog_by_author | 27.2 | 15.7 |
| q16_best_reviewed | 16.1 | 9.7 |
| g17_pairs_at_one_level | 0.59 | 0.36 |
| q07_monthly_revenue | 44.5 | 27.4 |
| h06_overallocated | 2.66 | 1.64 |
| h11_monthly_flow | 19.6 | 12.3 |

A query's first run is not timed. On a server that has just opened its database
that run decodes the rows it reads, which are then held.

This is one client asking one query at a time. It says nothing about many at
once.

## Many clients at once

The storefront's `load` command puts the same rows in both engines, then has
1, 8, 32 and 64 clients ask at once, each asking again as soon as it is
answered. It gives requests a second, the middle and 99th percentile of the
time to an answer, and the memory the server's processes hold (their
proportional set size, which leaves out the operating system's file cache).

```bash
cargo run --release -p storefront -- load --postgres "host=127.0.0.1 port=55432 user=postgres dbname=postgres"
```

The workload was fixed before anything was timed: 100,000 orders; of the reads,
six in ten are one order with its lines, three a customer's last ten orders and
one the twenty newest paid orders; then the same with one request in ten
changing an order's status. Both engines have a write on disk before they
answer it. Each cell is ten seconds after two of warm-up. PostgreSQL runs as
installed and with the settings above. The clients share the machine with the
server.
Over HTTP the client also decodes the answer, as the driver does; the other two
leave it as it arrives.

Measured on 2026-12-27 against PostgreSQL 18.7, twice with the settings above.
PostgreSQL's settings do not touch Owl, and each figure is the range over the two
runs. No request failed. PostgreSQL as installed was run twice as well and is
left out: other work on the machine disturbed both runs, Owl's figures in them
too.

Requests a second:

| Reads only, clients | Owl HTTP | Owl binary | PostgreSQL, tuned |
|---|---|---|---|
| 1 | 10,800–11,000 | 22,700–22,800 | 21,700–21,800 |
| 8 | 29,600–29,700 | 48,800–52,900 | 60,100 |
| 32 | 28,800–28,900 | 55,800–56,800 | 49,400–52,400 |
| 64 | 26,800–27,700 | 52,400–53,300 | 45,900–46,300 |

| One write in ten, clients | Owl HTTP | Owl binary | PostgreSQL, tuned |
|---|---|---|---|
| 1 | 7,400–7,600 | 12,200 | 12,300–12,700 |
| 8 | 15,500–15,600 | 23,300–23,400 | 38,700–39,300 |
| 32 | 15,800–15,900 | 26,500–27,600 | 39,700–39,900 |
| 64 | 16,800–17,000 | 25,700–26,000 | 35,400–35,600 |

With 64 clients:

| | Owl HTTP | Owl binary | PostgreSQL, tuned |
|---|---|---|---|
| Reads only, p99 ms | 6 | 4 | 5 |
| One write in ten, p99 ms | 13–14 | 6 | 8 |
| Reads only, MiB | 310–320 | 300–310 | 420 |
| One write in ten, MiB | 440–450 | 410–450 | 440 |

On reads alone Owl's binary protocol is level or ahead at one client, behind at
8, and ahead at 32 and 64. With writes in the mix it is level at one client and
behind at every larger count. HTTP, the drivers' way, is behind at every count of
clients. The server gives each of up to 128 HTTP connections a thread of its own.

## Results

2,000 people, 74,612 rows, run on 2026-12-26 on an 8-core Linux machine
(i7-1185G7, 30 GiB). Times are the median of 21 runs in milliseconds, with every
row in memory; the ratio is Owl over SQLite, so below 1 is faster. Owl runs on
mimalloc, as its server does, keeps its parsed queries by their text, and SQLite
keeps its prepared statements. All 44 queries return the same rows: 31 are faster
on Owl, 2 are level and 11 are slower, the furthest behind by 1.9 times. Summed
over the 44, Owl takes 239 ms and SQLite 517 ms, and two queries, `g12` and
`g13`, are 46% of Owl's total. A second run gave totals of 241 and 552 ms.

| Query | Owl | SQLite | Ratio |
|---|---:|---:|---:|
| `g01_distinct_per_group` | 3.6 | 2.9 | 1.2x |
| `g02_salary_spread` | 1.1 | 2.8 | 0.4x |
| `g03_unit_medians` | 1.2 | 3.2 | 0.4x |
| `g04_owners_or_managers` | 0.086 | 0.36 | 0.2x |
| `g05_owner_and_manager` | 0.35 | 0.28 | 1.2x |
| `g06_subtree_headcount` | 0.18 | 0.20 | 0.9x |
| `g07_management_chain` | 0.024 | 0.22 | 0.1x |
| `g08_transitive_blockers` | 0.026 | 1.8 | 0.0x |
| `g09_two_levels_of_reports` | 0.060 | 0.053 | 1.1x |
| `g10_running_total` | 0.84 | 6.2 | 0.1x |
| `g11_salary_rank` | 1.7 | 3.8 | 0.4x |
| `g12_sessions` | 55.1 | 127 | 0.4x |
| `g13_longest_gap` | 54.6 | 94.7 | 0.6x |
| `g14_unwind_with_parent` | 18.5 | 86.7 | 0.2x |
| `g15_share_of_unit` | 1.4 | 3.4 | 0.4x |
| `g16_pay_spread` | 0.15 | 0.41 | 0.4x |
| `g17_pairs_at_one_level` | 0.46 | 0.24 | 1.9x |
| `g18_moving_window` | 1.5 | 1.0 | 1.4x |
| `g19_budget_down_the_tree` | 0.058 | 0.076 | 0.8x |
| `g20_routes_to_blockers` | 0.35 | 0.26 | 1.4x |
| `h01_org_rollup` | 7.9 | 9.0 | 0.9x |
| `h02_unit_tree` | 0.086 | 0.24 | 0.4x |
| `h03_deep_forward_filter` | 2.3 | 4.2 | 0.6x |
| `h04_colleagues` | 0.59 | 0.32 | 1.9x |
| `h05_cross_tenant` | 1.8 | 3.8 | 0.5x |
| `h06_overallocated` | 1.9 | 1.6 | 1.2x |
| `h07_no_local_assignee` | 1.1 | 0.92 | 1.2x |
| `h08_above_unit_average` | 0.93 | 9.2 | 0.1x |
| `h09_outearned_managers` | 0.073 | 0.081 | 0.9x |
| `h10_states_by_org` | 4.0 | 12.1 | 0.3x |
| `h11_monthly_flow` | 16.9 | 24.3 | 0.7x |
| `h12_top_earners_per_unit` | 0.70 | 1.0 | 0.7x |
| `h13_late_limit` | 0.56 | 0.48 | 1.2x |
| `h14_skewed_tenant` | 1.1 | 2.1 | 0.5x |
| `h15_heavy_worklogs` | 4.8 | 7.0 | 0.7x |
| `h16_worklog_by_author` | 25.0 | 58.6 | 0.4x |
| `h17_label_histogram` | 5.2 | 11.1 | 0.5x |
| `h18_distinct_assignees` | 4.1 | 4.0 | 1.0x |
| `h19_deep_offset` | 5.5 | 8.1 | 0.7x |
| `h20_blocked_two_hops` | 2.5 | 11.1 | 0.2x |
| `h21_rollup_fixed_depth` | 0.11 | 0.084 | 1.3x |
| `h22_null_logic` | 0.59 | 1.4 | 0.4x |
| `h23_or_across_relationships` | 0.33 | 1.2 | 0.3x |
| `h24_everything_at_once` | 9.4 | 9.6 | 1.0x |

### With a memory budget

The rest of these results were measured earlier, on a laptop with Apple
Silicon and before nested fields were stored in column segments.

Everything above is with every row held decoded in memory. With a budget on
decoded rows (`OWL_DECODED_DOCUMENTS`), all 44 queries still return the same
rows. Measured in one sitting, on a laptop in low power mode, so the ratios
are comparable and the times are not those of the table above:

| Budget, of 74,612 rows | Faster | Within 5x | Beyond | Owl time over SQLite's, whole suite |
|---|---:|---:|---:|---:|
| None | 13 | 29 | 2 | 2.0 |
| 20,000 | 7 | 26 | 11 | 3.4 |
| 20,000, compacted first | 6 | 27 | 11 | 3.1 |
| 500 | 3 | 12 | 29 | 5.2 |

The first time this was measured, the budget of 20,000 left 10 queries within
five times and the suite took six times as long as with no budget. What
closed most of that:

- A row decoded from a checkpoint file is held, within the budget. It used
  not to be held at all, so every statement that wanted it decoded it again.
- Following a relationship decodes each row it reaches once, not twice,
  passes over rows of other collections without reading them, and for a
  count or a sum decodes only the fields read.
- A page of a checkpoint file is read and checked once and kept for a while,
  and records that lie one after another are read in one stretch.
- A field's column is built in one pass that decodes a row, takes its fields
  and lets it go, so filters, cut sorts and aggregates run on columns whether
  or not the rows are held, and only the rows a filter leaves are decoded.
- A scan that names its fields decodes only those from a record on file, and
  skips over a row's long lists.

Owl is fastest when the data fits in memory. With a quarter of it in memory
it is under twice as slow as that; with under one percent, about two and a
half times. What remains is mostly queries that need whole rows or the lists
inside them.

### Memory and disk

`gauntlet memory` counts the bytes Owl has allocated and still holds, and
lists its files. For the same 74,612 rows, about 25 MB as text:

| | Size |
|---|---:|
| Held in memory after loading | 73 MB |
| Held after a checkpoint | 61 MB |
| Held after compaction | 33 MB |
| Held after every query has run | about 50 MB |
| Most held at once while a query runs | up to 115 MB |
| On disk after a checkpoint | 36.0 MB |
| On disk after compaction | 40.2 MB |
| On disk after compaction, with the copy it replaced removed | 22.4 MB |
| SQLite's files for the same data | 19.3 MB |

A database opened and told nothing takes a budget of a quarter of the
machine's memory (`OWL_DECODED_BYTES` sets it; 0 for none). The budget is one
figure for everything the store keeps so as not to read it again: half for
the rows held decoded, a quarter for column segments held decoded, and a
quarter for the columns and row lists kept between queries. While the data
fits within it nothing is let go and nothing is slower. Past it the oldest
are let go and read again when wanted.

### Larger than memory

Not yet. At ten times the data (746,012 rows, 228 MB on disk) under a 16 MB
budget, measured with `gauntlet memory --people 20000`:

| | |
|---|---|
| At most while reopening | 47 MB |
| Held after reopening, before any query | 37 MB |
| Held after every query has run | 54 MB |
| At most while every query runs | 234 MB |
| At most during the first compaction | 245 MB |
| At most during a compaction of the compacted database | 126 MB |

What is held is near the budget plus about 45 MB the budget does not cover:
bookkeeping for every row outside the column segments, which grows with the
data. Opening a database does not take the records of its checkpoint into
memory; each is read from its file when it is wanted. A compaction reads the
rows it compacts the same way, keeps the records it writes in a working
file, sorts its index entries on disk a bounded amount at a time, and builds
smaller segments when memory is short. Its column segments go to a working file as each
is built. What still grows with the data is the bookkeeping for every row
outside the column segments: its id, its schema version, its index and
change entries. A database not yet compacted has most of its rows in that
form (114 MB held at this size, against 54 MB once compacted), and a
compaction holds a second copy of it in the base it rebuilds. 

Queries are not there either, though the most they hold between them at
this size fell from about 690 MB to 234 MB.

- Grouping the elements of a list every row holds (`g14`, `h16`, `h17`)
  reads the rows a bounded number at a time: 637, 515 and 348 MB before, and
  under 55 MB each now.
- A count of rows passing a filter (`h15`) keeps none of them.
- A sort moves the rows into place where they are and a filter keeps the
  rows that pass in the list they came in, where each made a second list;
  and a select after `partition_by` shapes one partition and lets it go
  before the next. The window queries (`g13`, `g12`) went from about 300 MB
  to about 176 MB. They are not bounded: the rows a query sorts are one
  list, held whole.
- A sort through a reference that is cut to a few rows (`g18`, `g10`) goes
  through the rows referred to in order and reads only the rows that refer
  to each, whether or not the store holds the rows referred to: 174 MB and
  75 MB before, 3 MB each now.
- A sort on plain fields cut to a few rows (`h19`) reads only the rows that
  can be among those kept, by the sort fields' columns. When those columns
  are more than may be kept between queries they are made for the one query
  and let go: 222 MB before, 28 MB now, most of it the 15,000 rows its
  offset passes over.

The whole run took 1,828 seconds; that was before the last two of these,
and the figure for all queries together above is from that run too.

A tight budget costs speed. At the suite's ordinary size, after compaction,
timed against SQLite:

| Budget | Faster | Within 5x | Beyond | Owl time over SQLite's, whole suite |
|---|---|---|---|---|
| The default (a quarter of the machine's memory) | 15 | 26 | 3 | 1.2 |
| 16 MB | 7 | 23 | 14 | 2.7 |
| 4 MB | 6 | 23 | 15 | 2.8 |

With little kept between queries, a query that would have read a column
reads rows from their files. What has been done about that:

- A set of columns found to be more than may be kept is remembered, so that
  the pass that makes them is not made again only for them to be let go
  (`h14_skewed_tenant`, 198 ms to 56 ms at 4 MB).
- A sort by id cut to a few rows, behind a filter that reads other rows,
  reads the rows in order of id and stops once enough have passed. Before,
  it did that only when the store happened to hold every row, and judged
  the whole collection when it did not: `h04_colleagues` took 1.6 ms or
  55 ms on the same query and budget, and takes about 2 ms.
- Rows read a number at a time are read few at first, and are decoded only
  as far as the fields the query reads (`h17_label_histogram`, 166 ms to
  85 ms at 4 MB).

- Rows read a number at a time are read in the order their records lie in
  the file and shown in the order asked for. A scan goes in order of id and
  the file is in order of reference, so nearly three lookups in four had
  made a read of their own; about one in forty does now
  (`h17_label_histogram`, 5.6 to 3.0 times SQLite at 4 MB).

About fifteen queries are still more than five times behind at 4 MB, the
furthest `h13_late_limit` and `h21_rollup_fixed_depth` at about 25 times.
Most of them do not read rows a number at a time, so the last of these did
not reach them, and the suite's time as a whole barely moved with it. Those
looked into so far each had a cause of its own.

A compaction keeps the copy it replaced, as something to fall back to;
`compact_and_reclaim` removes it once the new one has been read back and
checked.

## What the results say

Owl gets every answer right, including the ones SQL needs four nested
subqueries or a recursive CTE for. In the run above, twenty-two queries are faster
than SQLite, twenty-two are within five times, and none is further behind. On a busy machine
the ratios move by a point or more between runs, and should not be trusted.

The first run of this suite had sixteen queries more than five times slower,
the worst by 900 times. What closed most of that:

- A filter on plain fields is decided from the fields' columns, built in
  memory from the held rows and kept until the collection is written, so only
  the rows that pass are read at all. Cut sorts, aggregates and groups read
  from the same columns.
- The elements of a list each row holds, grouped (`tasks.worklog.group_by
  {..}`), are folded as they are read. A row used to be made of every
  element first, which for one query took as much memory again as the whole
  database; those queries are now faster than SQLite's.
- A sort of a whole collection reads its keys where the rows hold them.
- A row holds its values in order and shares its field names with other rows
  of the same shape, so reading a field is an index and not a hash.
- Rows are filtered, counted and stepped through where the store holds them,
  and only the rows a query keeps are copied. Following a path used to copy
  the whole starting row, work log and all, before reading one field of it.
- A filter on related rows, or on the elements of an embedded list, is
  evaluated on them in place, whatever the filter is.
- A question about a referenced row (`.project.assignments.where {..}.exists()`)
  is answered once per referenced row in a statement, not once per row that
  points at it.
- "Which of this project's assignments are this person's" is answered from
  the person's side, where there are few rows, for every project at once.
- A filtered count or existence test asked by most rows of a collection is
  answered from one pass over the related collection.
- A costly filter ahead of a sort and a limit runs only until the limit is met.
- A limit written after a costly `select`, or after position functions that
  only look back, is applied before it.
- A sort cut by an offset and a limit copies only the rows it returns.
- A nested operation that does not read the enclosing row is prepared once,
  not once per row, and a plain field is compared with a constant without
  being copied out first.

What is still slow, and why:

- **`g05`, `g04` (14 and 8 times).** 4 to 6 ms against half a millisecond.
  Each side of the set operation evaluates its filter for every person and
  copies the rows that pass. Starting from the relationship's index instead
  was tried and cost more than it saved at this size.
- **`h22_null_logic` (7 times).** Four cheap conditions over 20,000 rows, one
  through a reference: the cost is the interpreter, about 0.7 microseconds a
  row.
- **`h09`, `h14`, `g06` (5 to 7 times).** The same per-row overhead, on
  queries that take 1 to 16 ms.

What remains is mostly the cost of evaluating one row at a time through an
interpreter. Closing it means compiling conditions or evaluating rows in
bulk, and a planner that can choose which side of a query to start from.

These gains depend on the rows being held decoded in memory. Under a memory
budget that evicts rows, queries take the earlier routes.
