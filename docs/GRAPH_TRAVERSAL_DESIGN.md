# Walking the graph by row references

Status: steps 1 to 4 implemented. The problem was measured on
`0731aed`, 2026-12-24.

## Problem

Owl answers graph queries correctly but, on small ones, takes about three times
as long as SQLite. SQLite's recursive query carries an id and a depth for each
row reached. Owl carries the row.

At each step `apply_walk` calls `path_source_rows_reading` for every row on the
frontier. That finds the postings in the reverse-reference index, fetches each
source row, confirms it is current, builds a `Document` of the fields wanted,
serializes its identity for the visited set, and adds `_depth` to its fields.
`routes` also copies the list of rows on the way for every route.

Sampled on gauntlet with 2,000 people, mimalloc, one query at a time:

| Share of samples | `g20` routes | `g19` walk with path | `g06` subtree counts |
|---|---:|---:|---:|
| Building and copying rows | 46% | 52% | 48% |
| Finding who refers (reverse index) | 27% | 24% | 31% |
| Fetching and decoding rows | 10% | 4% | 10% |
| Grouping, sorting, `select` | 12% | 13% | 6% |
| Walk bookkeeping and visited set | 5% | 7% | 5% |

Samples are placed by the innermost function that matches a group, so the lines
between groups are approximate. Times on the same run, Owl and SQLite: `g20`
0.91 and 0.28 ms, `g19` 0.26 and 0.09, `g06` 0.71 and 0.23.

## Proposal

A walk carries **nodes**, and builds a row only when something reads one.

```rust
struct Node {
    row: ObjRef,
    /// Index of the node this one was reached from; `None` at the start.
    from: Option<u32>,
    depth: u32,
}
```

The nodes of one walk live in one vector, in the order they are reached, which
is the order rows are returned in today.

- **Visited set.** A set of `ObjRef`, eight bytes a row, in place of the
  serialized schema and id.
- **Routes.** The way to a node is its chain of `from` links. The cycle check
  follows the chain instead of copying a list for every route.
- **`_path`.** The same chain, turned into rows only if `_path` is read.
- **Origin.** What a starting row "answers for" is found by following the chain
  to its start.

### Taking a step

- **To the rows that refer here** (`.children`, `.reports`): visit the reverse
  index under the node's `ObjRef` and the field, and keep the sources in the
  wanted collection. No row is fetched.
- **Along a reference the row holds** (`.blocker`, `.parent`): read the one
  field. A row in a column segment has it as an `ObjRef` in a reference column;
  any other row is read as now.

A path of several steps (`.blocked_by.blocker`) is these in turn. The index is
the one that exists, so nothing new has to be built, stored or kept current.

### Reading the result

| What follows the walk | Rows built |
|---|---|
| `count()`, `exists()` | none |
| `max(._depth)`, `min(._depth)`, grouping by id over depth | none |
| `._path.budget.sum()` | none; the column is read along the chain |
| `where`, `sort`, `select` of fields | one for each distinct row, with the fields read |
| anything else | one for each node, as today |

A walk that is followed by something outside this table's first four lines
becomes `Document`s at once, so every operation keeps working before it has a
faster route.

A count of related rows at the end of a walk (`.walk(.children).people.count()`,
most of `g06`) counts postings by collection and field, without fetching.

## When the existing route is used instead

- The transaction has uncommitted writes.
- A step is through an embedded list or object, a `GlobalReference`, or a name
  that is not one declared relationship or reference field.
- The rows walked are not stored rows with references of their own, such as the
  output of a `select`.

The fallback is chosen before the first step, so one walk never mixes the two.

## To settle before writing code

1. **Can a posting be trusted without fetching its row?** Yes, on the evidence
   below. A write to an existing id keeps its `ObjRef` (`plan_mutations`), and
   applying it changes the row and its postings together, under the state's
   write lock: an update removes the postings the old row had, and a delete
   removes the row's own postings and those that point at it.

   Checked on `7bcbaa4` with temporary counters over the workspace tests and
   100 seeds of the index variation checker. About 3.3 million postings read by
   queries, and 4.9 million entries examined after writes, named no row that
   was gone, replaced or no longer held the reference. The examination after
   writes skipped indexes of more than 3,000 entries.

   The integrity check on opening would not catch a fault here: it compares
   sources by collection and id, not by `ObjRef`. Step 1 adds a test that
   compares them by `ObjRef`.
2. **Ids from references.** Confirmed by the same run: every source row was the
   current row of its id, so two live `ObjRef`s did not name one pair.
3. **One snapshot.** A step takes the state lock once for the whole frontier.
   A commit between steps can then be seen by a later step, as it can today
   between rows. Say whether a walk should hold the lock throughout.
4. **The limit on routes** (1,000,000) stays, counted in nodes.

## Steps

1. Nodes and the two kinds of step, turned into `Document`s immediately after
   the walk. Same operations after it, same answers.
2. Answer `count`, `exists` and depth aggregates from nodes.
3. Count related rows from postings.
4. Read `_path` aggregates from columns along the chain.

Each step is measured on `g06`, `g19` and `g20` and kept only if it pays.

### Step 1, as built

A walk goes by reference when the transaction has written nothing, its starting
rows are stored rows of one collection, every name in its path is a declared
reference field or relationship, and, if it repeats, the path ends in the
collection it started from. A kept path through a step of several names takes
the old route. `tests/walk_by_reference_test.rs` runs walks both ways over
random graphs with cycles; the old route checks each posting it reads, so it
also stands for the test of `ObjRef`s named above.

Against the build before it, gauntlet with 2,000 people, three runs of 101
samples each:

| Query | Before | After | SQLite |
|---|---:|---:|---:|
| `g20` routes to blockers | 0.79 ms | 0.56 ms | 0.28 ms |
| `g19` budget down the tree | 0.21 ms | 0.17 ms | 0.08 ms |
| `g06` subtree headcount | 0.55 ms | 0.48 ms | 0.20 ms |
| `g09` two levels of reports | 0.15 ms | 0.12 ms | 0.06 ms |

### Step 2, as built

`count()`, `exists()`, `max(._depth)` or `min(._depth)` directly after a walk
is answered from the rows reached, with none of them read. Gauntlet with 2,000
people, three runs of 101 samples each, against step 1:

| Query | Step 1 | Step 2 | SQLite |
|---|---:|---:|---:|
| `g09` two levels of reports | 0.12 ms | 0.09 ms | 0.05 ms |
| `g06` subtree headcount | 0.49 ms | 0.42 ms | 0.19 ms |

Grouping by id over depth, `g20`, was left to the general route. Timed inside
the walk, `g20` takes 0.64 ms, of which the steps are 0.18 ms and fetching and
building its 167 rows 0.09 ms, so a route of its own would save little. More
of its time is outside the walk than in it.

### Step 3, as built

`count()` or `exists()` of the rows one relationship or reference field away
from those a walk reaches, as in `.walk(.children).people.count()`, is taken
from the index or the reference, with no row of either read. A longer step
takes the general route. Gauntlet as before, against step 2:

| Query | Step 2 | Step 3 | SQLite |
|---|---:|---:|---:|
| `g06` subtree headcount | 0.41 ms | 0.25 ms | 0.19 ms |

### Step 4, as built

Not as proposed: sums are not read from columns along the chain. Instead, when
what follows a walk reads only some fields, the rows reached and the entries of
their paths hold only those. A path is cut this way when every mention of
`_path` names a field after it. So that `._path.budget.sum()` counts as naming
one, the empty argument of an aggregate over a collection reached by name is no
longer taken to mean the whole row.

| Query | Step 3 | Step 4 | SQLite |
|---|---:|---:|---:|
| `g20` routes to blockers | 0.57 ms | 0.52 ms | 0.28 ms |
| `g19` budget down the tree | 0.16 ms | 0.17 ms | 0.07 ms |
| 1,000 wide rows in chains 50 deep, path summed | 9.4 ms | 4.9 ms | not run |

`g19` is slower by about a twentieth: its rows are small, and cutting them
costs as much as copying them. The last line is why the step is kept. It
compares the two routes on a schema of nine fields, four of them text.

**Checks.** For every step: gauntlet and storefront against SQLite, the seeded
checker, and a new test that runs each walk both ways over random graphs with
cycles, after deletes and updates, before and after a checkpoint and reopen.
The order of rows must match exactly, not only the set.

## What to expect

Building rows is about half of these samples and is what steps 1, 2 and 4
mostly remove. That suggests these queries could take between half and two
thirds of their present time. It is an estimate from shares of samples, not a
measurement, and on its own it would not reach SQLite's times.

The reverse index is the next quarter. A compact adjacency list for each
reference field, built from the column segments, would make a step an array
read. It would also be a second structure that writes must keep current, so it
is left out until the steps above are measured and show it is worth that.

Not covered: `step_through_function` (`g17`), and correlated subqueries that do
not walk (`h04`, `h13`).
