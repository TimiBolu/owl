import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";

import { queryValue, whole } from "../values.js";
import type { RouteOptions } from "./context.js";

/** One list for each insight: the query `stats_<name>` answers each. */
const STATS = ["notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"];

export const insightRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  app.get("/users", async () => ({ rows: await store.run("users") }));

  app.get("/tags", async () => ({ rows: await store.run("tags") }));

  app.get("/stats", async () => {
    const lists = await Promise.all(STATS.map((name) => store.run(`stats_${name}`)));
    return Object.fromEntries(STATS.map((name, at) => [name, lists[at]]));
  });

  app.get("/activity", async (request) => {
    const limit = whole(queryValue(request.query, "limit"), 20, 1, 200);
    return { rows: await store.run("activity_feed", { limit }) };
  });
};
