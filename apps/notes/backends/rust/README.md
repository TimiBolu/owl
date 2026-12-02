# The notes backend in Rust

axum on tokio, over the Owl driver in `drivers/rust`. It writes no query
text and makes no HTTP calls to Owl of its own.

Every named query in `queries.oql` is a function in `src/notesdb.rs`,
written by owlgen. A handler calls the function and fills in its `Params`
struct, so a query that is not there, or a parameter misspelt or left
out, does not compile. Nothing is looked up by name while a request runs.

A row goes to the client as Owl wrote it. Handlers call the form named
with `_as` and ask for `owl_client::Row`, so no field is added, dropped
or reordered on the way, and the four backends answer byte for byte the
same. Where a handler only reads a field, such as a count or a deleted
note's title, it calls the typed form. A query that gives one row says
`Error::NoRow` when there is none, and the handler answers 404.

`queries.oql` is not read while the backend runs. `GET /api/queries`,
which shows the page the queries by name, answers from `notesdb::QUERIES`:
the names and texts owlgen wrote into the module.

```bash
cargo run -p notes-rust
```

It listens on `127.0.0.1:$PORT` (8714) and reads `OWL_URL`
(`http://127.0.0.1:7979`), `OWL_TOKEN` and `NOTES_APP` (the `apps/notes`
folder, for `seed.json` and the built page). The built page is served from
`web/dist` when it is there.

| File | What is in it |
| --- | --- |
| `src/main.rs` | Starts the server. |
| `src/config.rs` | The environment. |
| `src/state.rs` | What handlers share: the Owl client. |
| `src/error.rs` | The one error type, and how Owl's failures become it, "no row" among them. |
| `src/extract.rs` | Bodies, query values, ids and the user, refused in the app's error shape. |
| `src/embedding.rs`, `src/ids.rs`, `src/input.rs` | The rules every backend shares. |
| `src/notesdb.rs` | The named queries as typed functions, and the list of them, written by owlgen and not edited. `main.rs` checks them against Owl's schema at startup. |
| `src/routes/` | The routes, by area. Each runs its queries through `notesdb`. |
| `src/static_files.rs` | The built page, and the 404 for everything else. |

```bash
cargo test -p notes-rust
```

To write `src/notesdb.rs` again after `queries.oql` or `schema.oql` has
changed, start an Owl server that holds the schema, set `OWL_URL` and
`OWL_TOKEN` to it, and from the repository's root run
`cargo run -p owl-client --bin owlgen -- --queries apps/notes/queries.oql --out apps/notes/backends/rust/src/notesdb.rs`.
A test fails while the file is not what owlgen writes now.
