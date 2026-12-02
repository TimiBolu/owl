import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";

import { found, invalid } from "../errors.js";
import { newId } from "../ids.js";
import { linkDelete, linkInsert } from "../notesdb.js";
import { IdParams, LinkBody } from "../schemas.js";
import { textOf } from "../values.js";
import { userOf, type RouteOptions } from "./context.js";

export const linkRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  app.post("/links", { schema: { body: LinkBody } }, async (request, reply) => {
    const source = textOf(request.body.source);
    const target = textOf(request.body.target);
    const kind = textOf(request.body.kind) || "see also";
    if (!source || !target || source === target) throw invalid("a link runs from one note to another");
    const id = newId("l");
    await store.db.transaction(async (tx) => {
      await linkInsert(tx, { id, source, target, kind });
      await store.record(tx, userOf(request), `linked to ${target}`, source);
    });
    return reply.code(201).send({ row: { id } });
  });

  app.delete("/links/:id", { schema: { params: IdParams } }, async (request) => {
    const { id } = request.params;
    await found(linkDelete(store.db, { id }), "link", id);
    return { deleted: id };
  });
};
