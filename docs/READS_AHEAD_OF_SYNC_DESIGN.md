# Reads that do not wait for unrelated writes

Status: stages 1 and 2 built on 2026-12-27. See "As built" at the end.
The figures up to there are from the storefront `load` command at 100,000 orders,
one request in ten a write, by the binary protocol, at `049cc60` on 2026-12-26.

## Problem

A commit is applied to memory before it is on disk, so that commits made
together share one sync. A read that ran in that moment may hold a row a crash
would take back. So `owl-server` holds every answer until everything committed
is on disk (`settled`, which calls `wait_until_durable`), whatever the answer
was made from. A lookup of one order waits for the sync of a write to another.

Where the log is shipped to an object store, durable means shipped too, and the
same wait covers the upload. That case has not been timed.

PostgreSQL shows a commit to others only once it is on disk, so its reads do
not wait.

## What it is worth

Temporary edits let chosen statements answer without waiting. This is unsafe
and shows only the most that can be gained. Two runs each; requests a second.

| Answered without waiting | 8 clients | 64 clients |
|---|---|---|
| nothing (as now) | 19,600, 19,600 | 22,200, 23,300 |
| order by id | 23,900, 22,400 | 23,400, 22,900 |
| and a customer's history | 25,700, 24,300 | 23,800, 24,300 |
| and the recent paid list (all reads) | 25,200, 25,700 | 24,400, 24,400 |

- At 8 clients the most is about 30%. Lookup by id alone gets most of it.
- At 64 clients throughput hardly moves. The middle read falls from about
  2.6 ms to 1.0, and the 99th percentile of all requests rises from 7 ms to
  18–27, so waiting moves to the writes.
- PostgreSQL did about 40,000 at 8 clients on the same day. This change does
  not close that gap. What limits Owl past it has not been traced.

## Rule

An answer may be given at once if nothing it was made from could be lost:

1. every row it read is as it is on disk, and
2. no commit still unsynced changed **which** rows it would have read: none
   added, removed or moved.

The second matters as much as the first. A row moved out of `status == "paid"`
is missing from the list, and the client has been told of the move by its
absence.

When Owl cannot tell, it waits, as now.

## Why not keep the old versions

Showing readers only what is on disk, as PostgreSQL does, needs either:

- **old versions** of rows, indexes and counts until the sync. Owl keeps one
  version of each.
- **applying after the sync.** The next commit is checked and planned against
  the state the last one left (unique indexes, updates computed from the old
  value, conflicts). Logged but unapplied commits would have to be laid over
  the state for writers, which is old versions the other way round.

Both reach into every path of the store. Neither is proposed.

## Design

### What is unsynced

The store keeps, under the state lock, what commits past `synced_lsn` wrote:

- for each `(collection, id)`, the last commit that wrote it;
- for each collection, the last commit that wrote it.

A commit adds its entries in the same hold of the lock that applies it, so no
reader can see a write before its entry. Entries are dropped after the sync
that covers them. A reader that finds no entry has therefore either read a row
never written since, or one already on disk. With writes in flight the maps
hold a few entries.

### What a read depends on

While a statement runs for the server, the store notes on its thread what was
read, as `BOUND_TRANSACTION` is kept now:

- **rows**: `(collection, id)`, for a lookup by id, found or not;
- **collections**: for everything else.

Afterwards the answer waits for the latest commit among its entries, or not at
all if there is none.

The default must be the safe one. A statement starts as depending on the whole
database, which is today's behaviour. Only statement shapes known to be covered
start empty. A store read method that records nothing precise records its
collection. `DocumentStore` has some forty ways of reading, so this is where a
mistake would hide.

### Stages

1. **Lookups by id and references by id.** Covers order detail: the order, its
   customer and its products. Rows are recorded precisely, and everything else
   records a collection. Worth up to about 18% at 8 clients here.
2. **Selections made wholly by one index**, such as a customer's history. The
   rows returned are recorded, and the index key ranges read. A commit records
   the index keys it added and removed. A read waits if either meets. Worth up
   to about 8% more.
3. Nothing else. Scans, counts, aggregates, reverse lookups, vector and text
   search and functions that read other collections wait on their collections.

Stage 2 should be built only if stage 1 earns it.

### Unchanged

- A failed sync poisons the store, and every answer is refused, precise or not.
- A lapsed lease refuses as before.
- Writes are acknowledged only once durable.
- Statements inside a client's transaction, and answers kept for idempotency
  keys, keep the full wait. (Until 2026-12-31: see "Writes over HTTP" below.)
- A read-only copy never waits.

## Testing

A wrong answer here shows only if power fails in a window of under a
millisecond, so ordinary tests will not find one.

- **A held sync.** On the simulated filesystem, stop the sync, commit, and run
  queries from the random query checker. Every query that answers without
  waiting must give exactly what a second store holding only the synced commits
  gives. This checks the rule itself, over thousands of query shapes.
- The same with inserts, deletes, moves between index keys, and rows that enter
  and leave a filter.
- A test per store read method that it records something, so that a new method
  cannot be added silently.
- The crash tests, with readers running: nothing a reader was told may be
  missing after recovery.

## Recommendation

Do not build this yet. It is a delicate change to the promise that a client is
never told of a row a restart would not have, for at most 30% at 8 clients and
little at 64. It would be worth more where the log is shipped to an object
store, where each wait is far longer.

With no read waiting, what holds Owl back on this machine is mostly processor
time. It has four cores, and the clients run on them too. Profiled and timed
later the same day, with the same temporary edit:

| Server processor time a request, µs | Owl | PostgreSQL |
|---|---|---|
| reads, 1 client | 50, 57 | 50, 47 |
| reads, 8 clients | 150, 146 | 128, 107 |
| one write in ten, 1 client | 83, 71 | 51, 52 |
| one write in ten, 8 clients | 203, 178 | 170, 137 |

Skipping the transaction a read is run in changed little. The profile showed no
single hotspot. What it led to, measured one at a time:

- Writing a reply straight from its values, without building a JSON tree
  first, took about 10% off the server's processor time on reads by the binary
  protocol. HTTP replies are still built as a tree.
- Checking a query's paths against the schema on every request costs 1.4 to
  3 µs, not the 6% the profile suggested, and was left.
- A checkpoint mostly costs in proportion to what changed: 20 to 90 ms after
  10,000 updates. Now and then it rewrites the whole database, 0.4 s at 100,000
  rows and 3 s at 400,000.

## As built

Stage 1, with two differences from the design above:

- A read that is not accounted for depends on the last commit of the whole
  database, not of its collection. That is what every read did before.
- The store does not list the ways of reading that are safe to let through.
  Every read of its state counts as reading everything unless it goes through
  `reading`, which names the rows: lookups by id, references followed, schemas
  and indexes. A test holds that the state is read no other way. A change to a
  schema, an index or a stored function holds back every tracked read.

Rendering a reply is tracked with the statement, since it reads rows too.
`tests/reads_ahead_test.rs` holds a commit's sync and checks that whatever
would be answered at once is what the database held before the commit.

### Grouping commits

Built alone, the change made writes much slower at 64 clients. Timing the stages
of a write showed why: each writer took the commit queue before the commit lock,
so nearly every group was one write, and writers queued for the lock one by one,
15 ms of a 17 ms write. Reads that no longer slept only made each handover slower.
The queue is now taken once the lock is held, so one writer applies all that
arrived while it waited.

Measured on 2026-12-27, three rounds each, one request in ten a write. Requests a
second:

| | Before | Grouping | Grouping and reads ahead |
|---|---|---|---|
| Binary, 8 clients | 15,800–17,400 | 17,100–21,300 | 22,800–23,500 |
| Binary, 64 clients | 17,200–22,400 | 18,200–21,600 | 20,200–24,100 |
| HTTP, 8 clients | 10,600–16,100 | 10,700–13,700 | 11,400–16,300 |
| HTTP, 64 clients | 10,100–10,700 | 11,300–14,200 | 11,100–15,000 |

The slowest hundredth of writes at 64 clients, ms:

| | Before | Grouping | Grouping and reads ahead |
|---|---|---|---|
| Binary | 10–17 | 9–13 | 12–20 |
| HTTP | 63–71 | 17–26 | 29–50 |

The machine was in other use, which is why some ranges are wide. Reads ahead
still shifts some waiting to writes at 64 clients.

### Stage 2

Two reads more are accounted for:

- **Reverse references**, which a filter such as `.customer == "c1"` follows.
  The answer depends on the target, on the rows given, and on whether a row
  began or stopped referring to the target.
- **A page of one scalar index.** The page depends on the keys that entered or
  left the part of the range it went through, which ends at its cursor. The rows
  are accounted for by whoever reads them.

Unlike the design above, keys are not filed by range: the few not yet on disk
are searched one by one. `tests/reads_ahead_test.rs` holds the sync of 300 random
writes and checks every list read that would be answered at once; breaking any
of the three new checks makes it fail.

Measured on 2026-12-27, one request in ten a write, binary protocol, two runs,
mean milliseconds a request:

| | 8 clients, before | after | 64 clients, before | after |
|---|---|---|---|---|
| A customer's history | 0.34–0.37 | 0.29–0.30 | 2.7–3.1 | 1.7–2.1 |
| The recent paid list | 0.37–0.42 | 0.41–0.42 | 3.0–3.5 | 2.2–2.7 |

Throughput did not clearly change: the machine was busy, and runs of the same
build differed by more than the builds did.

Traced the same day: after stage 2 a read almost never waits for the disk, 16
times in 700,000 answers. What still makes the paid list slower under writes is
in the server itself. A request takes 174 µs at 8 clients with no writes and
about 270 with them. About 40 µs of the difference is waiting for the state lock
while a write is applied, and about 25 is the index scan taking longer. The rest
has not been attributed. These are elapsed times with 8 clients sharing four
cores, not what a request costs: with one client it takes about 53 µs.

## Writes over HTTP: 2026-12-31

A write over HTTP waited until every commit there was had reached the disk, after
its own already had. With other clients writing there nearly always was a newer
one, so most writes sat through a second flush that had nothing to do with them.

A write that changes something is given its number after everything it read, so
its own commit being on disk says that all of that is too. One that changes
nothing, or that reads more to make its answer, depends on what it read. So
every answer is now held for what its tracked reads need and no more: writes,
scripts, statements in a client's transaction and answers kept for a key. The
number an answer carries is the last commit on disk, which is never before the
write's own.

Requests a second over HTTP on 13,000 rows, two runs of each server in turns with
the same rest before each. A read here is a lookup by id:

| | Before | After |
|---|---:|---:|
| Updates, 1 client | 3,097 | 3,046 |
| Updates, 8 clients | 9,675 | 14,265 |
| Updates, 64 clients | 46,793 | 65,245 |
| Inserts, 8 clients | 9,746 | 14,471 |
| Scripts of one update, 8 clients | 10,101 | 14,062 |
| 31% updates, 8 clients | 31,188 | 42,620 |
| 31% updates, 64 clients | 98,047 | 112,437 |
