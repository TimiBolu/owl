# The notes backend in Go

[Gin](https://github.com/gin-gonic/gin) for HTTP, and the Owl driver in
[`drivers/go`](../../../../drivers/go) for everything said to Owl. The
routes, statuses and messages are those of [`apps/notes/README.md`](../../README.md),
the same in every backend.

## Run it

An Owl server with the schema loaded must be up first; see the app's README.

```bash
cd apps/notes/backends/go
go run .
```

or build a binary (`notes-go` is ignored by git):

```bash
go build -o notes-go . && ./notes-go
```

| Variable | Default | |
| --- | --- | --- |
| `PORT` | `8713` | Listens on `127.0.0.1`. |
| `OWL_URL` | `http://127.0.0.1:7979` | The Owl server. |
| `OWL_TOKEN` | `notes-dev-token` | A made-up value for a server on your own machine. |
| `NOTES_APP` | found from this folder | The `apps/notes` folder: `queries.oql`, `seed.json`, `web/dist`. |
| `GIN_MODE` | `release` | `debug` prints the routes and each request. |

## Test it

```bash
go vet ./... && go test ./...
```

These cover what the backend answers by itself: refusals, CORS, the built
page, the embedding. What it answers with Owl behind it is held by the
conformance run, against a running backend:

```bash
python3 apps/notes/conformance.py http://127.0.0.1:8713
```

## How it is laid out

| Where | What |
| --- | --- |
| `main.go` | Reads the settings, opens the store, checks the queries against Owl's schema, starts Gin. |
| `internal/config` | `PORT`, `OWL_URL`, `OWL_TOKEN`, `NOTES_APP`. |
| `internal/store` | The driver's client. It also reads `queries.oql` as text, only for `GET /api/queries`, which shows the page what the app asks. No query is run from that text. |
| `internal/notesdb` | Every query of `queries.oql` as a Go function with typed parameters and rows, written by `owlgen`. This is how the handlers run every query. `queries.go` is not edited by hand. `main.go` calls its `Verify` when the backend starts, which says in the log if the queries no longer fit Owl's schema. To write it again after `queries.oql` or the schema has changed, start Owl with the schema, set `OWL_URL` and `OWL_TOKEN`, and run `go generate ./internal/notesdb`. |
| `internal/embedding` | A note's text as a vector, the rule every backend shares. |
| `internal/ids` | Ids for new rows. |
| `internal/apierror` | The one shape of a refusal, and how Owl's failures map to it. |
| `internal/api` | `api.go` the routes; `middleware.go` CORS, panics, the JSON-object rule; `requests.go` the request bodies and their rules; `params.go` the query string; `answers.go` response shapes; then the handlers by area: `notes.go`, `notebooks.go`, `links.go`, `search.go`, `insights.go`, `console.go`, `system.go`, `static.go`. |

Four things to know before changing it:

- **A query is a function call.** For the query `note_pin` there is
  `notesdb.NotePin(ctx, db, notesdb.NotePinParams{ID: id})`. `db` is the
  client, or the `*owl.Tx` inside a transaction. A parameter with the wrong
  name or type does not compile. An optional parameter is a pointer, and nil
  reaches Owl as null, which the list queries read as "any". A query that
  gives one row at most returns `owl.ErrNoRow` when there is none; the
  handler turns that into the 404 (`noSuchNote`, `sendDeletedOr`). A change
  whose row nobody reads passes its error through `written`, which lets
  "no row" go.
- **Rows are passed on as Owl wrote them.** A handler that sends rows to the
  client calls the `As[json.RawMessage]` form, such as
  `notesdb.NotesListAs[json.RawMessage]`, which gives each row as the JSON
  Owl wrote, so a row's fields stay in the order the query asked for. The
  conformance run compares the backends byte for byte, so do not send a
  typed row or a map in its place. A handler that must also look at a field
  of a row it sends decodes just that field (`readRow`). The typed form
  (`notesdb.NotesCount`, `notesdb.NoteText`) is for rows the handler reads
  and does not send.
- **A change and its activity line are one transaction**, through the
  driver's `Transaction`, which runs the work again when another change to
  the same note commits first. After three attempts the client gets Owl's
  409. There is no retry code here.
- **A request body is a struct with rules.** `binding` tags are checked by
  Gin's validator and the `msg` tag is what the client is told. `bind` turns
  anything Gin, the JSON decoder or the validator objects to into a 400 in
  the backend's own shape.
