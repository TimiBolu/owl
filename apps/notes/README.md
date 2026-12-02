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

| Where | What it is |
| --- | --- |
| `schema.oql` | The five collections and two stored functions. |
| `queries.oql` | Every question the app asks of Owl, by name. Each backend's queries are functions written from this one file by its driver's generator. |
| `seed.json` | Four people, seven notebooks, fourteen notes, eleven links. |
| `web/` | The page: Vite, React, TypeScript, Tailwind and TanStack Query. Built to `web/dist`, which every backend serves. |
| `backends/python/` | FastAPI and Pydantic, on the Python driver. |
| `backends/node/` | Fastify and TypeBox in TypeScript, on the TypeScript driver. |
| `backends/go/` | Gin, on the Go driver. |
| `backends/rust/` | axum and tower-http, on the Rust driver. |
| `conformance.py` | One scenario run against every backend, and their answers compared. |

The drivers are in [`drivers/`](../../drivers): `python`, `typescript`, `go`
and `rust`. They have one shape: query with parameters and limits, insert,
script, a transaction that is run again when another commit got there first,
check, catalogue, backup, one error type that carries the server's failure
unchanged, and a generator that writes a function for each named query in
a file such as `queries.oql`. Each has its own README and tests that start
a real server.

A backend holds no query of its own, makes no HTTP call to Owl and has no
retry loop: the driver does all of that. Its queries are functions its
driver's generator wrote from `queries.oql` and the schema, with what each
takes and gives as types of the backend's own language, so a parameter left
out or misspelt does not build, and a query the schema does not accept
stops the generator. When a backend starts it asks Owl whether those
queries still fit the schema, and says so in its log if they do not. What
is left in a backend is its framework's routing, the checks on what a
client sent, the ids and the embedding.

After changing `queries.oql` or `schema.oql`, write each backend's
functions again; each backend's README says how. A test for each backend
fails when its file no longer fits the queries and the schema.
`tools/notes_shape_check.py` holds what Owl says each query gives against
what it gives on the seeded notes.

The Rust backend could link Owl in. It goes over the network like the other
three, so that all four test the same thing.

An earlier version of this app had no drivers and no frameworks: four
single-file backends on each language's standard library and a hand-written
page. It passed the same conformance run. This version exists because that
one left too much for each backend to do.

## Running it

Start an Owl server on a new database, then load the schema once:

```bash
cargo run -p owl-server -- --data notes.owl --listen 127.0.0.1:7979 --token notes-dev-token --backup-dir backups
```

```bash
python3 apps/notes/load_schema.py
```

Build the page once (and again after changing it):

```bash
cd apps/notes/web && pnpm install && pnpm build
```

Then any or all of the backends, each in its own terminal. Each backend's
own README has the detail.

Python (3.10 or later), from `apps/notes/backends/python`:

```bash
python3 -m venv .venv && .venv/bin/pip install -r requirements.txt && .venv/bin/python -m notes_backend
```

Node, after building the driver in `drivers/typescript` with
`pnpm install && pnpm build`, from `apps/notes/backends/node`:

```bash
pnpm install && pnpm build && pnpm start
```

Go, from `apps/notes/backends/go`:

```bash
go run .
```

Rust, from the repository root:

```bash
cargo run -p notes-rust
```

Open any of them, for example <http://127.0.0.1:8711>. The page seeds the
database the first time, and its Backend menu switches between the four
without reloading. Each backend reads `PORT` (8711 to 8714 by default, in
the order above), `OWL_URL` and `OWL_TOKEN`, and `NOTES_APP` for where this
folder is. The token above is a made-up value for a server on your own
machine.

To hold the four to one another:

```bash
python3 apps/notes/conformance.py http://127.0.0.1:8711 http://127.0.0.1:8712 http://127.0.0.1:8713 http://127.0.0.1:8714
```

It checks 73 answers on each, including six writers changing one note at
once, and then compares the backends answer by answer. It expects the notes
as they were seeded and leaves them so; run it before changing notes by hand.

## What each language costs

```bash
python3 apps/notes/benchmark.py
```

times seven kinds of request through each backend, and the same named
queries sent straight to Owl; the difference is what a backend's framework
and driver added. It starts its own Owl server and its own copy of each
backend, so build them first: the Owl server, `go build -o notes-go .` in
the Go backend, `cargo build --release -p notes-rust`, the Node backend's
`pnpm build`, and the Python virtual environment. The results are written
to `web/public/benchmarks.json`; build the page again and they are under
Benchmarks, with a table for each backend and how they were measured.

One client asks one request at a time, so the numbers are the time of one
request and say nothing of how many a backend serves at once.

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
| 3 | Rows came back with their fields in alphabetical order, not the order of the `select`, so the console's table could not show columns as they were asked for. | Fixed after the app was built: a row is written in the order asked for, with a test. A whole row, where no order is asked for, is its id and then the rest by name. |
| 4 | Two `now()` defaults in one insert differed by microseconds, so a new note's `created` and `updated` were not equal. | Fixed: a statement reads the clock once, so every `now()` in it is the same moment. |
| 5 | `nearest` with a null query vector was a type error, and a search on a field that does not exist silently found nothing. | Fixed: no vector finds no rows, as a comparison with null does; a missing field is reported, with the nearest name. |
| 6 | Owl makes no embeddings, so four backends had to agree on one to the last bit. | By design. This is the largest cost in the app, and the conformance run is what holds it together. |
| 7 | `.explain()` on a query with a walk said only "scan notebooks and apply 1 operation(s) in order". | Fixed: it names each step and says when one walks a relationship or runs a query for every row. |
| 8 | It was not known whether a schema can be loaded twice. | It can: sending `schema.oql` again is accepted and changes nothing. |
| 9 | A failure's `message` carried an engine prefix ("Reference error: ", "Schema validation error: ") in front of the sentence. | Fixed: the message is the sentence alone, the same as `problem.message`. |
| 10 | A type error named neither the field nor the parameter, and a refused write's `problem` only repeated the message. | Fixed: "Expected Reference for 'notebook' of 'notes', got Integer", and the problem's code says which refusal it was: `still_referenced`, `missing_reference`, `not_unique`, `check_failed`, `type_mismatch`. |
| 11 | A write has no idempotency key. If the connection drops after a statement was sent, a client cannot tell whether it ran, so no driver retries a write. | Fixed: a write sent with an `Idempotency-Key` is made once however many times it is sent. The server keeps the answer in the same commit as the write, and the four drivers send a key with every write and send it again when the connection fails. |
| 12 | A transaction whose client goes away stays open until the server's idle expiry, 60 seconds by default. | Open; by design, but worth knowing. |
| 13 | Through a JavaScript backend a whole float loses its `.0` and an integer past 2^53 would lose digits, because JSON numbers become one JavaScript type. | A limit of JSON in JavaScript, not of Owl. |
| 14 | `check`, `catalogue`, `backup`, `health` and the report `script` gives back had no written shape. | Fixed: the server's reference now gives each answer's shape, and says fields are added but never renamed or removed. |
| 15 | The server printed a summary with emoji on every `/v1/script`. | Fixed: the server runs scripts without printing; the report is in the answer. |

Findings 9 to 15 came from writing the four drivers. None of them stopped
the work: every driver's tests and every backend's conformance run passed
against the server as it is.

Two things that looked like Owl and were not, both in the first version: its
Rust HTTP client failed about once in ninety concurrent writes on macOS,
because it set a socket timeout on a connection the server had finished
with; and the conformance run at first left a trace on a seeded note, which
made the backends seem to disagree.

### What was not checked

- The page was used by hand in the browser at desktop and phone width: read
  through the Python backend, a note written, ticked and untagged through
  Node, searched through Go, and the insights, console, backup, a refused
  notebook delete and the note's delete through Rust. Not every action was
  tried on every backend; the conformance run is what holds them to one
  another.
- The four backends do not treat a malformed request identically. A field
  of the wrong kind (`"title": 5`) is a 400 in all four, but the message
  differs, and Python and Go read it as an empty title where Node and Rust
  name the field. A trailing slash on a path is accepted by some and not by
  others. The conformance run does not cover these.
- The drivers were tested over plain HTTP only; none was tried over TLS.
- Fourteen notes say nothing about speed.
- `/mcp` was not used.
