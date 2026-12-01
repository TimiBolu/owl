import type { FastifyPluginAsync } from "fastify";

import { invalid } from "../errors.js";
import { consoleRoutes } from "./console.js";
import type { RouteOptions } from "./context.js";
import { insightRoutes } from "./insights.js";
import { linkRoutes } from "./links.js";
import { notebookRoutes } from "./notebooks.js";
import { noteRoutes } from "./notes.js";
import { searchRoutes } from "./search.js";
import { systemRoutes } from "./system.js";

/** What the body parser hands on when the body was not JSON. */
export const NOT_JSON = Symbol("not JSON");

/** Everything under /api. */
export const apiRoutes: FastifyPluginAsync<RouteOptions> = async (app, { config, store }) => {
  // Not the options as given: they carry this plugin's own prefix.
  const options: RouteOptions = { config, store };
  // Every route takes a JSON object or nothing, whatever its method. This
  // runs before a route's own schema, so the schema only ever sees an object.
  app.addHook("preValidation", async (request) => {
    const body: unknown = request.body;
    if (body === undefined) {
      request.body = {};
    } else if (typeof body !== "object" || body === null || Array.isArray(body)) {
      throw invalid("the body is not a JSON object");
    }
  });

  await app.register(systemRoutes, options);
  await app.register(insightRoutes, options);
  await app.register(notebookRoutes, options);
  await app.register(noteRoutes, options);
  await app.register(linkRoutes, options);
  await app.register(searchRoutes, options);
  await app.register(consoleRoutes, options);
};
