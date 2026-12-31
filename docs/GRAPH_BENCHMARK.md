# Graph benchmark

Owl beside PostgreSQL, SQLite, MongoDB, Neo4j and Dgraph on one question: who
follows whom. 50,000 people and 500,000 follows, on one laptop, 2026-12-31.

- **Following relationships, Owl leads the databases that join** from three hops
  on, by about two times over PostgreSQL. The lead does not keep growing.
- **Against Neo4j on its own ground**, Owl is ahead up to two hops, level at
  three, and 1.2 times behind at four hops from people of many follows. Dgraph
  is behind Owl on every read.
- **A follow that is on disk before the client is told** costs what the disk
  costs: 0.33 ms in Owl and in PostgreSQL.
- **Where Owl loses**: 100 changes to a commit, by 1.2 to 2.6 times to
  PostgreSQL; many writers at once, by 9%; and one read in eighteen to
  PostgreSQL. What to do about it [is at the end](#what-owl-should-fix).

Every figure, with its spread, is in
[benchmarks/graph](benchmarks/graph/README.md), beside the raw output. How the
benchmark came about, and what each step fixed in Owl, is in
[the plan](GRAPH_BENCHMARK_PLAN.md).

## Reads

One client, milliseconds. Each system is asked in every sensible way that was
found, and its fastest stands. Bold marks the best figure of a row, here and
below, even where the next is too close to tell apart.

| People of few follows | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Neo4j | Dgraph |
|---|---:|---:|---:|---:|---:|---:|---:|
| r1 one person | 0.017 | 0.021 | **0.001** | 0.049 | 0.049 | 0.097 | 0.371 |
| r2 ten newest | 0.024 | 0.033 | **0.010** | 0.061 | 0.184 | 0.111 | 0.449 |
| r3 follower count | 0.021 | 0.024 | **0.004** | 0.059 | 0.056 | 0.089 | 0.377 |
| r4 two hops | 0.033 | 0.050 | **0.023** | 0.160 | 0.342 | 0.117 | 0.520 |
| r5 three hops | **0.095** | 0.191 | 0.129 | 0.421 | 0.852 | 0.218 | 1.189 |
| r6 four hops | **0.709** | 1.492 | 1.402 | 2.159 | 4.194 | 0.952 | 6.074 |
| r7 most followed by theirs | 0.090 | 0.056 | **0.029** | 0.182 | 0.355 | 0.150 | 0.663 |
| r8 triangles | 0.042 | 0.042 | **0.021** | 0.163 | 0.362 | 0.156 | 0.552 |
| r9 shortest path | **0.180** | 0.577 | 0.587 | 0.841 | 1.508 | 0.256 | 3.304 |

| People of many follows | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Neo4j | Dgraph |
|---|---:|---:|---:|---:|---:|---:|---:|
| r1 one person | 0.017 | 0.022 | **0.002** | 0.059 | 0.053 | 0.106 | 0.378 |
| r2 ten newest | 0.029 | 0.042 | **0.012** | 0.090 | 0.183 | 0.136 | 0.855 |
| r3 follower count | 0.023 | 0.062 | **0.021** | 0.188 | 0.145 | 0.097 | 0.587 |
| r4 two hops | **0.718** | 1.282 | 1.230 | 1.859 | 3.629 | 0.943 | 5.583 |
| r5 three hops | 5.747 | 10.127 | 10.954 | 11.516 | 28.853 | **5.426** | 22.557 |
| r6 four hops | 25.601 | 52.358 | 56.056 | 52.803 | 125.220 | **20.654** | 95.161 |
| r7 most followed by theirs | **0.695** | 1.573 | 1.453 | 2.005 | 4.305 | 2.227 | 9.569 |
| r8 triangles | **0.942** | 0.985 | 1.153 | 1.824 | 5.197 | 1.340 | 6.165 |
| r9 shortest path | **0.216** | 14.792 | 22.269 | 0.579 | 1.133 | 0.283 | 23.729 |

![Reads about people of many follows](benchmarks/graph/reads-many.svg)

- **SQLite is a library in the client's own process.** It pays no round trip,
  which is most of the time of the small reads. Read it as a floor for them,
  not as a rival for an application that talks to a server.
- **r7 for people of few follows** is the one read where PostgreSQL is clearly
  ahead, by 1.6 times. r8 is level.
- **Neo4j's r5 for people of many follows is level with Owl's**: the rounds of
  the two overlap.
- **The shortest path** is the widest lead: 68 times over PostgreSQL and 1.3
  over Neo4j for people of many follows.

## Writes

Rows a second from one client, on disk before the client is told.

| Rows a second | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Neo4j | Dgraph |
|---|---:|---:|---:|---:|---:|---:|---:|
| Follow | **3,000** | 2,949 | 2,380 | 1,360 | 2,637 | 1,795 | 251 |
| Unfollow | 3,032 | **3,126** | 2,449 | 1,798 | 2,735 | 1,888 | 249 |
| Change a person | **3,173** | 3,123 | 2,696 | 1,155 | 2,725 | 2,376 | 287 |
| Follow, 100 to a commit | 41,067 | 50,296 | 28,844 | 7,027 | **65,049** | 25,640 | 14,079 |
| Unfollow, 100 | 49,758 | **130,570** | 30,474 | 6,361 | 51,391 | 25,450 | 10,884 |
| Change, 100 | 53,121 | **95,062** | 59,848 | 2,914 | 45,966 | 72,830 | 16,727 |

![Rows written a second by one client](benchmarks/graph/writes.svg)

**MongoDB's 100 changes are one request but not one commit**: a crash may keep
some of them. The others keep all or none. As follows it is
still the fastest here at following 100, 1.6 times Owl.

Relaxed, which answers before the disk has the write. Owl has no such setting
and none was found for Neo4j:

| A second | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Dgraph |
|---|---:|---:|---:|---:|---:|
| Follow | 23,285 | 28,537 | 2,883 | 16,132 | 1,132 |
| Unfollow | 38,312 | 32,353 | 5,605 | 16,420 | 923 |
| Change a person | 32,014 | 106,259 | 2,607 | 16,297 | 1,129 |
| Follow, 100 to a commit | 60,323 | 37,345 | 7,466 | 102,580 | 35,587 |
| Unfollow, 100 | 144,895 | 38,882 | 4,499 | 74,997 | 14,836 |
| Change, 100 | 135,385 | 154,013 | 3,218 | 63,092 | 40,699 |
| 31% writes, 64 clients | 50,030 | 18,176 | 13,853 | 15,731 | 8,447 |
| Writes only, 64 clients | 41,758 | 6,186 | 7,391 | 28,387 | 6,382 |

Owl with every write on disk serves 47,923 requests a second at 64 clients
and 31% writes. PostgreSQL relaxed serves 50,030.

## Reads and writes together

Requests a second, durable. Of the reads a quarter are r1, half r2, and the
rest r3 and r4, about anybody. Of the writes 35% follow, 35% unfollow and 30%
change a person, one to a commit.

| Requests a second | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Neo4j | Dgraph |
|---|---:|---:|---:|---:|---:|---:|---:|
| Reads only, 1 client | 31,988 | 20,681 | **82,096** | 13,511 | 6,873 | 8,034 | 498 |
| Reads only, 8 clients | 90,399 | 60,198 | **181,076** | 31,565 | 17,679 | 16,803 | 2,943 |
| Reads only, 64 clients | 80,693 | 46,277 | **156,662** | 27,413 | 15,692 | 20,291 | 7,947 |
| 0.2% writes, 1 client | 27,125 | 23,116 | **75,911** | 11,779 | 6,216 | 7,498 | 628 |
| 0.2% writes, 8 clients | 68,691 | 66,978 | **108,192** | 27,872 | 16,677 | 16,498 | 3,158 |
| 0.2% writes, 64 clients | 71,357 | 51,191 | **109,911** | 24,691 | 14,995 | 18,515 | 7,144 |
| 31% writes, 1 client | 7,570 | **7,740** | 7,222 | 3,349 | 3,799 | 3,765 | 369 |
| 31% writes, 8 clients | **28,706** | 26,599 | 6,416 | 11,318 | 13,222 | 10,852 | 1,617 |
| 31% writes, 64 clients | **47,923** | 33,533 | 5,322 | 13,119 | 15,694 | 14,427 | 5,045 |
| Writes only, 1 client | 3,017 | **3,073** | 2,514 | 1,395 | 2,644 | 1,910 | 220 |
| Writes only, 8 clients | **14,094** | 13,925 | 2,017 | 4,969 | 11,548 | 6,255 | 977 |
| Writes only, 64 clients | 32,319 | **35,259** | 1,757 | 6,503 | 23,527 | 11,833 | 3,515 |

![Requests a second, reads and writes mixed](benchmarks/graph/mixes.svg)

SQLite has one writer at a time and a flush for each, so more clients do not
make it write more. The others share a flush among clients who write together.

## The four questions

**1. Does Owl follow relationships faster than databases that join, and does
the lead grow with each hop?** Faster, yes, except that SQLite is ahead at two
hops for people of few follows. The lead hardly grows: over PostgreSQL it is
1.5, 2.0 and 2.1 times at two, three and four hops for few follows, and 1.8, 1.8
and 2.0 for many.

**2. How close is Owl to Neo4j and Dgraph?** Ahead of Neo4j on 16 of 18 reads,
level on one and 1.2 times behind on one. Neo4j gains as a walk grows: Owl spends
less on each query and more on each follow. Dgraph takes at least 3.7 times as
long as Owl on every read.

**3. What does adding a relationship cost?** In the middle case 0.29 ms in SQLite,
0.33 in Owl and PostgreSQL, 0.34 in MongoDB as follows, 0.49 in Neo4j, 0.60 in
MongoDB as lists and 4.0 in Dgraph. Each flushes before it answers, which was
[measured at the disk](benchmarks/graph/durability.txt).

**4. Do graph reads slow down while others write?** In Owl, yes, most of all at 8 clients:

| Two hops, median ms | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows | Neo4j | Dgraph |
|---|---:|---:|---:|---:|---:|---:|---:|
| 8 clients, reads only | 0.114 | 0.399 | 0.098 | 0.532 | 0.861 | 0.480 | 2.890 |
| 8 clients, 0.2% writes | 0.144 | 0.343 | 0.140 | 0.591 | 0.919 | 0.487 | 2.782 |
| 8 clients, 31% writes | 0.333 | 0.412 | 0.067 | 0.540 | 0.922 | 0.471 | 4.291 |
| 64 clients, reads only | 0.815 | 1.730 | 0.230 | 4.277 | 5.306 | 3.019 | 7.152 |
| 64 clients, 0.2% writes | 0.843 | 1.427 | 0.157 | 4.757 | 5.582 | 3.271 | 8.219 |
| 64 clients, 31% writes | 0.907 | 1.110 | 0.087 | 5.964 | 5.721 | 2.855 | 10.642 |

Owl's two hops take 2.9 times as long at 8 clients with 31% writes, and are
still ahead of every server here. Nobody else's slow by more than half. SQLite's
get faster, because its clients are mostly waiting to write and leave the
processor to the few who read.

## Expected and found

What the plan said before anything was timed:

| Expected | Found |
|---|---|
| Ahead of PostgreSQL, MongoDB and SQLite from two hops on | So, but for SQLite at two hops from few follows |
| By more with each hop | Not so |
| About level on r1 and r2 | So with PostgreSQL. SQLite is far ahead, MongoDB 2.5 times or more behind |
| Ahead of Neo4j and Dgraph on r1 to r3 | So, by 4 times or more |
| Ahead of Neo4j and Dgraph on writes | So, but for changing 100 people at once, where Neo4j is 1.4 times faster |
| Unsure of r4 to r8 | Ahead of Neo4j but for long walks from people of many follows |
| Behind Neo4j on the shortest path | Was, by hundreds of times. Now ahead by 1.3 to 1.4 |

## How each was set up

The machine is an Intel i7-1185G7, four cores and eight threads, with 30 GiB of
memory and a consumer NVMe disk (ext4), on Linux 7.0, plugged in. Transparent
huge pages are `always`, their defrag `defer+madvise`, and swappiness is 1. The
clients run on the same machine. One system is asked at a time, though the others stay
loaded and idle.

Each server's script holds its whole configuration. What it does not name is
the system's own default.

| System | Settings | Kept in |
|---|---|---|
| Owl, commit `1587214` | None but its addresses. It has no durability setting: a commit is on disk before it answers | [wire.rs](../apps/storefront/src/wire.rs) |
| PostgreSQL 18.7 | `shared_buffers=8GB`, `effective_cache_size=20GB`, `work_mem=64MB`, `random_page_cost=1.1`, `max_parallel_workers_per_gather=4`, `jit=off`. Relaxed: `synchronous_commit=off` | [postgres.sh](../apps/graphbench/servers/postgres.sh) |
| SQLite 3.46.0 | Write-ahead log, `synchronous=FULL`, `foreign_keys=ON`, `mmap_size` 2 GB, `cache_size` 64 MB, `temp_store=MEMORY`, `wal_autocheckpoint=4000`, its count of memory in use off. Writers queue in order. Relaxed: `synchronous=NORMAL` | [sqlite.rs](../apps/graphbench/src/sqlite.rs) |
| MongoDB 9.0.9 | `--wiredTigerCacheSizeGB 8`, `GLIBC_TUNABLES=glibc.pthread.rseq=0`, write concern `w: 1, j: true`. Relaxed: `j: false` | [mongodb.sh](../apps/graphbench/servers/mongodb.sh) |
| Neo4j Community 2026.11.0, Java 21 | Heap 6 GB, page cache 8 GB, HTTP, sign-in, usage reports, fleet management and the watching of its own files off | [neo4j.sh](../apps/graphbench/servers/neo4j.sh) |
| Dgraph 25.5.2 | One Zero and one Alpha, `--survive filesystem`, cache 8,192 MB, reports off. Relaxed: `--survive process`, its default, and best-effort reads | [dgraph.sh](../apps/graphbench/servers/dgraph.sh) |

How each keeps the graph:

| System | A person | A follow | Kept in |
|---|---|---|---|
| Owl | a row, its id text | a row with two references, whose id is the pair, and an index on follower and time | [schema.oql](../apps/graphbench/schema.oql) |
| PostgreSQL | a row, its id a whole number | a row keyed by the pair, an index the other way and one on follower and time, foreign keys | [schema.pg.sql](../apps/graphbench/schema.pg.sql), [indexes.pg.sql](../apps/graphbench/indexes.pg.sql) |
| SQLite | the same | the same, kept in the key's own index | [schema.sqlite.sql](../apps/graphbench/schema.sqlite.sql), [indexes.sqlite.sql](../apps/graphbench/indexes.sqlite.sql) |
| MongoDB lists | a document | an entry in the follower's list with a copy of the followed's name, and an index the other way | [mongo.rs](../apps/graphbench/src/mongo.rs) |
| MongoDB follows | a document | a document whose id is the pair, and an index each way | [mongo.rs](../apps/graphbench/src/mongo.rs) |
| Neo4j | a node, unique by id | a relationship with its time and the follower's id, and an index on those two | [neo4j.rs](../apps/graphbench/src/neo4j.rs) |
| Dgraph | a node whose uid is the id | an edge with `@reverse`, its time a facet | [dgraph.rs](../apps/graphbench/src/dgraph.rs) |

Every query is in [queries/](../apps/graphbench/queries), but for MongoDB's, in
`mongo.rs`, and Owl's changes of 100, in
[writes.rs](../apps/graphbench/src/writes.rs). Owl, PostgreSQL, Neo4j and
MongoDB are asked over their own binary protocols and Dgraph over gRPC. Owl's
changes of 100 people are 100 statements sent and committed together. For the
tables here they went as one script over HTTP.

To do it again, with the machine left alone for about an hour and a quarter:

```bash
cargo build --release -p owl-server -p graphbench
```

```bash
target/release/graphbench durability > docs/benchmarks/graph/durability.txt 2>&1
```

```bash
target/release/graphbench reads --checks 20 --rounds 3 --time 300 > docs/benchmarks/graph/reads.txt 2>&1
```

```bash
target/release/graphbench writes --rounds 3 --time 2000 > docs/benchmarks/graph/writes.txt 2>&1
```

```bash
target/release/graphbench writes --rounds 3 --time 2000 --systems dgraph --dgraph-relaxed > docs/benchmarks/graph/dgraph-relaxed.txt 2>&1
```

```bash
tools/graph_report/report.py
```

## How far to trust it

- **All answers were alike**, for forty askings of each read in every form, and
  every system held what it was told once loaded, once warm and at the end.
- **It is a laptop**, and it slows as it heats. The fastest core ran at 3.1 to 3.8
  GHz between systems in the reads. Differences under a fifth mean little unless
  the rounds agree, and some rounds are far apart: Owl's reads at 8 clients
  ran from 57,695 to 96,919 a second, and PostgreSQL's 100 unfollows from 65,809
  to 155,968 rows.
- **The clients share the processor with the server**, so figures at 64 clients
  are of both.
- **Everything fits in memory.** Nothing here says how any of them reads from
  disk.
- **Owl's ids are text, and the others' are whole numbers.** That makes Owl's keys
  longer than theirs. What it costs was not measured.
- **PostgreSQL's log and checkpoint settings are its defaults**, and were not
  tried otherwise.
- **MongoDB and Dgraph do not check** that the people of a follow exist. The
  others do.
- **Neo4j is the Community edition**, whose runtime Neo4j says is slower than
  Enterprise's.
- **Dgraph is made for clusters**, and runs two processes on one machine here. Its
  durable setting flushed even while it only read, for reasons not found, so
  its durable reads in the mixes may not be its best.
- **Dgraph relaxed was a run of its own**, on a slower clock: 2.7 GHz.
- **With 0.2% writes at 64 clients a SQLite write takes 198 ms** in the middle case.
  Why was not traced.

## What Owl should fix

In the order to take them: by how much is lost, and how often an application
would meet it.

**1. The work for each row of a large commit.** Owl is behind PostgreSQL by 1.2
times for follows, 1.8 for changes and 2.6 for unfollows. The flush is not the
reason, for both flush once. Beyond what a commit of one row takes, each row costs:

| µs a row | Owl | PostgreSQL |
|---|---:|---:|
| Follow | 20 | 16 |
| Unfollow | 16 | 3.5 |
| Change a person | 15 | 6 |

Larger commits do not help: the benchmark loads Owl with 5,000 rows to a commit,
without the server, and makes some 47,000 rows a second. That takes 11.6 s, tidying
up included, where PostgreSQL's `COPY` and its indexes take 1.4. So one fix may
serve both bulk writes and loading.

A profile taken since shows no one thing to blame. Of the processor time of the
thread that answers the client, for 100 rows to a commit:

| Share of the time | Follow | Unfollow |
|---|---:|---:|
| Finding rows by their text id | 30% | 26% |
| Keeping the index of references | 13% | 18% |
| Copying the statement's values into it | 10% | 4% |
| Writing out the rows the statement returns | 5% | 6% |

- **The same id was looked up again and again.** A follow's own id was looked up
  three times and an unfollow's four: by the statement, by the plan of the commit
  and by the row count. Each of a follow's two references was looked up twice.
  Most of a lookup is spent searching ordered maps of text.

  *Done since:* each is now looked up once and the answer kept for the commit,
  which is refused if another commit has changed the row. In three turns each
  with the server before it, follows rose from 41,106 to 45,460 rows a second,
  and unfollows from 49,597 to 52,648. Changes, commits of one row and
  mixed loads stayed as they were. The tables above are from before.
- **The index of references was kept by the committing thread**, while other
  indexes were handed to helper threads.

  *Done since:* it is handed over too. Helpers now take work 64 changes at a time
  and leave when there is none, where they used to wait for more. On a smaller
  graph of 13,000 people, in two turns each with the server before it, follows
  rose from 50,159 to 53,049 rows a second and unfollows from 61,727 to 71,884.
  Changes, commits of one row and mixed loads stayed level.
- **The rows written are always sent back**, whether or not the client wants them.
- **Changing 100 people** spends 25% of its time reading the script's text, which
  is the next.

**2. Several statements as one commit over the binary protocol.** Its batch of
writes makes a commit, and a flush, of each: 3,400 rows a second in the plan's
step 5, where one commit made 40,000. An application that writes an order and its lines
has to use HTTP instead. Beside it, OQL has no statement that gives many rows a
different value each, as PostgreSQL's `UPDATE .. FROM` and Cypher's `UNWIND` do.

*Done since:* a new message, `EXEC_TRANSACTION`, runs several prepared statements
and commits them together or not at all. The benchmark now changes 100 people with
it, where it sent a script over HTTP. On 13,000 people, in three turns each, that
went from 63,040 to 82,281 rows a second (31%). The tables above are from before.
The statement that gives many rows a different value each is still to be made.

**3. Many writers at once.** At 64 clients who only write, Owl makes 32,319 commits a
second and PostgreSQL 35,259. Owl spends less processor time on each, 153 µs
against 202, but keeps only about 5 of the 8 threads busy where PostgreSQL keeps
7. So its writers are waiting for something, and there is room to pass
PostgreSQL.

*Traced since,* on 13,000 people: they wait for each other. One thread at a time
orders a group of commits and applies it, which takes 22 µs a commit and so
allows some 45,000 a second at the very most. Of that, 4.4 µs are ordering, 12
are changing the rows and indexes, and 5 are letting the state go. The state is
held for writing 70% of the time, and a write takes it to read six times, so
dozens of threads are asleep on it when it is let go. Waking them costs the
committing thread its core while it still holds the commit lock: told not to let
woken threads push others off (`chrt -b 0`), Linux halves the 5 µs, and commits
rise by about 7%, in two noisy turns each. The disk is not what they wait for:
a flush covers 24 commits, and the disk is busy 38% of the time.

*Done since:* schemas, the list of indexes and the stored functions are read from
a shared copy of the catalog, not under the state lock, so a write takes the
state 3.1 times where it took it 6.2. On the same graph, by the middle of three
turns each, 8 clients with 31% writes went from 31,658 to 41,320 requests a second,
and 64 clients who only write from 46,418 to 48,987 commits. The 64 still wait as
long in all: the times left are for rows, and the first of them waits out the
hold. That will not change while reads and the applying of commits share a lock.

**4. Reads beside writes.** Two hops go from 0.114 to 0.333 ms at 8 clients with 31%
writes. With 0.2% writes at 64 clients, the slowest 1% of reads go from 2.7 to 5.7
ms, where PostgreSQL's do not rise. The likely cause of the first, not traced:
an answer that used a commit not yet on disk waits for the flush.

**5. The cost of each follow in a long walk.** Four hops from people of many follows
take 25.6 ms against Neo4j's 20.7. Each follow checks that the person it
leads to is still there; the walk could check only those it has not reached.

**6. r7 for people of few follows**, 0.090 ms against PostgreSQL's 0.056.

**7. `explain()` does not say** when a list on a reference is answered by looking
rows up. It costs no time, but hides why a query is fast or slow.

Not on the list: catching SQLite on r1 to r3. What is left there is the
round trip, which an application that talks to a server pays anyway.
