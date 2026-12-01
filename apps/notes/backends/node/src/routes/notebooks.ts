import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";

import { invalid, missing } from "../errors.js";
import { newId } from "../ids.js";
import { IdParams, NotebookBody } from "../schemas.js";
import { textOf } from "../values.js";
import { userOf, type RouteOptions } from "./context.js";

export const notebookRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  app.get("/notebooks", async () => ({ rows: await store.run("notebooks") }));

  app.post("/notebooks", { schema: { body: NotebookBody } }, async (request, reply) => {
    const name = textOf(request.body.name);
    if (!name) throw invalid("a notebook needs a name");
    const rows = await store.run("notebook_insert", {
      id: newId("nb"),
      name,
      owner: userOf(request),
      parent: request.body.parent ?? null,
    });
    return reply.code(201).send({ row: rows[0] });
  });

  // Owl refuses this while notes or notebooks still refer to the notebook.
  app.delete("/notebooks/:id", { schema: { params: IdParams } }, async (request) => {
    const { id } = request.params;
    const deleted = await store.run("notebook_delete", { id });
    if (deleted.length === 0) throw missing("notebook", id);
    return { deleted: id };
  });
};
