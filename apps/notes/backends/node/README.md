# The notes backend in Node.js

Fastify and TypeScript, over the Owl driver in
[`drivers/typescript`](../../../../drivers/typescript). The routes, statuses
and messages are those of every notes backend: see
[the app's README](../../README.md).

## Running it

The driver is used from its folder, so build it first:

```bash
cd drivers/typescript && pnpm install && pnpm build
```

```bash
cd apps/notes/backends/node && pnpm install && pnpm build && pnpm start
```

It needs an Owl server with the schema loaded, as the app's README says. It
reads `PORT` (8712), `OWL_URL` (`http://127.0.0.1:7979`), `OWL_TOKEN`
(`notes-dev-token`, a made-up value for a server on your own machine) and
`NOTES_APP` (the `apps/notes` folder, found from where this one is; its
`seed.json` and the built page in `web/dist` are read from it).

`pnpm typecheck` checks the types without building. The test is the app's
conformance run:

```bash
python3 apps/notes/conformance.py http://127.0.0.1:8712
```

## How it is put together

| File | What it is |
| --- | --- |
| `src/server.ts` | Reads the configuration and listens. |
| `src/app.ts` | The Fastify app: the body parser, CORS, the built page, and Fastify's own refusals put in the app's error shape. |
| `src/config.ts` | The environment. |
| `src/store.ts` | The Owl client, and how a change is noted in the activity feed. |
| `src/notesdb.ts` | The queries of `queries.oql` as typed functions, written by the driver's `owlgen` and not edited by hand. Every route runs its queries through these. Its `verify` is called when the backend starts, and its `queries` is what `GET /api/queries` answers from. To write it again, with `OWL_URL` and `OWL_TOKEN` set to an Owl server that holds the schema: `pnpm generate`. |
| `src/errors.ts` | The error shape, and how an Owl failure or a Fastify one becomes it. `found` turns a query that gave no row into the 404. |
| `src/schemas.ts` | The request bodies, in TypeBox. |
| `src/embedding.ts`, `src/ids.ts`, `src/values.ts` | The embedding, the ids, and how text and numbers from a client are read. |
| `src/routes/` | The routes by area: notebooks, notes, links, search, insights, the console, and the rest. |

There is no query text written here, no HTTP call to Owl and no retry loop.
A route calls the function `notesdb.ts` has for a query, such as
`notesList(store.db, { ... })`, so a parameter left out or misspelt does not
compile. A change that must commit with its activity row is handed to the
driver's `transaction`, and the same functions take the transaction in
place of the client.

A query that gives one row at most gives the row, and throws the driver's
`OwlNoRowError` when there is none. For a note, notebook or link asked for
by id that is the 404, and `found` in `src/errors.ts` makes it so.

`queries.oql` is not read when the backend runs. `GET /api/queries` shows
the page each query's name and text from `queries`, the list `notesdb.ts`
exports of them, and no query is looked up by name to be run. The file is
read once, by `pnpm generate`.

A row from Owl is passed on as it came. There are no response schemas on
purpose: Fastify would serialise through them, and a row's fields must stay
in the order the query asked for.
