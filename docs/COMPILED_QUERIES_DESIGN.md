# Compiled queries

Status: steps 1 and 2 implemented, step 3 only where it paid, window selects
as well, the rest proposed. Figures are from gauntlet with 2,000
people at `40489bf`, 2026-12-24.

## Problem

Owl reads a query once and then works through its tree for every row. For each
node it asks again what kind of expression it is, what a name refers to, where a
field is, what kinds of value meet in a comparison, and whether a shortcut
applies. Those answers are nearly always the same for every row.

`h15` shows the cost:

```
tasks.where { .worklog.where { .minutes > 400 }.count() >= 3 }.count()
```

It takes about 13 ms against SQLite's 6.7. Before `40489bf` it took 17 ms, and
the profile then showed 97% of samples under the filter, with a quarter of them
in setup repeated for each task: looking up which fields are read, building a
temporary row, and trying shortcuts that never apply to an embedded list. That
commit removed some of the setup by hand. It has not been profiled since, so how
the remaining 13 ms divides is not known.

Fixing such things one at a time does not end. Each shortcut adds a test that
every row of every other query pays.

## What exists

- **Parsed queries are cached** by their text (`src/statement_cache.rs`). This
  saves tokenizing and parsing only. Nothing about how to run a query is kept.
- **`FieldReader`** finds a field's place once for each shape of row.
- **`rows_by_reference`** prepares a filter once for one form, a field against a
  constant, and sends everything else to `evaluate_condition`.
- **Columns** decide field-against-constant filters in a pass over each column.
- **Per-statement memos**, keyed by where an operation is in memory, keep what
  was worked out for it.

The last four are compilation done piecemeal. The proposal is to do it in one
place, for any expression.

## Proposal

Turn an expression into nested Rust closures, once, and call those for each row.

```rust
type Value_ = dyn Fn(&Run, &Fields) -> OQLResult<Value>;
type Test = dyn Fn(&Run, &Fields) -> OQLResult<bool>;

fn compile(&self, expression: &Expression, scope: &Scope) -> Box<Value_>;
```

`Scope` is what is fixed for every row: the collection and its schema, and which
names are fields, parameters or names from outside. `Run` is what an execution
brings: the executor, parameter values, the enclosing row.

Three rules keep it correct and let it grow a piece at a time.

1. **Anything not compiled calls the interpreter.** `compile` always succeeds. A
   node it does not handle becomes a closure that calls `evaluate_expression` on
   that node. So each kind of expression is added on its own, and no query is
   refused.
2. **One definition of each operation.** A compiled comparison calls
   `value_semantics`, as the interpreter does. A typed shortcut, such as integer
   against integer constant, answers only for those kinds and passes any other
   to the same function.
3. **The same errors for the same rows.** A type error is raised when a row
   reaches the node, not when the query is compiled. `&&` and `||` stop where
   they stop now.

A closure reads `Fields`, not a `Document`, so an item of an embedded list is
tested where it lies, with no temporary row. A condition that reads `.id` or a
system field of an item keeps today's route.

### How long a compiled query lives

For one statement, at first: compiled when first needed and held with the other
per-statement memos. A schema cannot change within a statement, so nothing has
to be invalidated.

Keeping it across statements, next to the parsed query, comes later and only if
compiling shows in a profile. It would need the schema versions and indexes it
was built against, and be dropped when they change.

## Steps

1. Conditions on the items of an embedded list: comparisons of a field with a
   constant or parameter, `&&`, `||`, `!`, and `count` or `exists` of the
   result. Measured on `h15`.
2. Filters over stored rows, in place of the one prepared form in
   `rows_by_reference`, including paths through references.
3. `select` fields, sort keys and group keys.
4. Closures that read a column at a row number, so that a filter or a fold
   builds no row.
5. Keeping compiled queries across statements, if warranted.

Profile `h15` again before step 1. If evaluating the condition is not a large
part of what remains, start at step 2.

### Step 1, as built

`src/compiled.rs` compiles one form: `.list.where { .. }.count()` or
`.exists()` compared with a constant, in a filter over stored rows, where the
items are tested by their fields against constants, joined by `&&`, `||` and
`!`. Parameters are not compiled yet.

It differs from rule 1 above. A compiled condition does not call the
interpreter for a part it cannot do. It answers "unsure" when a row holds
something it was not compiled for, and the whole condition goes to the
evaluator. So compiled code raises no error and decides no odd case. This is
sound because a filter writes nothing.

Profiled first, at `1c6b853`, 91% of `h15`'s samples were still under the
condition. Gauntlet with 2,000 people, three runs of 25 samples each:

| Query | Before | After | SQLite |
|---|---:|---:|---:|
| `h15` heavy worklogs | 13.0 ms | 4.6 ms | 6.7 ms |

`tests/compiled_filter_test.rs` runs generated conditions both ways, comparing
rows and error messages.

### Step 2, as built

It does not replace the prepared form of `rows_by_reference`, which columns
also use. It adds compiled conditions beside it:

- A path of references ending in a field or `.id`, compared with a constant. A
  reference compared with text is compared by the place of the row with that
  id, found once, so the row referred to is not read.
- A count of the rows that refer back, or `exists`, compiled only inside the
  one pass that tallies referring rows. Each answer is remembered by the row
  asked.

Counts are not compiled for the rows of the queried collection. Tried, it made
`h04` take 1.2 ms rather than 0.96, or 2.3 ms without stopping at the first row
for `exists`.

The tally was first taken only when the store already held every referring row
decoded, so which route `h20` took depended on what earlier queries had read.
Where the filters are compiled, the tally now reads the rows itself, by
reference and with only the fields the filters test. Where the rows cannot all
stay held, as with `OWL_DECODED_DOCUMENTS=100`, `h20` went from 120 ms to 31.
Without a limit it takes about the same time as before.

Gauntlet with 2,000 people, two runs of 15 samples, the same each time:

| Query | Before | After | SQLite |
|---|---:|---:|---:|
| `h20` blocked two hops | 19.2 ms | 7.0 ms | 14.1 ms |
| `h14` skewed tenant | 3.6 ms | 1.6 ms | 2.8 ms |
| `h05` cross tenant | 2.7 ms | 2.3 ms | 5.0 ms |
| `h22` null logic | 1.09 ms | 0.86 ms | 1.83 ms |
| All 44 together | 415 ms | 393 ms | |

Conditions that name the queried row, as `h07` does, are still not compiled.
Storefront with 10,000 orders showed no change beyond the spread between
repeated runs.

### Step 3, as measured

`select` fields, sort keys and group keys are not compiled. Profiled first:
`h01` and `h24` spend their `select` in reverse lookups, which compiling does
not shorten; sort keys are already read by prepared readers; `g12`'s cost is in
its window expressions, which would need their own treatment.

What did cost was the filters inside grouped aggregates, as in
`opened_late: where { .closed != null }.count()`, each given to the evaluator
for every row. Those on fields against constants are now compiled, including
`contains` on a list of text. `h11` went from 28.5 ms to 19.6 (SQLite 25.7).

### Window selects, as built

The window expressions left over from step 3 were the largest phase of `g12`
and `g13`: 44–49% of samples. An entry of a `select` over stored rows that
follows `sort` and `partition_by` is now a closure when it is made of the
row's fields, `prev` and `next`, a reference's `.id`, `seconds_until`,
`row_number()`, comparisons, and `so_far().where { .. }.count()`. Entries are
compiled one at a time, and any other is evaluated as before. A closure reads
a neighbouring row where it is, so a value that is only compared is not
copied.

`g12` went from 74 ms to 51 and `g13` from 66 to 52 (SQLite 118 and 88).
Ranks, the other running reductions and `last(n)` are not compiled.

## Checks

- A switch that turns compilation off, as walks by reference have, and a test
  that runs generated expressions both ways over rows with missing fields,
  nulls, mixed kinds and empty lists, comparing answers and errors.
- Gauntlet and storefront against SQLite, and the index variation checker.
- Each step is measured on the whole of gauntlet and storefront, since a
  closure call can cost more than a `match` for a query over few rows. A step is
  kept only if it pays.

## What to expect

No figure yet. The gain is bounded by the share of time spent deciding rather
than doing, and that has been measured for one query, before the latest fix.
Compiling does not help where the cost is reading or decoding rows, as it was in
`h03`.

## Not proposed

- **A bytecode machine**, as SQLite has. It can be faster and is easier to show
  in `explain`, but it has to cover a whole query before it runs any of it.
- **Machine code at run time.** It adds a large dependency and compile time to
  queries that mostly finish in under a millisecond.

## To settle before writing code

1. **Names.** `evaluate_expression` resolves a bare name against function
   parameters, then query parameters, then the row. Compiling has to give the
   same answer, or leave the name to the interpreter when a function frame is
   active.
2. **The cost of a closure call** against the present `match`, on a filter over
   a few rows.
