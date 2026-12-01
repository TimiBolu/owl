# Notes backend in Python

FastAPI, Pydantic and uvicorn, over the Owl driver in
[`drivers/python`](../../../../drivers/python). The routes, statuses and
messages are the ones in [the app's README](../../README.md), the same as
the other three backends.

## Running it

Python 3.10 or later. From this folder, once:

```bash
python3.13 -m venv .venv && .venv/bin/pip install -r requirements.txt
```

Then, with an Owl server running and the schema loaded (see the app's
README):

```bash
.venv/bin/python -m notes_backend
```

It reads `PORT` (8711), `OWL_URL` (`http://127.0.0.1:7979`), `OWL_TOKEN`
(`notes-dev-token`, a made-up value for a server on your own machine) and
`NOTES_APP` (the `apps/notes` folder, found from where this code is).

## How it is put together

| File | What is in it |
| --- | --- |
| `notes_backend/app.py` | Puts the app together. |
| `notes_backend/config.py` | The settings, from the environment. |
| `notes_backend/database.py` | The driver's client and the named queries from `queries.oql`. |
| `notes_backend/notesdb.py` | The queries as typed functions, written by the driver's generator; `verify` is called when the backend starts. To write it again, with `OWL_URL` and `OWL_TOKEN` set to an Owl server that holds the schema: `.venv/bin/python -m owl_client.gen --queries ../../queries.oql --out notes_backend/notesdb.py`. |
| `notes_backend/inputs.py` | The typed bodies and query parameters, and who is asking. |
| `notes_backend/errors.py` | Every failure as `{"error": {code, message, problem?}}`. |
| `notes_backend/embedding.py`, `ids.py` | The embedding and the ids, as the app's README specifies them. |
| `notes_backend/cors.py` | Any origin may call. |
| `notes_backend/static.py` | The built page, from `web/dist`. |
| `notes_backend/routes/` | The routes: `service`, `notebooks`, `notes`, `links`, `search`, `insights`, `console`. |

There is no query text here except what a person types into the console,
and no HTTP to Owl, no retry loop and no reading of `queries.oql`: those
are the driver's.

Three things are done differently from a plain FastAPI app, so that the
four backends answer alike:

- A request FastAPI would refuse with its own 422 is answered 400
  `invalid_request`, and an unknown path or method 404 `not_found`, both in
  the app's error shape.
- The body is read by the backend, not by FastAPI, so that no body counts
  as `{}` and the content type does not matter.
- FastAPI's `/docs`, `/redoc` and `/openapi.json` are off, and a path with
  a trailing slash is not redirected.

## Testing

The parts that need no Owl server:

```bash
.venv/bin/python -m unittest discover -t . -s tests
```

The whole backend, against a running one:

```bash
python3 ../../conformance.py http://127.0.0.1:8711
```
