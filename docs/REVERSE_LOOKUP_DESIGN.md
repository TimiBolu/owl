# Faster reverse lookups

Status: step 1 built, step 2 proposed. Figures were taken at `ff3f1df`, 2026-12-25.

## Problem

"Which rows refer to this one?" is asked for every `.reports`, `.tasks` or
`.assignments`, and at every step of a walk back along a reference. In six of
the seven small gauntlet queries where Owl takes about twice as long as SQLite,
searching the reverse index is 10–36% of Owl's samples:

| Query | Share in the index search |
|---|---|
| `h21` rollup by depth | 36% |
| `g09` two levels of reports | 31% |
| `g20` routes to blockers | 27% |
| `h09` outearned managers | 27% |
| `g19` budget down the tree | 15% |
| `h04` colleagues | 10% |

(The seventh, `g17`, spends its time running a user function and is not
covered here.)

One lookup, measured alone on 2,000 targets with 10 referring rows each:

| | ns a lookup |
|---|---|
| Index all in memory | 450 |
| Index over a checkpoint | 580 |
| A hash map of the same lists, copying the list | 30 |

The hash map is a floor and not a forecast: it takes no lock and checks
nothing.

## How it works now

The reverse index is an ordered tree of byte strings: eight bytes of the target
followed by the field path, each with the rows that refer to it. It has two
layers, the changes held in memory and the pages of the last checkpoint. A
lookup builds the two bounds as new byte strings, takes the state lock and the
index lock, searches both layers by comparing bytes, and collects the rows into
a new list. `referencing_documents` then copies each row's `Arc`.

The ordered layout is right for writing and for checkpoints, which need keys in
order. It is more than a reader needs: a reader has the whole target and wants
its list.

## Step 1: count without reading rows

`.people.count()` reads the referring rows and counts them. `walk_referrers`
already gives their references without reading them, and a reference says
which collection its row is in. A count or `exists` with no filter needs
nothing more.

In the same code, the relationship behind a name is resolved and cloned for
each row that asks. It can be resolved once per statement.

Neither needs a new structure. `h21` is the query to measure: loading and
searching together are 61% of it.

### Step 1, as built

`count` and `exists` with no filter, through any number of relationships, are
now answered from references: no related row is read, at any step, since no
row holds a field its schema does not declare. The relationship behind a name
is looked up without building a key first.

`h21` went from 0.205 ms to 0.174, about 15%, well short of its 61%: the index
is still searched once for each row, which is step 2's subject. Other queries
did not move. `h10`, which counts no relationship, read about 9% slower while
executing the same number of instructions, so that is probably how the binary
came to be laid out.

## Step 2: a map from target to referring rows

A second, in-memory reading of the same index:

```
(target collection, field path)  ->  HashMap<ObjRef, Postings>
```

- **Built from the index**, by one pass over the keys of that target
  collection. Nothing new is written to disk, and the checkpoint format does
  not change.
- **Kept by the index itself.** `insert_key` and `delete_key` update a map
  that has been built. `clear_overlay` and `install_overlay_key` drop it, and
  a replaced index starts without one. `replace_base_preserving_dirty` leaves
  it, since a checkpoint changes where the postings are and not what they are.
  Putting this inside the index means no caller can change one and forget the
  other.
- **Read** by `walk_referrers` and `referencing_documents` when the field is
  named. A lookup through any field, and any lookup in a transaction with
  writes of its own, goes as it does now.

### When it is built

Building it on the first lookup would make one person's tasks cost a pass over
everyone's, in a command that runs one query and exits. So it is built only
once it has paid for itself: when the lookups made of that field since it was
last dropped pass a tenth of its postings.

The tenth assumes a posting costs about 40 ns to put in the map, against 400
saved by a lookup. That figure has not been measured; step 2 starts by
measuring it.

### What it costs

- **Memory.** A key and a `Postings` for each target that is referred to, and
  eight bytes for each referring row where there is more than one. For a
  million targets and ten million references that is on the order of 130 MiB,
  an estimate to be checked. It is counted with the index pages under the same
  budget, is not built if it would not fit, and is dropped whole.
- **Writes.** One hash map update for each posting added or removed, only for
  maps that exist.

## What to expect

At most the shares above: 10–36% of those six queries, if a lookup became free.
Copying and freeing rows, the next largest cost in most of them, is not
changed. A query run once, over a few targets, gains nothing from step 2.

The benchmarks run each query many times, so they will show the map at its
best. Each step should also be timed on the first run of a query in a fresh
process.

## Checks

- A switch that turns the map off, and a test that runs the same queries both
  ways while rows are inserted, moved between targets and deleted, across a
  checkpoint and a reopen.
- Gauntlet, storefront and the random checker, as for compiled queries.
- A step is kept only if it pays.

## Not proposed

- **A new on-disk layout** for references, such as lists stored with the
  target. It would make writes and checkpoints pay for every reader, and needs
  a format change and a migration. Worth weighing only if the map falls short.
- **Caching each lookup's answer** instead of building the whole map. It is
  simpler, but helps only a target asked for twice, and `h21`, `g09` and `g20`
  ask for each about once.

## Open questions

1. Is a tenth the right point to build, once the build is measured?
2. Object ids are handed out in order within a collection, so the map could be
   a plain array indexed by id. It would be faster and larger where targets are
   sparse. Measure both before choosing.
