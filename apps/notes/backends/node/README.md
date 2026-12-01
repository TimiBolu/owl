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
`NOTES_APP` (the `apps/notes` folder, found from where this one is).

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
| `src/store.ts` | The Owl client and the named queries of `queries.oql`, both from the driver. |
| `src/notesdb.ts` | The queries of `queries.oql` as typed functions, written by the driver's `owlgen` and not edited by hand. Its `verify` is called when the backend starts. To write it again, with `OWL_URL` and `OWL_TOKEN` set to an Owl server that holds the schema: `pnpm generate`. |
| `src/errors.ts` | The error shape, and how an Owl failure or a Fastify one becomes it. |
| `src/schemas.ts` | The request bodies, in TypeBox. |
| `src/embedding.ts`, `src/ids.ts`, `src/values.ts` | The embedding, the ids, and how text and numbers from a client are read. |
| `src/routes/` | The routes by area: notebooks, notes, links, search, insights, the console, and the rest. |

There is no query text here, no HTTP call to Owl and no retry loop. A route
runs named queries through the driver, and a change that must commit with
its activity row is handed to the driver's `transaction`.

A row from Owl is passed on as it came. There are no response schemas on
purpose: Fastify would serialise through them, and a row's fields must stay
in the order the query asked for.
