import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";

import { found, invalid } from "../errors.js";
import { newId } from "../ids.js";
import { notebookDelete, notebookInsert, notebooks } from "../notesdb.js";
import { IdParams, NotebookBody } from "../schemas.js";
import { textOf } from "../values.js";
import { userOf, type RouteOptions } from "./context.js";

export const notebookRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  app.get("/notebooks", async () => ({ rows: await notebooks(store.db) }));

  app.post("/notebooks", { schema: { body: NotebookBody } }, async (request, reply) => {
    const name = textOf(request.body.name);
    if (!name) throw invalid("a notebook needs a name");
    const row = await notebookInsert(store.db, {
      id: newId("nb"),
      name,
      owner: userOf(request),
      parent: request.body.parent ?? null,
    });
    return reply.code(201).send({ row });
  });

  // Owl refuses this while notes or notebooks still refer to the notebook.
  app.delete("/notebooks/:id", { schema: { params: IdParams } }, async (request) => {
    const { id } = request.params;
    await found(notebookDelete(store.db, { id }), "notebook", id);
    return { deleted: id };
  });
};
