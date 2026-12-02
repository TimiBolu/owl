import { readFile } from "node:fs/promises";
import { join } from "node:path";

import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import { loadQueries } from "owl-client";

import { noteVector } from "../embedding.js";
import { seeded } from "../notesdb.js";
import { countWords } from "../values.js";
import type { RouteOptions } from "./context.js";

interface SeedNote {
  title: string;
  body: string;
  tags: string[];
  [field: string]: unknown;
}

interface Seed {
  users: object[];
  notebooks: object[];
  notes: SeedNote[];
  links: object[];
}

/** Notebooks refer to users, notes to notebooks, links to notes. */
const SEED_ORDER = ["users", "notebooks", "notes", "links"] as const;

export const systemRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { config, store }) => {
  app.get("/health", async () => ({ backend: config.backend, language: config.language, owl: await store.db.health() }));

  app.get("/catalogue", () => store.db.catalogue());

  app.post("/backup", () => store.db.backup());

  // Fill an empty database from seed.json. A database with users in it is left alone.
  app.post("/seed", async () => {
    const users = await seeded(store.db);
    if ((users.count ?? 0) > 0) return { seeded: false };
    const seed = JSON.parse(await readFile(join(config.notesApp, "seed.json"), "utf8")) as Seed;
    for (const note of seed.notes) {
      note["words"] = countWords(note.body);
      note["embedding"] = noteVector(note.title, note.body, note.tags);
    }
    const inserted: Record<string, number> = {};
    for (const collection of SEED_ORDER) {
      inserted[collection] = (await store.db.insert(collection, seed[collection])).length;
    }
    return { seeded: true, inserted };
  });

  // The app's own queries, so the page can show what it asked. This is the
  // one use of queries.oql when the backend runs: the page is shown each
  // query's name and text as the file has them, and the functions in
  // notesdb.ts keep their text to themselves.
  const queries = loadQueries(join(config.notesApp, "queries.oql"));
  app.get("/queries", async () => ({
    rows: [...queries.names].sort().map((name) => ({ name, query: queries.get(name) })),
  }));
};
