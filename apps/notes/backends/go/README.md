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
| `main.go` | Reads the settings, opens the store, starts Gin. |
| `internal/config` | `PORT`, `OWL_URL`, `OWL_TOKEN`, `NOTES_APP`. |
| `internal/store` | The driver's client and the named queries of `queries.oql`. A handler names a query; no query text is in this backend. |
| `internal/notesdb` | Every query of `queries.oql` as a Go function with typed parameters and rows, written by `owlgen`. `main.go` calls its `Verify` when the backend starts, which says in the log if the queries no longer fit Owl's schema. To write it again, start Owl with the schema, set `OWL_URL` and `OWL_TOKEN`, and run `go generate ./internal/notesdb`. The handlers do not use it yet: they pass rows on as Owl wrote them, as below. |
| `internal/embedding` | A note's text as a vector, the rule every backend shares. |
| `internal/ids` | Ids for new rows. |
| `internal/apierror` | The one shape of a refusal, and how Owl's failures map to it. |
| `internal/api` | `api.go` the routes; `middleware.go` CORS, panics, the JSON-object rule; `requests.go` the request bodies and their rules; `params.go` the query string; `answers.go` response shapes; then the handlers by area: `notes.go`, `notebooks.go`, `links.go`, `search.go`, `insights.go`, `console.go`, `system.go`, `static.go`. |

Three things to know before changing it:

- **Rows are passed on as Owl wrote them.** The driver's `QueryRaw` gives
  each row as JSON, and the handlers send that on, so a row's fields stay in
  the order the query asked for. A handler that must look at a field decodes
  just that field (`readRow`). Do not decode a row into a map and send the
  map.
- **A change and its activity line are one transaction**, through the
  driver's `Transaction`, which runs the work again when another change to
  the same note commits first. After three attempts the client gets Owl's
  409. There is no retry code here.
- **A request body is a struct with rules.** `binding` tags are checked by
  Gin's validator and the `msg` tag is what the client is told. `bind` turns
  anything Gin, the JSON decoder or the validator objects to into a 400 in
  the backend's own shape.
