# Reads that do not wait for the writer

Status: proposed on 2026-12-28. Stage 1 was run the same day and did not pass
its gate. Looked at again on 2026-12-31, when commits had become much cheaper:
still not to be built for now, with new stages for when it is. See "Looked at
again", which replaces "Stages" and "Recommendation" below.

This follows `READS_AHEAD_OF_SYNC_DESIGN.md`. That one stopped a read waiting
for another row's **sync**. This one is about a read waiting for the **lock**
while a write is applied.

## Problem

The store keeps what it knows in one `State` behind one `RwLock`. A commit
holds the write lock while it is planned, checked, encoded, written to the log
and applied. Every read of the state in that time sleeps.

For the storefront's recent paid list at 8 clients, before the index merge was
fixed at `78b2fb8`:

| Average wait, µs | No writes | One request in ten a write |
|---|---|---|
| Owl | 127 | 261 |
| PostgreSQL | 127 | 127 |

PostgreSQL's readers see a version of the rows and do not wait for a writer.

## What the lock costs now

Temporary probes on `87dd8c3`, 100,000 orders, `storefront load`, on a 4-core
(8-thread) laptop. The write figures are totals over the server's run, divided
by commits.

| While the write lock is held, µs a commit | 1 client | 8 clients |
|---|---|---|
| plan, check and encode | 13 | 30 |
| write to the log | 5 | 10 |
| apply to memory | 32 | 53 |
| all of it | 52 | 98 |

- Nearly every group is one commit: 67,400 groups for 68,291 commits.
- Over the 20 seconds of the write mixes at 8 clients the lock was held for
  about 6.6, a third of the time.
- Reads found the lock taken 334,000 times and slept 78 µs each time, 26 s in
  all. That is about 50 µs for each read request in the write mixes. Only
  `read_state` was counted, so this is a floor.
- A request takes the read lock several times, not once.

## Already tried

Planning, checking and logging were moved out from under the write lock. At 64
clients the middle request fell from about 1.8 ms to 1.1, the slowest
hundredth rose from 7–8 ms to 14–16, and throughput did not move. It was
discarded. It left apply, more than half of the hold, and readers still slept.

## Goal

A read takes no lock that a commit holds. A statement reads one version of the
database from start to end.

The second is new. A statement now takes and drops the read lock as it goes,
and nothing keeps a commit from landing between two of its reads.

## What it will not do

It is not expected to raise throughput much. With one request in ten a write,
clients spend much of their time waiting for syncs, and four cores are shared
with the load generator. The aim is the time a read takes while writes go on.

## Design

### Published versions

`State` is split in two.

- **The version**: what a read can see. Rows changed since the checkpoint,
  ids, index changes, schemas, `unsynced`, and the `Arc`s of the checkpoint
  files under them.
- **The writer's own**: the conflict log, the sets the next checkpoint drains,
  counters. Only the writer touches these.

The current version is an `Arc<Version>` in an `arc_swap::ArcSwap`. A statement
loads it once and reads it to the end. The writer, under `commit_lock`, takes a
copy, applies the group to it and publishes it. Readers of the old version
carry on, and it is freed when the last of them drops it.

Publishing after the whole group keeps what `unsynced` promises now: no reader
sees a write before its entry.

### Cheap copies

A copy must cost about the same however much has changed since the checkpoint.

- The checkpoint files are immutable already and are shared.
- `object_records` is already 256 shared shards, copied one at a time.
- The other maps that grow with writes become persistent ordered maps (the
  `imbl` crate): `collection_rows`, `typed_delta_rows`,
  `object_schema_versions`, `deleted_since_checkpoint`, and `entries`,
  `tombstones` and `dirty` inside `BTreeIndex`.
- `BTreeIndex` loses its own `RwLock`: a published index is never changed.
- Schemas and compiled schemas sit behind one `Arc` each, copied when they
  change.

### Caches

Reads now write to the state to keep what they have decoded (`keep_decoded`
takes the write lock), and other caches have locks of their own. A cache that
changes under readers cannot live in a version. `object_directory`, the
collection counts, the ids found on file and the built vector indexes move out
of `State`, beside the built columns, which are already outside it.

Each entry says which state of the rows it was made from, by the object
reference for a row and by the collection's stamp for anything built from many
rows. A reader of an older version must miss rather than take a newer entry.
This is the part most likely to hide a wrong answer.

### Checkpoints and replicas

Installing a checkpoint, evicting records and applying a replica's log chunk
publish a new version like any commit. A statement running across an install
keeps the old files open until it ends, so reclaiming files must wait for the
last version that names them.

### Memory

A long statement keeps its version alive, and with it whatever later commits
replaced. The growth is bounded by what is written while it runs. It should be
reported with the other memory figures.

## Not proposed

- **Two copies of the state, applied to in turn.** Readers would not wait, but
  every commit is applied twice, every path that changes the state is doubled,
  and the writer waits for the slowest reader of the old copy.
- **A lock per collection.** The list that suffers reads the collection being
  written.
- **Old versions of each row.** Indexes, counts and ids would need them too.
  Versions of the whole state give all of them at once.

## Stages

Each stops if its gate fails.

1. **Measure the most it can give.** Run the reads against one server while
   the writes go to a second with its own database: the same processor and
   disk load, with no shared lock. Give the first some uncheckpointed writes
   beforehand, so that its indexes are read the slow way as they would be.
   Gate: a list's average time under writes falls by a quarter or more.
2. **Find why apply takes 53 µs.** It is worth doing whatever happens to the
   rest, and copying will add to it.
3. **Move the caches out of `State`.** Useful alone: reads stop taking the
   write lock.
4. **Persistent maps, still behind the `RwLock`.** Gate: reads with no writes
   within 3%, apply no more than a fifth slower.
5. **Publish versions.** Readers stop locking and a statement holds one.
6. **Checkpoints, eviction and replicas** publish versions, and file
   reclamation follows them.

Stages 4 to 6 reach most of the 20,000 lines of `store.rs`. That is the cost,
and why stage 1 comes first.

## Stage 1: result

A temporary change to `storefront load`, binary protocol, 100,000 orders, three
rounds. Reads went to one server, and writes to it (**shared**) or to a second
one with its own database (**split**). Both had 2,000 uncheckpointed writes
first. Mean time of the recent paid list, µs; history moved much the same.

**As the gate was written**, one request in ten a write:

| Clients | Shared | Split |
|---|---|---|
| 1 | 61–72 | 64–80 |
| 8 | 174–253 | 122–177 |
| 64 | 1,167–1,535 | 393–583 |

This passes at 8 and 64 clients, but is not a fair comparison. Writes to the
second server were slower, so fewer clients were reading at any moment: at 64
clients about 40 were reading against one server and 20 against two.

**With readers only reading** and four other clients writing 3,000 times a
second:

| Readers | No writes | Shared | Split | Writes a second, shared and split |
|---|---|---|---|---|
| 1 | 55–60 | 71–97 | 67–88 | 3,000 and 3,000 |
| 8 | 137–172 | 203–284 | 158–184 | 3,000 and 2,100–2,400 |
| 64 | 933–1,026 | 1,071–1,225 | 929–1,038 | 610–710 and 850–870 |

- At 1 reader, the one row where both wrote alike, the average fell 3–9%, and
  customer history 10–16%.
- At 8 readers it fell 22–35%, with fewer writes made. Scaling the cost of the
  writes to the rate achieved leaves about 16–27%.
- At 64 it fell 9–24%.
- The slowest hundredth is where the lock shows: at 1 reader it fell from
  268–292 µs to 108–139. At 8 readers it fell by about 15%.

Split also flatters the design: the read server's indexes and caches were not
disturbed by new writes, which published versions would still do.

So the average gains less than a quarter in most cells, from a change that
reaches most of the store. **Do not build stages 3 to 6.** Stage 2 stands on
its own.

## Stage 2: where apply goes

Temporary timers, the same load. Most of applying an order update is its three
indexes:

| µs an order update | 1 client | 8 clients |
|---|---|---|
| the three indexes | 22 | 31 |
| everything else | under 10 | about 10 |

`update_document_indexes` removes the row's old key and adds the new one even
when they are the same: 6 µs an index at 1 client and 9 at 8, against 10 and
14 for one whose key changed. A real change of status leaves `.placed` alone,
so comparing the keys would save one index of three, and all three for an
update that changes nothing. Probably most of the cost is reading the key's
entries from the checkpoint; that was not timed by itself.

The load test made many updates that changed nothing, about half here: each
target replayed the same requests, and the two Owl targets share a database.

Both were fixed the same day: every write in the load test now takes another
status than the row has, and an unchanged key is left alone. Apply, a commit,
one run each: 36 to 31 µs at 1 client and 54 to 47 at 8. Requests a second by
the binary protocol, one in ten a write, medians of three: 13,800 to 14,000 at
1 client, 38,000 to 38,900 at 8 and 41,300 to 42,600 at 64.

## Testing

- The random query checker with a writer running: each answer must equal what
  a second store holding the commits up to the statement's version gives.
- A version held across many commits and a checkpoint must go on giving the
  same answers, with a small memory budget so that eviction runs.
- `tests/reads_ahead_test.rs` unchanged.
- The crash tests with readers running.

## Recommendation

Stage 1 is done. Do stage 2. Come back to the rest only if the slowest
requests of a lightly loaded server come to matter more than they do now.

## Looked at again: 2026-12-31

### What has changed

- A group of commits is checked, planned and logged while readers carry on. The
  state is locked for writing only to apply it.
- Large commits leave index work to helper threads.
- Schemas, the list of indexes and stored functions are read without the state.

### What the lock costs now

Commit trace at `1fd875a`, graph benchmark on 13,000 people, 4-core (8-thread)
laptop, one run. µs a commit unless it says otherwise.

| | 8 clients, 31% writes | 64 clients, 31% writes | 64 clients, writes only |
|---|---:|---:|---:|
| Commits in a group | 1.1 | 14.2 | 16.7 |
| State held for writing | 14.0 | 28.6 | 14.3 |
| of that, applying | 12.2 | 11.7 | 10.3 |
| of that, waking readers | 0.9 | 16.4 | 3.6 |
| Clients waiting to read the state | 22 | 487 | 150 |
| as a share of all their time | 3% | 18% | 11% |
| **Most to be had if none waited** | **+4%** | **+21%** | **+13%** |

The last row is the share turned into a rate, for clients that ask again as
soon as they are answered. It leaves out what versions cost the writer and that
the processor is shared, so it is a ceiling, not a forecast.

The model in `benches/row_copy_bench.rs`, made on 30 December, agrees for mixed
loads: 16–23% at 64 clients with 10% writes, 1–4% at 8, nothing for reads alone.

### What versions cost the writer

Measured on 30 December in `benches/row_copy_bench.rs` and `index_key_bench.rs`:

- About 4–5 µs a write for the rows and two indexes. New rows, deletes and
  `unsynced` were not measured.
- Finding a row goes from 11–21 ns to 55–140.

So for writes alone, versions save the 3.6 µs of waking and cost 4–5. They do not
raise the most commits a second, which is set by ordering and applying a group
on one thread: 17.7 µs a commit, or some 56,000 a second.

### Cheaper ways, tried

- **Taking the lock fewer times.** Tried three times. The takes halve and the
  waiting stays the same at 64 clients: the first take waits out the group. The
  third did raise 8 clients with 31% writes by about 31%.
- **Waking readers differently.** A trial lock where woken readers wake the rest,
  where they are woken after the commit lock is let go, or both. Two turns each,
  requests a second, 64 clients with 31% writes:

  | As now | Woken after the commit lock | Both |
  |---:|---:|---:|
  | 74,840 and 77,684 | 58,146 and 63,199 | 62,077 and 77,665 |

  Readers waking the rest, alone, gave 55,369 in one run, where the same lock
  waking as now gave 73,522. Reads took longer in each. Other loads were level.
  Not kept.

### What a first slice must hold

Of the 41 parts of `State`, finding a row by its id reads 7 and reading the row
8 more, one of them shared: 14 in all. Following a reference back adds the index
of references. So there is no small first step: it takes the rows whole.

It need not be everything at once, though. A statement already takes the lock
several times and may meet a commit in between, so rows may be published while
indexes are still behind the lock, if what is read under **one** take today still
comes from one version, and a row's entry in `unsynced` is published with it.

### Stages, if it is built

Each stops if its gate fails. These replace the ones above.

1. **Move the caches out of `State`:** decoded rows, counts, ids found on file,
   built vector indexes. Gate: nothing slower by more than 3%.
2. **Rows in maps that copy where they change, still behind the lock.** The
   256 shards of `object_records` are the pattern. Gate: applying a commit costs
   at most 3 µs more, inserts and deletes included, and reads are within 3%.
3. **Publish the rows** after each group. Reads by id and along a reference stop
   locking. Gate: 64 clients with 31% writes gain 10%, and 64 who only write lose
   no more than 3%. This is the stage that decides; stop here if it fails.
4. **Publish the indexes,** the index of references first.
5. **One version for a whole statement,** and checkpoints, eviction and replicas
   that publish. Files are then reclaimed only after the last version that names
   them.

The tests are the ones under "Testing".

### Recommendation

**Do not build it now.** At 8 clients the most it can give is 4%, for writes
alone about nothing, and only many clients with a mixed load gain, by a fifth at
the very most. It reaches most of a 21,000-line file and is where a wrong answer
would hide best.

**Make applying a commit cheaper instead.** It is 10–12 µs a commit at every
number of clients, it is most of what one thread must do alone, and every µs saved
raises the ceiling on writes and shortens every reader's wait as well.

Come back to this when either is true:

- Owl is measured on a machine with many more cores. More readers then wait on the
  same one writer, which this laptop cannot show.
- A statement is to see one version of the database from start to end. That is
  worth having for its own sake, and only versions give it.
