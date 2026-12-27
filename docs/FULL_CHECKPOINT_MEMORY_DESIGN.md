# A full checkpoint that does not load the changes into memory

Status: proposed, nothing built.

## The two kinds of checkpoint

A small checkpoint publishes the log written since the last one as a *flush
generation*: a copy of that log, with pages that say where its records and
index entries are. Its cost follows what changed.

A full checkpoint merges the base file and every generation into a new base. It
runs when the generations pass half the size of the base. Under the
storefront's writes that was about one checkpoint in three.

## What a full one costs

It builds a second `State` from the published files, applies the newest log to
a sorted overlay on disk, and writes the new image by merging the two.

Measured stage by stage with a counting allocator, on a table of orders with
two indexes, 10,000 updates between checkpoints:

| Stage | 100,000 rows | 400,000 rows |
|---|---|---|
| Second state: the base files | about 0 MB, 1 ms | about 0 MB, 4 ms |
| Second state: the generations | 30 MB, 92 ms | 119 MB, 440 ms |
| Newest log to the overlay | 0 MB, 34 ms | 0 MB, 39 ms |
| Writing the image | 40 MB more while it runs, 94 ms | 39 MB more while it runs, 560 ms |
| Peak above where it started | 71 MB | 161 MB |

So the second copy of the database is not the base, which stays in its files.
It is the generations, replayed into memory: 16 MB of log and record pages at
400,000 rows becomes 119 MB of maps, records and index overlay. It grows with
the database because the generations may reach half the base before they are
merged.

## The change

Apply the generations the way the newest log is already applied.

1. Build the second state from the base files alone.
2. Give `replay_wal_for_compaction` the generation logs, oldest first, and then
   the sealed log, all into one `CompactionOverlay`. The log numbers already
   run on from one file to the next, and it checks that they do.
3. Leave the merge as it is. The overlay keeps the latest change to each row,
   spills to sorted runs on disk past 16 MB, and marks the base rows it
   replaces.

The generations' record and index pages are not needed to build an image, since
everything in them is in the logs. Their lengths and checksums are still
checked, as they are now, so that a damaged publication is still refused.

Nothing on disk changes, and neither does what a small checkpoint or opening a
database does.

## What has to be right

**Index pages carried from the base.** The build keeps the base's index pages
for rows that have not changed. That is right only while each index means what
it meant when the pages were written. Today an index that the generations
define is one the base state holds in memory alone, so the build finds no pages
for it and builds the indexes from the rows. With the generations applied to
the overlay, that no longer happens by itself.

The rule: if any log being applied defines or drops a scalar index, build the
indexes from the rows.

The newest log goes through the overlay already, and did not apply this rule:
an index dropped and defined again on another field, then a full checkpoint,
kept the old field's entries (`tests/index_redefined_test.rs`). The overlay
now notes a changed index definition and the build then carries no pages, so
the generations will be covered when they take the same path. Index names made
by a schema follow from their fields, so it took the store's own interface to
reach this.

**Older manifests.** One with a cumulative delta (`delta_len > 0`) always takes
a full checkpoint. It keeps the present path.

**Schema changes across generations.** A schema added in one generation and
written to in a later one must reach the overlay in order. The overlay's path
handles compiled schemas, schemas and both kinds of index definition, but has
only ever been given one log at a time.

## Expected gain

Estimates, from the table:

- Memory above the starting point: from 161 MB to about 55 to 75 MB at
  400,000 rows, being the image build and the overlay's buffer. It would no
  longer grow with the generations.
- Time: the 440 ms of replaying into memory becomes about 120 ms of writing to
  the overlay, going by the newest log's rate, so about a quarter off a full
  checkpoint at that size.

It does not make a full checkpoint any less frequent, and it does not change
the steady memory of a server under writes. Request rates were no different
when full checkpoints were made rarer, so none should be expected here.

## Steps

1. Done: test an index defined again under the same name, across a full
   checkpoint, and fix what it found.
2. Make recovery able to stop at the base, checking the generations without
   applying them, and feed their logs to the overlay.
3. Add a test that runs several generations of inserts, updates, deletes and
   schema and index changes, takes a full checkpoint, and compares every row
   and index lookup with the store that was not checkpointed. Run the crash
   tests and the random checker.
4. Measure the table above again, and the storefront's write load.
