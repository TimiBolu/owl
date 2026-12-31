# Graph benchmark plan

How Owl does on following relationships, beside Neo4j and Dgraph, which are
built for it, and PostgreSQL, MongoDB and SQLite, which join or look up.

Status: all seven steps are done, in `apps/graphbench`. [The report](GRAPH_BENCHMARK.md)
has the figures to go by, all from one run. Those below are of each step as it
was done.

## What it has to answer

1. Does Owl follow relationships faster than databases that join, and does
   the lead grow with each hop?
2. How close is Owl to Neo4j and Dgraph on their own ground?
3. What does adding a relationship cost in each, when it is on disk before
   the client is told?
4. Do graph reads slow down while others write? Owl's readers wait while
   commits are applied, so this decides how much that is worth fixing.

`apps/gauntlet/neo4j` already compares 18 queries with Neo4j 5, but over
HTTP, one client at a time, with no writes. It stays as a check on answers.

## The data

People who follow people, as in LinkBench and Facebook's TAO: 50,000 people
and 500,000 follows, each with a time. Most people have a few followers and
a few have thousands, since the few are where graph queries become slow.
That is 550,000 rows, under the million that needs asking for.

| System | A follow is |
|---|---|
| Owl | a row with two references, `from` and `to` |
| Neo4j | a relationship with a property |
| Dgraph | an edge with `@reverse` and a facet for the time |
| PostgreSQL, SQLite | a row in a join table, with an index each way |
| MongoDB | an entry in the follower's list, or a document with an index each way: both are shown |

Each gets the model, indexes and prepared queries its own users would write.
Where a system has a second sensible model, such as a list of references on
the person in Owl or MongoDB, it is tried once and the faster is used. MongoDB
had no one faster model, so step 6 shows two.

## What is timed

**Reads**, each for a person of few follows and one of many:

| | Question |
|---|---|
| r1 | One person by id |
| r2 | The ten newest they follow |
| r3 | How many follow them (the reverse) |
| r4–r6 | How many distinct people are within two, three and four hops |
| r7 | People followed by those they follow, by how many, the first ten |
| r8 | Follows among the people they follow (triangles) |
| r9 | The shortest path between two people |

**Writes**: follow, unfollow, change a person; one to a commit, and 100 to a
commit.

**Mixes**: reads only, 0.2% writes (TAO's), 31% writes (LinkBench's), and
writes only, at 1, 8 and 64 clients.

## What to expect

Written down first, so that the result can prove it wrong.

- **Ahead of PostgreSQL, MongoDB and SQLite** from two hops on, by more with
  each hop. About level on r1 and r2.
- **Ahead of Neo4j and Dgraph** on r1 to r3 and on writes.
- **Unsure** on r4 to r8. Owl's follow is a row between two references, so
  a hop is two steps; a Neo4j relationship is one.
- **Behind Neo4j on r9.** It searches from both ends and stops when they
  meet. Owl's `walk` has no such search, and would visit everyone in reach.

## Fairness

- **Durability is measured, not assumed.** One client writing alone cannot
  pass about 3,900 commits a second on this disk if each is flushed. Any
  system that does is not flushing.
- **Dgraph does not flush by default.** Its `survive` option is `process`,
  which its own help says may lose data if the machine stops. It is run with
  `filesystem` beside the others, and with its default as a second figure.
- **Neo4j's manual does not say when a commit is flushed**, as far as could
  be found, so the check above decides. It flushes once for every commit.
- **Two columns**: every commit on disk, and each system's relaxed setting.
- **Native programs on one file system**, not containers, and one server
  asked at a time, with the same memory allowed to each.
- **Each speaks its own binary protocol**: Bolt for Neo4j, gRPC for Dgraph.
- **Neo4j is the Community edition**, whose runtime Neo4j says is slower
  than Enterprise's. That is stated beside the figures.
- **Dgraph is made for clusters** and runs two processes here. Also stated.
- **Warm-up is long enough for Java** to compile: until two readings agree.
- **Answers are compared before anything is timed.** A query whose answers
  differ is not timed.
- **Rounds alternate** and the clock speed is recorded, since this laptop
  slows by up to a third as it heats.

## Steps

Each ends with something to look at.

1. **Install and check durability.** Neo4j, Dgraph and Java, unpacked under
   `target/bench`. Commits a second from one client for all six systems.
2. **The data and Owl against PostgreSQL.** A new `apps/graphbench` with the
   generator, both clients, and matching answers. This already answers
   question 1, and shows Owl's own slow spots first.
3. **Neo4j and Dgraph**: models, clients, matching answers.
4. **Reads**, all systems, r1 to r9.
5. **Writes and mixes**, durable and relaxed.
6. **MongoDB and SQLite**, reads and writes.
7. **The report**, with every configuration file, and what Owl should fix.

The LDBC social network benchmark comes after, if at all: its queries would
have to be written anew for Owl and Dgraph, which is more work than the rest
together, and steps 2 to 5 answer the questions above without it.

## Step 1: who flushes

One client adding one person to a commit, 2026-12-30, on the laptop's own
disk. The disk's own count of flushes is beside each.

| System | Commits/s | Median | Flushes a commit | Relaxed, commits/s |
|---|---:|---:|---:|---:|
| Owl | 3,257 | 0.30 ms | 1 | has no such setting |
| PostgreSQL 18 | 3,156 | 0.31 ms | 1 | 36,817 |
| MongoDB 9.0.9 | 2,868 | 0.33 ms | 1 | 17,949 |
| SQLite, no network | 2,563 | 0.27 ms | 1 | 60,164 |
| Neo4j 2026.11 | 2,178 | 0.44 ms | 1 | none found |
| Dgraph 25.5.2 | 186 | 5.20 ms | 19 | 932 |

- Every system's durable setting does flush before it answers, so the durable
  figures of the later steps can be set side by side.
- Every relaxed setting does not flush: the disk counted none.
- Dgraph's 19 are its own. A trace shows it syncing its Raft log, that log's
  index, its value log and its memory table, each several times a commit. It
  looks the id up in the same request, as is usual there to keep it unique.
- Neo4j was 1,891 through the community's Rust client, which makes a second
  round trip for each query. The figure above is from step 4's own client.
- Neo4j had 25 seconds to warm up; with three it made 448 commits a second.
- One run of five seconds each, so differences of a few percent mean nothing.

Repeat it with
`cargo build --release -p owl-server -p graphbench && target/release/graphbench durability`.

## Step 2: Owl and PostgreSQL

One client, 2026-12-30. Milliseconds, the median of three rounds' medians,
over a hundred people each. Every way of writing a read in `queries/` is
timed, and the faster one stands for each system. Answers matched for 40
askings of each read before timing.

| | Few follows: Owl | PostgreSQL | Owl is | Many follows: Owl | PostgreSQL | Owl is |
|---|---:|---:|---|---:|---:|---|
| r1 one person | 0.014 | 0.018 | 1.3x faster | 0.017 | 0.022 | 1.3x faster |
| r2 ten newest | 0.026 | 0.032 | 1.2x faster | 0.147 | 0.043 | 3.4x slower |
| r3 follower count | 0.021 | 0.030 | 1.4x faster | 0.199 | 0.067 | 3.0x slower |
| r4 two hops | 0.030 | 0.061 | 2.0x faster | 0.706 | 1.888 | 2.7x faster |
| r5 three hops | 0.099 | 0.342 | 3.5x faster | 5.237 | 13.418 | 2.6x faster |
| r6 four hops | 0.692 | 2.076 | 3.0x faster | 24.100 | 59.136 | 2.5x faster |
| r7 whom theirs follow | 0.102 | 0.059 | 1.7x slower | 5.140 | 1.646 | 3.1x slower |
| r8 triangles | 0.107 | 0.046 | 2.3x slower | 5.406 | 1.006 | 5.4x slower |
| r9 shortest path | 65.784 | 0.601 | 109x slower | 123.676 | 15.234 | 8.1x slower |

Against what was expected: the hops are won, but the lead stays at two to
three and a half times and does not grow with each hop. Losing r7 and r8 to
a database that joins was not foreseen, nor was r2 and r3 for people of many
follows. r9 was.

What Owl should fix, from this:

1. **Sorting by a reference did nothing.** `.sort { .followed }` left the
   rows as they were, `desc` or not, and gave no error. Fixed: it sorts by
   the id of the row referred to. So do `min` and `max`, which gave the
   first reference met, and `<` and `>`, which matched nothing.
2. **A path between two people is not searched as one.** Fixed after step 4.
   `walk` reached everyone within six hops and made a row of each before the
   filter looked for one. PostgreSQL's fast way starts from both ends; asked from one end
   it takes 28.7 ms and 22.1 ms, and Owl is behind that too.
3. **`in` with a query inside is slow for many rows**: r8 so written takes
   184.7 ms, and 5.4 ms with `exists`. Fixed after step 4.
4. **Counting followers copies every follow.** A profile of r3 is mostly
   cloning rows whose number is all that is wanted. Fixed after step 4.
5. **r2 grows with how many a person follows**, though the index on follower
   and time holds the ten newest together. Not yet traced.
6. **r7** groups whole rows where one field is read. Fixed after step 4.

Repeat it with
`cargo build --release -p owl-server -p graphbench && target/release/graphbench reads`.

## Step 3: Neo4j and Dgraph answer alike

2026-12-30. All nine reads, in every form in `queries/`, gave the same
answers on Owl, PostgreSQL, Neo4j and Dgraph for 40 askings each on the full
graph. Owl with Neo4j, and Owl with Dgraph, also agreed on a sparse graph of
5,000 people, where some have no path between them.

| | Neo4j | Dgraph |
|---|---|---|
| A person | a node found by a unique `id` | a node whose uid is the id, so no index is needed |
| A follow | a relationship with its time | an edge with `@reverse`, its time a facet |
| Protocol | Bolt | gRPC, reading the latest commit |
| Two to four hops | `*1..n`, counted distinct | nested blocks, or `@recurse` |
| Shortest path | `shortestPath`, or `SHORTEST 1` | `shortest`, or three hops from each end |

- **Dgraph cannot break ties in r7.** It sorts by a computed count and by
  nothing after it. Its ten are checked against the graph instead: the same
  counts, for different people, each the true one.
- **One short round was timed, without warming up**, to see that no form was
  hopeless. It is not a result. It showed Dgraph's own `shortest` taking 150
  ms, so a form that starts from both ends was written: 4 ms and 32 ms.

Repeat it with
`target/release/graphbench reads --rounds 0 --checks 20`, and `--systems
owl,dgraph` for some of them.

## Step 4: the reads

One client, 2026-12-30, on the charger. Milliseconds, the median of the
rounds' medians, over a hundred people each. Every form in `queries/` was
timed, and the fastest stands for each system. r2 and r3 are from a second
run of five rounds, the rest from one of three.

| People of few follows | Owl | PostgreSQL | Neo4j | Dgraph |
|---|---:|---:|---:|---:|
| r1 one person | **0.017** | 0.022 | 0.092 | 0.380 |
| r2 ten newest | **0.028** | 0.035 | 0.114 | 0.511 |
| r3 follower count | **0.020** | 0.025 | 0.102 | 0.378 |
| r4 two hops | **0.029** | 0.063 | 0.128 | 0.544 |
| r5 three hops | **0.094** | 0.296 | 0.205 | 1.255 |
| r6 four hops | **0.681** | 2.053 | 0.842 | 6.181 |
| r7 whom theirs follow | 0.098 | **0.056** | 0.153 | 0.645 |
| r8 triangles | 0.101 | **0.043** | 0.122 | 0.565 |
| r9 shortest path | 64.681 | 0.614 | **0.242** | 4.062 |

| People of many follows | Owl | PostgreSQL | Neo4j | Dgraph |
|---|---:|---:|---:|---:|
| r1 one person | **0.016** | 0.022 | 0.091 | 0.385 |
| r2 ten newest | 0.126 | **0.044** | 0.144 | 0.864 |
| r3 follower count | 0.131 | **0.065** | 0.093 | 0.596 |
| r4 two hops | **0.674** | 1.939 | 0.987 | 6.536 |
| r5 three hops | **4.794** | 13.047 | 4.969 | 21.880 |
| r6 four hops | 23.155 | 57.918 | **18.356** | 93.301 |
| r7 whom theirs follow | 5.141 | **1.619** | 1.968 | 8.586 |
| r8 triangles | 5.423 | **1.004** | 1.126 | 5.227 |
| r9 shortest path | 119.323 | 14.800 | **0.226** | 24.148 |

Against what was expected:

- **Ahead of PostgreSQL on hops**, by two to three and a half times. As in
  step 2, the lead does not grow with each hop.
- **Ahead of Neo4j on r1 to r3 only for people of few follows.** For people
  of many, r2 is level and r3 is lost.
- **Hops against Neo4j**: ahead while few people are reached, level at three
  hops from people of many follows, and 1.3 times behind at four. Neo4j gains
  as the walk grows, so Owl spends more on each follow and less on each
  query.
- **Behind on r7 and r8** against PostgreSQL everywhere, and against Neo4j
  for people of many follows, by 2.6 and 4.8 times.
- **Behind Neo4j on r9**, as foreseen, but by some 270 and 530 times.
- **Dgraph is behind Owl on all but r9**, and level on r8 for people of many
  follows.

How far to trust them:

- **Small reads measure the server's front as much as its store.** A query
  that finds one person takes Neo4j 0.09 ms and Dgraph 0.38 ms.
- **Relaxed, Dgraph** answers r1 in 0.22 ms and r3 in 0.20 ms, about 0.17 ms
  less, which is what asking Zero for a timestamp costs. Long reads gain
  nothing. The others have no such reads.
- **Neo4j is given its follower's id on each follow, with an index** on that
  and the time. Without them r2 for people of many follows took 2.46 ms. It
  is one more index to keep in step 5.
- **Neo4j is asked by a small client of its own** in `src/bolt.rs`, as Owl
  is. The community's made a second round trip for each query.
- **Everybody was warm**: each system was asked every read over and over
  until it got no faster, which took Neo4j 45 seconds and Dgraph 156.
- **The clock differed.** The fastest core ran at a median of 3.7 GHz for
  Owl, 3.6 for PostgreSQL, 3.5 for Neo4j and 3.1 for Dgraph, which spreads
  its work over more cores. Differences under a fifth mean little.
- Neo4j is the Community edition, and Dgraph is made for clusters.

### r9 since then

A walk of which one row is wanted, `.walk(.path).where { .id == "b" }`, is
now searched from both ends. Five rounds, the same evening:

| r9 shortest path | Owl before | Owl | PostgreSQL | Neo4j |
|---|---:|---:|---:|---:|
| Few follows | 64.681 | **0.230** | 0.610 | 0.316 |
| Many follows | 119.323 | 0.302 | 14.496 | **0.257** |

That is level with Neo4j: the rounds of the two overlap for few follows, and
are close for many. The row, its depth and its `_path` are those the whole walk
gives. It is not used for `routes`, in a transaction that has written, when
the starting row is named after the walk, or for a relationship called by its
collection's name, which may be through any field.

### r7, r8 and r3 since then

- **Steps are taken by reference.** `.following.followed.following` read
  every row on the way. Now only the rows it ends at are read.
- **Rows alike are asked once.** When only the person a follow leads to
  bears on a count or a group, follows of the same person are counted
  together, and none is read. Of groups sorted by their count and cut short,
  those too small to be kept are not made.
- **`in` a query looks the row up in a set** made once. It compared each row
  with every row of the query, copying them all each time.
- **`.followers.count()` counts references** and reads no follow.

Three rounds of each, with the faster form of each query:

| ms | Owl, few | PostgreSQL | Neo4j | Owl, many | PostgreSQL | Neo4j |
|---|---:|---:|---:|---:|---:|---:|
| r1 one person | **0.018** | 0.022 | 0.092 | **0.016** | 0.022 | 0.118 |
| r2 ten newest | **0.028** | 0.035 | 0.114 | 0.144 | **0.042** | 0.136 |
| r3 how many follow | **0.018** | 0.025 | 0.093 | **0.024** | 0.063 | 0.094 |
| r4 two hops | **0.030** | 0.059 | 0.118 | **0.743** | 1.744 | 1.066 |
| r5 three hops | **0.097** | 0.303 | 0.219 | 5.331 | 12.658 | **5.158** |
| r6 four hops | **0.712** | 1.847 | 1.010 | 24.941 | 56.990 | **19.956** |
| r7 whom theirs follow | 0.092 | **0.057** | 0.158 | **0.681** | 1.522 | 2.272 |
| r8 triangles | 0.042 | 0.042 | 0.117 | **0.870** | 0.983 | 1.318 |
| r9 shortest path | **0.179** | 0.618 | 0.261 | **0.211** | 14.275 | 0.259 |

r8 written with `in` took about 187 ms for people of many follows, and is now
the faster form. Written with `exists` it takes about 4.6 ms. Dgraph was not
asked again.

r2 for people of many follows is some 7% slower than before this change
(0.121 to 0.131 ms, turn about). It takes the same route as it did, and the
likely cause is how the compiler laid the code out.

**Why r6 took 32 ms asked alone and 25 ms after r7 or r8.** Each follow in a
walk checks that the person it leads to is still there, which is slower until
that person's row is held in memory. The other reads had brought them in.
Remembering the answers within a step took r6 alone to 26.6 ms but seemed to
slow it for people of few follows, so it was taken out. The walk already keeps
the people it has reached, and could check only the new ones.

**A fault found here, since fixed.** `nodes.where { .id in links.where { .from
== $p1 }.to }` found nothing when `$p1` was bound, and the right rows when the
id was written in. Binding a value rewrote the query, and a nested query that
ends in a step gave copies of rows where a path gives references. `contains`,
`==` and a query given a name first did the same. Bound, named and written-out
queries are now held to one answer by `tests/bound_values_test.rs`.

What Owl should fix next: the cost of each follow in a long walk, then r7 for
people of few follows.

### r2 since then

r2 read and copied every follow of the person, then sorted them to keep ten.
`index(.follower, .at)` holds the ten side by side, so now only they are read,
with any that tie with the last. It serves a step from one row
(`.following.sort { .at desc }.limit(10)`) and the same asked of the follows
(`follows.where { .follower == $p1 }.sort { .at desc }.limit(10)`), with an
`offset` or `first()`. It is not used in a transaction that has written, for a
sort inside a `select`, or with another filter beside it.

| r2, ms | Owl before | Owl now | PostgreSQL |
|---|---:|---:|---:|
| Few follows | 0.027 | **0.025** | 0.034 |
| Many follows | 0.141 | **0.030** | 0.044 |

The faster form is now the one asked of the follows, which took 0.490 ms for
many. The step from the person takes 0.038 ms for many and 0.032 for few,
which was 0.027: looking in the index costs more than reading a handful.
The other eight reads take what they did. Neo4j and Dgraph were not asked
again.

Repeat it with `target/release/graphbench reads --checks 20`, in a quarter of
an hour, or `--only r2,r3` for some.

## Step 5: writes and mixes

2026-12-31, on the charger. Rows a second, the median of three rounds of three
seconds. "Relaxed" does not flush before it answers. Owl has no such setting,
and none was found for Neo4j.

**One client**

| | Owl | PostgreSQL | Neo4j | Dgraph | PostgreSQL relaxed | Dgraph relaxed |
|---|---:|---:|---:|---:|---:|---:|
| Follow | 2,943 | 2,947 | 1,806 | 218 | 23,145 | 1,229 |
| Unfollow | 3,053 | 3,147 | 1,863 | 219 | 41,481 | 1,139 |
| Change a person | 3,124 | 3,113 | 2,418 | 246 | 33,515 | 1,273 |
| Follow, 100 to a commit | 40,663 | **50,215** | 24,182 | 13,115 | 61,399 | 44,649 |
| Unfollow, 100 | 39,315 | **117,018** | 24,338 | 10,164 | 138,754 | 19,012 |
| Change, 100 | 49,411 | **97,037** | 72,448 | 15,324 | 134,079 | 42,651 |

**Many clients**, requests a second. A quarter of the reads are r1, half r2,
and the rest r3 and r4, about anybody. Of the writes 35% follow, 35% unfollow
and 30% change a person, one to a commit.

| | Clients | Owl | PostgreSQL | Neo4j | Dgraph | PostgreSQL relaxed | Dgraph relaxed |
|---|---:|---:|---:|---:|---:|---:|---:|
| Reads | 1 | **31,747** | 21,455 | 7,760 | 439 | 24,926 | 2,381 |
| | 8 | **90,725** | 61,220 | 17,257 | 3,047 | 61,779 | 8,712 |
| | 64 | **80,493** | 47,362 | 20,597 | 7,963 | 47,218 | 10,265 |
| 0.2% writes | 1 | **28,746** | 24,162 | 7,539 | 479 | 24,241 | 2,756 |
| | 8 | **68,289** | 51,992 | 15,440 | 3,512 | 59,041 | 8,872 |
| | 64 | **69,907** | 40,881 | 18,568 | 8,514 | 43,726 | 10,574 |
| 31% writes | 1 | 7,788 | 7,154 | 3,712 | 368 | 22,493 | 1,862 |
| | 8 | 28,920 | 28,536 | 10,945 | 1,519 | 54,776 | 6,530 |
| | 64 | **48,495** | 33,496 | 14,922 | 4,940 | 41,099 | 8,694 |
| Writes | 1 | 2,984 | 3,067 | 1,889 | 208 | 28,727 | 1,125 |
| | 8 | 14,051 | 13,566 | 6,265 | 893 | 63,149 | 4,277 |
| | 64 | 30,152 | **35,141** | 11,549 | 3,063 | 48,527 | 6,791 |

**What a follow costs when it is on disk before the client is told**: 0.33 ms
in Owl and in PostgreSQL, 0.48 in Neo4j and 4.4 in Dgraph. For the first two
that is nearly all the flush. Clients who write together share flushes in
every system: at 64 clients there is one for some 20 to 25 commits in all but
Dgraph, which makes about one for each.

**Do graph reads slow down while others write?** In Owl, some. Medians, ms:

| r4, two hops | Clients | Reads only | 0.2% writes | 31% writes |
|---|---:|---:|---:|---:|
| Owl | 8 | 0.113 | 0.144 | 0.332 |
| PostgreSQL | 8 | 0.356 | 0.455 | 0.390 |
| Neo4j | 8 | 0.468 | 0.520 | 0.459 |
| Owl | 64 | 0.829 | 0.859 | 0.923 |
| PostgreSQL | 64 | 1.653 | 1.928 | 1.720 |

- Owl's two hops take three times as long at 8 clients and 31% writes, though
  still less than the others'. Its median over all reads barely moves, 0.078
  to 0.092. The likely cause, not traced: an answer that used a commit not yet
  on disk waits for the flush, and a read of many rows meets one more often.
- At 64 clients a few writes hurt the slowest reads: with 0.2% writes Owl's
  99th percentile goes from 2.7 to 6.4 ms. PostgreSQL's goes from 6.5 to 7.9.

Against what was expected:

- **Ahead of Neo4j and Dgraph on writes, one to a commit**: by 1.3 to 1.6
  times over Neo4j for one client and 2.6 for 64, and by ten times or so over
  Dgraph.
- **Not so for 100 changes to a commit**: Neo4j changes people 1.5 times faster.
- **Level with PostgreSQL** one to a commit up to 8 clients, 14% behind at 64,
  and 1.2 to 3 times behind for 100 to a commit.

What Owl should fix, from this:

1. **`.id in [..]` read the whole collection.** A hundred ids took 122 ms of
   20,000 rows and 496 of 80,000, reading or deleting, where one `==` took
   0.07. Deleting a hundred follows this way took four seconds here. Fixed: see
   below.
2. **The binary protocol cannot make several statements one commit.** Its
   batch of writes is a commit, and a flush, for each: 3,400 rows a second
   where one commit makes 40,000. The first run here used it, and was thrown
   away for that. Unfollowing and changing 100 therefore go as a script over
   HTTP, whose text is parsed each time, which is likely part of why they are
   behind.
3. **OQL has no statement that gives many rows a different value each**, as
   PostgreSQL's `UPDATE .. FROM` and Cypher's `UNWIND` do.

How far to trust them:

- **Every system held what it was told**, compared row by row with the
  harness's own record: each follow and its time, each name, and each count of
  followers. That was checked once loaded, once warm and after the timings.
  Each client changes only what its own share of the people follow, so the
  record does not depend on who came first, but they meet at those followed.
- **Hardly a commit had to be made again**: fewer than one in 200 was refused
  by Neo4j or Dgraph for a clash.
- **Dgraph's reads are slower than in step 4**, 2.1 ms against 0.4 to 0.5, and
  in its durable setting it flushes while only reading, thousands of times a
  second. Step 4 asked about the same hundred people over and over; here it
  is anybody. Asking about everybody once beforehand did not help. Why is not
  known, so its durable reads may not be its best.
- **Dgraph does not check** that the people of a follow exist. The others do.
  Neo4j is asked with `MERGE`, so that nobody follows twice, as a key ensures
  in Owl and PostgreSQL.
- **The clients run on the same eight threads as the server**, so figures at
  64 clients are of both.
- PostgreSQL's unfollows varied the most, 1,618 to 3,185 one to a commit.
- Dgraph relaxed was a run of its own, on a slower clock: 2.8 GHz against 3.2
  to 3.5.

Repeat it with `target/release/graphbench writes`, in some 25 minutes, and
`--systems dgraph --dgraph-relaxed` for Dgraph's default setting.

### Lists of ids since then

`.id in [..]`, a list given as `$ids`, and `.id == "a" || .id == "b"` now look
each id up, and read no other row. The rows are taken in one hold of the
store's lock, so a commit is seen in all of them or in none, as in a scan.

| 100 ids, ms | Before, 20,000 rows | Before, 80,000 | Now, 20,000 | Now, 80,000 |
|---|---:|---:|---:|---:|
| Read | 122 | 496 | 0.09 | 0.09 |
| Delete | 123 | 489 | 0.9 | 1.0 |

A thousand ids take 1 ms. Unfollowing 100 to a commit is now one statement in
the benchmark, and makes 48,920 rows a second where the script made 39,315.
PostgreSQL makes 117,018. The other reads and writes take what they did.

Two filters like it read every row as well, and no longer do. With 80,000
follows and 20,000 people:

| ms | Before | Now |
|---|---:|---:|
| `people.where { .id in follows.where { .follower == "p1" }.followed }`, ten people | 127 | 0.05 |
| `follows.where { .follower in ["p1", ..] }`, ten people and their 398 follows | 72 | 0.22 |

The ids a query gives are asked for once and then looked up as a list is. A
list on a reference is answered from the rows referred to, in one hold of the
lock, so that a row a commit moves from one of them to another is seen once.
Every row is still read when a large part of the collection refers to them, when
`null` is in the list, and in a transaction that has written.

## Step 6: MongoDB and SQLite

2026-12-31, on the charger, with Owl and PostgreSQL asked again in the same
run. Everything is the median of three rounds.

**How each is set up.** SQLite is a library in the benchmark's own process,
with a write-ahead log, 4,000 pages between checkpoints, and writers who queue
in order, since it has one at a time. MongoDB is 9.0.9, asked over its own
protocol, with the graph kept in two ways, because neither was the faster at
both reading and writing:

- **Lists**: a person holds a list of whom they follow, each with a copy of
  their name. A change of name changes every copy.
- **Follows**: a follow is a document of its own, with an index each way.

Lists without names and follows with them were tried for one round, and left
out: each gave up some of what its model is good at.

**Reads**, ms, the fastest form of each:

| People of few follows | Owl | PostgreSQL | SQLite, no network | MongoDB lists | MongoDB follows |
|---|---:|---:|---:|---:|---:|
| r1 one person | 0.017 | 0.021 | **0.002** | 0.048 | 0.050 |
| r2 ten newest | 0.021 | 0.029 | **0.010** | 0.053 | 0.167 |
| r3 followers | 0.018 | 0.024 | **0.004** | 0.056 | 0.056 |
| r4 two hops | 0.028 | 0.048 | **0.023** | 0.155 | 0.350 |
| r5 three hops | **0.099** | 0.187 | 0.127 | 0.424 | 0.899 |
| r6 four hops | **0.680** | 1.427 | 1.337 | 2.016 | 3.995 |
| r7 most followed | 0.084 | 0.054 | **0.028** | 0.161 | 0.350 |
| r8 triangles | 0.043 | 0.044 | **0.020** | 0.160 | 0.305 |
| r9 shortest path | **0.175** | 0.576 | 0.604 | 0.826 | 1.589 |

| People of many follows | Owl | PostgreSQL | SQLite, no network | MongoDB lists | MongoDB follows |
|---|---:|---:|---:|---:|---:|
| r1 one person | 0.016 | 0.021 | **0.001** | 0.055 | 0.049 |
| r2 ten newest | 0.030 | 0.042 | **0.012** | 0.108 | 0.193 |
| r3 followers | 0.026 | 0.068 | **0.018** | 0.187 | 0.149 |
| r4 two hops | **0.665** | 1.250 | 1.203 | 1.797 | 3.403 |
| r5 three hops | **4.887** | 9.976 | 11.144 | 11.285 | 26.260 |
| r6 four hops | **24.151** | 51.209 | 54.159 | 48.483 | 106.726 |
| r7 most followed | **0.644** | 1.501 | 1.362 | 1.813 | 3.852 |
| r8 triangles | **0.810** | 0.933 | 1.053 | 1.697 | 4.544 |
| r9 shortest path | **0.203** | 14.203 | 21.270 | 0.525 | 1.058 |

**PostgreSQL's r4 to r6 are faster than in step 4.** Asking by set,
`WHERE follower IN (SELECT .. UNION SELECT ..)`, was found for SQLite and is
PostgreSQL's best form too, by 6% to 40%. These figures replace step 4's.

**Writes by one client**, rows a second, on disk before the client is told:

| | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows |
|---|---:|---:|---:|---:|---:|
| Follow | 2,964 | 3,001 | 2,444 | 1,377 | 2,694 |
| Unfollow | 3,018 | 3,173 | 2,435 | 1,756 | 2,758 |
| Change a person | 3,155 | 3,094 | 2,663 | 1,185 | 2,744 |
| Follow, 100 to a commit | 40,054 | 51,885 | 29,878 | 7,115 | **61,976** |
| Unfollow, 100 | 49,790 | **127,215** | 30,336 | 7,684 | 48,060 |
| Change, 100 | 54,442 | **95,727** | 53,467 | 3,137 | 44,439 |

Relaxed, which does not flush first. Owl has no such setting:

| | PostgreSQL | SQLite | MongoDB lists | MongoDB follows |
|---|---:|---:|---:|---:|
| Follow | 24,461 | 31,321 | 3,175 | 17,327 |
| Unfollow | 40,803 | 32,916 | 6,370 | 17,932 |
| Change a person | 32,267 | 106,414 | 2,774 | 16,347 |
| Follow, 100 to a commit | 62,687 | 36,478 | 7,433 | 105,163 |
| Unfollow, 100 | 225,760 | 39,928 | 6,168 | 78,421 |
| Change, 100 | 132,527 | 162,595 | 3,209 | 65,137 |

**Many clients**, requests a second, durable, mixed as in step 5:

| | Clients | Owl | PostgreSQL | SQLite | MongoDB lists | MongoDB follows |
|---|---:|---:|---:|---:|---:|---:|
| Reads | 1 | 33,336 | 29,686 | **87,068** | 14,272 | 6,933 |
| | 8 | 101,778 | 75,207 | **179,174** | 31,025 | 17,983 |
| | 64 | 84,386 | 60,611 | **157,377** | 27,876 | 15,706 |
| 0.2% writes | 1 | 29,550 | 27,202 | **77,028** | 12,860 | 6,256 |
| | 8 | 69,177 | 64,700 | **107,211** | 27,928 | 16,302 |
| | 64 | 71,212 | 51,428 | **106,109** | 25,099 | 14,936 |
| 31% writes | 1 | 7,838 | 7,859 | 7,208 | 3,504 | 4,222 |
| | 8 | 28,602 | 29,457 | 6,276 | 11,516 | 13,964 |
| | 64 | **49,849** | 35,425 | 5,491 | 13,559 | 15,632 |
| Writes | 1 | 3,004 | 3,042 | 2,528 | 1,399 | 2,687 |
| | 8 | 14,172 | 13,622 | 2,037 | 4,929 | 11,410 |
| | 64 | 33,102 | 35,468 | 1,817 | 7,005 | 23,928 |

Relaxed, at 64 clients: with 31% writes PostgreSQL 49,334, SQLite 18,349,
MongoDB 14,081 as lists and 16,112 as follows; writes only 49,797, 7,449, 7,365
and 28,689.

Against what was expected:

- **Ahead of all three from two hops on**: so for people of many follows, by
  1.8 to 2.7 times over the best form of each. For people of few, SQLite is a
  little ahead at two hops, having no network to cross.
- **By more with each hop**: not so. Over PostgreSQL the lead stays near two
  times. Over MongoDB's lists it shrinks, from 5.5 to 3.0 times for few
  follows and from 2.7 to 2.0 for many.
- **About level on r1 and r2**: so with PostgreSQL. SQLite is far ahead, and
  Owl is 2.5 to 3.6 times ahead of MongoDB's lists.
- **The shortest path** is Owl's widest lead: 70 times over PostgreSQL for
  people of many follows, and 2.6 over MongoDB.

What else it shows:

- **SQLite reads fastest and cannot share a flush.** Its writers go one at a
  time, a flush each, so 64 clients write no more than one does. Owl makes 18
  times as many writes there, and 9 times as many requests with 31% writes.
- **With 0.2% writes and 64 clients, a SQLite write takes 198 ms** in the
  middle case. Why was not traced; the readers may leave the writers little of
  the processor.
- **SQLite writes 1.9 MB for 100 follows**, where Owl writes 37 KiB and MongoDB as
  follows 23: whole pages go to its log, and the follows are scattered over them.
- **MongoDB's lists cost at each write.** A change of name takes 0.75 ms
  against 0.34, and 100 of them 29 ms against 2.
- **MongoDB as follows is the fastest at following 100 at once**, 1.5 times
  Owl. Its 100 are not one commit: see below.

What Owl should fix, beside step 5's list:

1. **Many changes to a commit** are still behind PostgreSQL: 1.3 times for
   follows, 1.8 for changes and 2.6 for unfollows.
2. **r7 for people of few follows** takes 1.6 times PostgreSQL's time, the one
   read here where PostgreSQL is clearly ahead.
3. **Two hops while others write**, as step 5 found: 0.102 ms at 8 clients, and
   0.332 with 31% writes. Of the systems here, PostgreSQL slows too, 0.156 to
   0.379, and MongoDB hardly.

How far to trust them:

- **All answers were alike** on all five, for forty askings of each read, in
  every form. Each system held what it was told once loaded, once warm and at
  the end, and every copy of a name was the name its person had.
- **SQLite has no server.** It is spared the round trip that the others pay,
  which is most of the time of r1 to r3. Read it as a floor, not a rival for an
  application that talks to a server.
- **MongoDB's 100 changes are one request and one flush, but not atomic
  together.** A crash may keep some of them. All or nothing needs a
  transaction, which needs a replica set, and was not measured.
- **MongoDB does not check** that the people of a follow exist.
- **Copies of names may lag for a moment.** A follow made during a change of
  name looks again afterwards and corrects its copy.
- **MongoDB's best reads count in the application**, a few requests each. They
  beat `$graphLookup` and the server's own grouping everywhere they were tried.
- **100 unfollows to a commit vary most**: 90,184 to 139,551 for PostgreSQL
  and 1,978 to 9,250 for MongoDB's lists.
- SQLite's checkpoint interval was chosen between two that were timed, 1,000
  and 10,000 pages. 4,000 itself was not compared with them.

Repeat it with `target/release/graphbench reads --systems
owl,postgres,sqlite,mongo` and `target/release/graphbench writes --systems
owl,postgres,sqlite,mongodb`.

## Downloaded for step 1, with a yes

| Download | Size | For |
|---|---:|---|
| Neo4j Community 2026.11.0 | 245 MiB | step 1 |
| Java 21 runtime (Temurin) | 49 MiB | step 1, to run Neo4j |
| Dgraph 25.5.2 | 37 MiB | step 1 |
| `neo4rs`, a Rust client for Neo4j, no longer used | small | step 1 |
| `tonic` and `prost`, to call Dgraph | small | step 1 |

`neo4rs` is made by the community, not by Neo4j, which has no Rust client.
The ready-made Rust client for Dgraph was last released in 2023, so its
published interface is called directly.
