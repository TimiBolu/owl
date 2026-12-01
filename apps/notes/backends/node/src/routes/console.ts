import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import type { Store } from "../store.js";

import { invalid } from "../errors.js";
import { ConsoleBody } from "../schemas.js";
import { textOf } from "../values.js";
import type { RouteOptions } from "./context.js";

function typed(body: { query?: string | null }): string {
  const query = textOf(body.query);
  if (!query) throw invalid("write a query");
  return query;
}

/** What a person types is only ever read, and only for so long. */
async function readOnly(store: Store, query: string): Promise<{ rows: unknown[] }> {
  return { rows: await store.db.query(query, undefined, { readOnly: true, maxMs: 2000, maxRows: 5000 }) };
}

// The one place the backend sends Owl text that is not from queries.oql:
// what the person typed into the console.
export const consoleRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  const schema = { body: ConsoleBody };

  app.post("/console/check", { schema }, (request) => store.db.check(typed(request.body)));

  app.post("/console/run", { schema }, (request) => readOnly(store, typed(request.body)));

  app.post("/console/explain", { schema }, (request) =>
    readOnly(store, `${typed(request.body).replace(/;+$/, "").trimEnd()}\n.explain()`),
  );
};
