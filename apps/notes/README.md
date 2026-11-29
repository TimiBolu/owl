# Notes on Owl

One notes app, built four times over: a single page in the browser, and the
same backend written in Python, Node.js, Go and Rust. All four talk over HTTP
to one separate Owl server, which is the only place anything is kept.

It exists to find out how Owl does under an ordinary application. The app is
the means; the list of [what was found](#what-was-found) is the result.

```
 browser page (web/)  ──►  python :8711 ─┐
   one page, any backend   node   :8712 ─┼──►  owl-server :7979  ──►  notes.owl
                           go     :8713 ─┤      (HTTP, bearer token)
                           rust   :8714 ─┘
```

## How it is put together

| File | What it is |
| --- | --- |
| `schema.oql` | The five collections and two stored functions. |
| `queries.oql` | Every question the app asks of Owl, by name. All four backends read this one file. |
| `seed.json` | Four people, seven notebooks, fourteen notes, eleven links. |
| `backends/python/server.py` | Standard library only. The reference. |
| `backends/node/server.mjs` | Built-in modules only. |
| `backends/go/main.go` | Standard library only. |
| `backends/rust/src/main.rs` | axum, ureq and serde_json, which the workspace already had. |
| `web/` | The page: plain HTML, CSS and JavaScript, no build step. Every backend serves it. |
| `conformance.py` | One scenario run against every backend, and their answers compared. |

The backends are thin on purpose. None holds a query of its own: a request
becomes one or more named queries from `queries.oql`, sent with their values
as parameters, and nothing is ever pasted into a query. What differs between
the four is only how each language serves HTTP.

The Rust backend could link Owl in. It goes over the network like the other
three, so that all four test the same thing.

## Running it

Start an Owl server on a new database, then load the schema once:

```bash
cargo run -p owl-server -- --data notes.owl --listen 127.0.0.1:7979 --token notes-dev-token --backup-dir backups
```

```bash
python3 apps/notes/load_schema.py
```

Then any or all of the backends, each in its own terminal:

```bash
python3 apps/notes/backends/python/server.py
```

```bash
node apps/notes/backends/node/server.mjs
```

```bash
cd apps/notes/backends/go && go run .
```

```bash
cargo run -p notes-rust
```

Open any of them, for example <http://127.0.0.1:8711>. The page seeds the
database the first time, and its Backend menu switches between the four
without reloading. Each backend reads `PORT`, `OWL_URL` and `OWL_TOKEN`, and
`NOTES_APP` for where this folder is. The token above is a made-up value for
a server on your own machine.

To hold the four to one another:

```bash
python3 apps/notes/conformance.py http://127.0.0.1:8711 http://127.0.0.1:8712 http://127.0.0.1:8713 http://127.0.0.1:8714
```

It checks 72 answers on each, including six writers changing one note at
once, and then compares the backends answer by answer. It expects the notes
as they were seeded and leaves them so; run it before changing notes by hand.

## What of Owl each part uses

The app was shaped so that each screen leans on a different part of Owl. The
foot of the page shows the queries behind whatever is on screen.

| In the app | Query | What of Owl it is there to use |
| --- | --- | --- |
| Notebook tree with counts | `notebooks` | A tree walked to any depth with `walk(.children)`, and counts through it |
| Note list, filters, pages | `notes_list`, `notes_count` | Optional filters (`$p == null \|\| ...`), a walk up the tree inside a filter, a two-key sort, offset and limit, stored functions |
| A note and all around it | `note_get` | One query: fields through references, the path by a walk, both directions of a relationship, nested collections sorted and cut, `*, -embedding` |
| Notes like this one | `note_similar` | `nearest` with a row's own vector, from the vector index |
| Following links | `note_graph` | A walk across two collections to a depth given as a parameter, with `._depth` |
| Writing a note | `note_insert` | Lists, a list of objects and a vector as parameters; defaults; a `check` rule |
| Editing | `note_update` | A partial update with `coalesce` |
| Tags | `tag_add`, `tag_remove` | List arithmetic done by the database, with no read-then-write |
| Checklist | `checklist_add`, `checklist_toggle` | A list of objects reshaped in place with `row_number()` |
| Deleting | `note_delete`, `notebook_delete` | `on delete cascade`, `on delete nullify`, and a delete the schema refuses |
| Every change | `/v1/transactions` | The change and its activity row commit together; a conflict is a 409 and the work is done again |
| Search | `search_all`, `search_in_notebook`, `search_words` | Search by meaning over everything; a filter first and the search ranking only what passed; `ilike` |
| Tags list | `tags` | A step into a list of text, grouped |
| Insights | `stats_*` | Groups through a reference, `median`, `format_date`, `so_far()`, `partition_by`, captures joining two collections on a list, an optional capture, `centroid`, `union`, `case` |
| People | `users`, `user_upsert` | Reverse relationships counted; upsert |
| Console | `/v1/check`, `/v1/query` | A check that names the mistake and suggests the fix; `read_only`; a budget of time and rows; `.explain()` |
| What is in the database | `/v1/catalogue` | The schema, relationships, indexes and functions as data |
| Back up now | `/v1/backups` | An online backup |
| Seeding | `/v1/insert` | Bulk insert |

Not used: `/mcp`. The app has no language model in it, so that surface was
left alone here.

## The routes

The same in all four backends. Errors are `{"error": {code, message, problem?}}`;
Owl's refusals are passed on with Owl's status and words. The person acting
is the `X-User` header, `ada` if absent.

| Route | Answers |
| --- | --- |
| `GET /api/health` | `{backend, language, owl}` |
| `GET /api/users`, `/api/notebooks`, `/api/tags` | `{rows}` |
| `POST /api/notebooks` `{name, parent?}` | `201 {row}` |
| `DELETE /api/notebooks/:id` | `{deleted}`, or Owl's refusal while it is referred to |
| `GET /api/notes?notebook&tag&author&pinned&offset&limit` | `{rows, total, offset, limit}` |
| `POST /api/notes` `{title, body, notebook, tags?, checklist?}` | `201 {row}` |
| `GET /api/notes/:id` | `{row, similar}` |
| `PUT /api/notes/:id` `{title?, body?, notebook?}` | `{row}` |
| `DELETE /api/notes/:id` | `{deleted}` |
| `POST /api/notes/:id/pin` | `{row: {id, pinned}}` |
| `POST /api/notes/:id/tags` `{add}` or `{remove}` | `{row: {id, tags}}` |
| `POST /api/notes/:id/checklist` `{add}` or `{toggle: place}` | `{row: {id, checklist}}` |
| `GET /api/notes/:id/graph?depth` | `{rows}` |
| `POST /api/links` `{source, target, kind?}` | `201 {row: {id}}` |
| `DELETE /api/links/:id` | `{deleted}` |
| `GET /api/search?q&notebook&k` | `{query, meaning, words}` |
| `GET /api/stats` | one list for each insight |
| `GET /api/activity?limit` | `{rows}` |
| `GET /api/catalogue` | Owl's catalogue |
| `POST /api/console/check`, `/run`, `/explain` `{query}` | Owl's answer; `run` and `explain` only read |
| `POST /api/backup` | `{name, bytes, files, committed_lsn}` |
| `POST /api/seed` | `{seeded, inserted?}` |
| `GET /api/queries` | `{rows: [{name, query}]}` |
| `GET /api/embed?text` | `{vector}` |

## The embedding

Owl stores and searches vectors and does not make them. A real app would ask
an embedding model. This one stands in for a model with a rule small enough
to write identically in four languages, so the search results are only as
good as word overlap:

1. Lower the 26 ASCII letters only. Words are the longest runs of `a-z0-9`.
2. Drop words shorter than two letters and these: `the and of to in is it
   for on with a an that this are be as at by or so then into after how what
   does who`.
3. Hash each word with FNV-1a, 32 bits. The place is the hash modulo 64; add
   1 there if the hash's top bit is clear, otherwise subtract 1.
4. Scale to length one and round to six places. No words gives no vector.

A note's text is its title, body and tags, joined by spaces.

## What was found

### Where Owl helped

- **Every query was accepted as first written.** All forty in
  `queries.oql` were written from the language's documents before any
  backend existed, and none had to be reworded. One gave a wrong answer,
  which is finding 1 below.
- **The note view is one query.** References, the path up the tree, links in
  both directions, similar notes and history would be six or seven queries
  and a page of joining code elsewhere, written four times here. That code
  does not exist in any of the backends.
- **The four backends agree because the queries are not theirs.** Parameters
  carried lists, objects and vectors without any of the four needing a
  driver; an HTTP client and JSON were enough.
- **Lists are edited by the database.** Adding a tag once, or ticking the
  third item of a checklist, is a single update with no read before it.
- **The schema's delete rules replaced application code**, and Owl's words
  for a refused delete were good enough to show a person unchanged.
- **Conflicts are plain.** Six writers on one note: each was either done or
  told 409, the retry is a short loop, and nothing acknowledged was lost.
- **The console was nearly free.** Check, read-only and a budget are options
  on a request, so letting a person type queries took no parsing or
  guarding in the app.

### Where it got in the way

| | Finding | State |
| --- | --- | --- |
| 1 | A walk from a single referenced row (`.notebook.walk(.parent)`) gave one object instead of a list. | Bug in the engine. Fixed here, with a test. |
| 2 | A query naming a function that does not exist came back from the server as `500 internal` with "Generic error:" in front. It is the caller's mistake. | Fixed here: `422 rejected`, with a test. |
| 3 | Rows come back with their fields in alphabetical order, not the order of the `select`. The console's table cannot show columns as they were asked for. | Open. |
| 4 | Two `now()` defaults in one insert differ by microseconds, so a new note's `created` and `updated` are not equal. | Open. |
| 5 | `nearest` with a null query vector is a type error, not an empty answer. The backends carry a `has_vector` check to avoid asking. | Open; arguably right, but every caller must know. |
| 6 | Owl makes no embeddings, so four backends had to agree on one to the last bit. | By design. This is the largest cost in the app, and the conformance run is what holds it together. |
| 7 | `.explain()` on a query with a walk says only "scan notebooks and apply 1 operation(s) in order". | Open; thin, not wrong. |
| 8 | There is no way to say "load this schema unless it is there". `load_schema.py` is run once by hand on a new database. Running it twice was not tried. | Not tested. |

Two things that looked like Owl and were not: the Rust HTTP client failed now
and then on macOS when it reused a connection, and is told not to; and the
conformance run at first left a trace on a seeded note, which made the
backends seem to disagree.

### What was not checked

- The page was used by hand in the browser through the Python and Rust
  backends. Served by Node and by Go it loads and lists the notes, and both
  were held to the same answers by the conformance run, but they were not
  clicked through.
- Fourteen notes say nothing about speed. Every request answered in well
  under 50 ms on this laptop, and that is all that can be said.
- `/mcp` was not used.
