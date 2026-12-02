import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import type { Querier } from "owl-client";

import {
  activityFeed,
  statsAttention,
  statsAuthors,
  statsLongest,
  statsMonths,
  statsNotebooks,
  statsOwners,
  statsProgress,
  statsSharedTags,
  statsSizes,
  statsThemes,
  statsTodos,
  tags,
  users,
} from "../notesdb.js";

import { queryValue, whole } from "../values.js";
import type { RouteOptions } from "./context.js";

/** One list for each insight, in the order they are answered: the query `stats_<name>` answers each. */
const STATS: ReadonlyArray<readonly [name: string, query: (db: Querier) => Promise<unknown[]>]> = [
  ["notebooks", statsNotebooks],
  ["months", statsMonths],
  ["authors", statsAuthors],
  ["longest", statsLongest],
  ["shared_tags", statsSharedTags],
  ["themes", statsThemes],
  ["todos", statsTodos],
  ["progress", statsProgress],
  ["attention", statsAttention],
  ["sizes", statsSizes],
  ["owners", statsOwners],
];

export const insightRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  app.get("/users", async () => ({ rows: await users(store.db) }));

  app.get("/tags", async () => ({ rows: await tags(store.db) }));

  app.get("/stats", async () => {
    const lists = await Promise.all(STATS.map(([, query]) => query(store.db)));
    return Object.fromEntries(STATS.map(([name], at) => [name, lists[at]]));
  });

  app.get("/activity", async (request) => {
    const limit = whole(queryValue(request.query, "limit"), 20, 1, 200);
    return { rows: await activityFeed(store.db, { limit }) };
  });
};
