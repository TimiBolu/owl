# The notes backend in Rust

axum on tokio, over the Owl driver in `drivers/rust`. It holds no query
text and makes no HTTP calls to Owl of its own.

```bash
cargo run -p notes-rust
```

It listens on `127.0.0.1:$PORT` (8714) and reads `OWL_URL`
(`http://127.0.0.1:7979`), `OWL_TOKEN` and `NOTES_APP` (the `apps/notes`
folder). The built page is served from `web/dist` when it is there.

| File | What is in it |
| --- | --- |
| `src/main.rs` | Starts the server. |
| `src/config.rs` | The environment. |
| `src/state.rs` | What handlers share: the Owl client and the named queries. |
| `src/error.rs` | The one error type, and how Owl's failures become it. |
| `src/extract.rs` | Bodies, query values, ids and the user, refused in the app's error shape. |
| `src/embedding.rs`, `src/ids.rs`, `src/input.rs` | The rules every backend shares. |
| `src/notesdb.rs` | The named queries as typed functions, written by owlgen and not edited. `main.rs` checks them against Owl's schema at startup. |
| `src/routes/` | The routes, by area. |
| `src/static_files.rs` | The built page, and the 404 for everything else. |

```bash
cargo test -p notes-rust
```

To write `src/notesdb.rs` again after `queries.oql` or `schema.oql` has
changed, start an Owl server that holds the schema, set `OWL_URL` and
`OWL_TOKEN` to it, and from the repository's root run
`cargo run -p owl-client --bin owlgen -- --queries apps/notes/queries.oql --out apps/notes/backends/rust/src/notesdb.rs`.
A test fails while the file is not what owlgen writes now.
