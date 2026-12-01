import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import type { Row } from "owl-client";

import { embed } from "../embedding.js";
import { invalid } from "../errors.js";
import { queryValue, textOf, whole } from "../values.js";
import type { RouteOptions } from "./context.js";

export const searchRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  // Two searches of the same text: by meaning, through the vector index,
  // and by the words themselves.
  app.get("/search", async (request) => {
    const q = textOf(queryValue(request.query, "q"));
    if (!q) throw invalid("say what to search for");
    const k = whole(queryValue(request.query, "k"), 5, 1, 50);
    const notebook = queryValue(request.query, "notebook") || null;
    const vector = embed(q);
    let meaning: Row[] = [];
    if (vector !== null) {
      meaning = notebook
        ? await store.run("search_in_notebook", { q: vector, k, notebook })
        : await store.run("search_all", { q: vector, k });
    }
    const words = await store.run("search_words", { pattern: `%${q}%`, k });
    return { query: q, meaning, words };
  });

  // The embedding by itself, so that the backends can be held to one another.
  app.get("/embed", async (request) => ({ vector: embed(textOf(queryValue(request.query, "text"))) }));
};
