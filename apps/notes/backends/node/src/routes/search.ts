import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import { embed } from "../embedding.js";
import { invalid } from "../errors.js";
import { searchAll, searchInNotebook, searchWords, type SearchAllRow } from "../notesdb.js";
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
    // The search inside a notebook gives rows of the same fields.
    let meaning: SearchAllRow[] = [];
    if (vector !== null) {
      meaning = notebook
        ? await searchInNotebook(store.db, { q: vector, k, notebook })
        : await searchAll(store.db, { q: vector, k });
    }
    const words = await searchWords(store.db, { pattern: `%${q}%`, k });
    return { query: q, meaning, words };
  });

  // The embedding by itself, so that the backends can be held to one another.
  app.get("/embed", async (request) => ({ vector: embed(textOf(queryValue(request.query, "text"))) }));
};
