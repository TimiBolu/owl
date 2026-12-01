import { join } from "node:path";

import cors from "@fastify/cors";
import fastifyStatic from "@fastify/static";
import type { TypeBoxTypeProvider } from "@fastify/type-provider-typebox";
import Fastify, { type FastifyInstance, type FastifyReply } from "fastify";

import type { Config } from "./config.js";
import { ApiError, nothingAt, toApiError } from "./errors.js";
import { NOT_JSON, apiRoutes } from "./routes/api.js";
import { Store } from "./store.js";

/**
 * The whole backend as a Fastify app, not yet listening.
 *
 * Fastify's own refusals (a route that is not there, a body that is not
 * JSON, a body its schema will not take) are all answered in the shape the
 * four notes backends share: `{"error": {code, message, problem?}}`.
 */
export async function buildApp(config: Config): Promise<FastifyInstance> {
  const app = Fastify({
    routerOptions: { ignoreTrailingSlash: true },
    ajv: {
      // A field of the wrong kind is refused, not quietly turned into the
      // right kind, and fields a route does not know are left alone.
      customOptions: { coerceTypes: false, removeAdditional: false },
    },
    // A URL the router cannot read never reaches the error handler below.
    frameworkErrors(error, _request, reply) {
      void (reply as FastifyReply).code(400).send(new ApiError(400, "invalid_request", error.message).body());
    },
  }).withTypeProvider<TypeBoxTypeProvider>();

  // One parser for every body, whatever Content-Type it came with. It
  // never refuses: a route that is not there must answer 404 even when its
  // body is nonsense, so judging the body is left to the /api routes.
  app.removeAllContentTypeParsers();
  app.addContentTypeParser("*", { parseAs: "string" }, (_request, text, done) => {
    if (text === "") return done(null, undefined);
    try {
      done(null, JSON.parse(text as string));
    } catch {
      done(null, NOT_JSON);
    }
  });

  app.setErrorHandler((error, request, reply) => {
    const failure = toApiError(error);
    if (failure.status >= 500 && failure.code === "internal") request.log.error(error);
    void reply.code(failure.status).send(failure.body());
  });

  app.setNotFoundHandler((request, reply) => {
    const path = request.url.split("?", 1)[0] ?? request.url;
    const failure = nothingAt(path.startsWith("/api/") ? `${request.method} ${path}` : path);
    void reply.code(failure.status).send(failure.body());
  });

  await app.register(cors, {
    origin: "*",
    methods: ["GET", "POST", "PUT", "DELETE", "OPTIONS"],
    allowedHeaders: ["Content-Type", "X-User"],
    // Answer any OPTIONS request, not only a well-formed preflight.
    strictPreflight: false,
  });

  await app.register(apiRoutes, { prefix: "/api", config, store: new Store(config) });

  // The built page. The folder may not be there yet; then every path
  // outside /api is the 404 above.
  await app.register(fastifyStatic, {
    root: join(config.notesApp, "web", "dist"),
    allowedPath: (path) => !path.startsWith("/api/"),
    cacheControl: false,
    setHeaders: (reply) => {
      void reply.header("Cache-Control", "no-store");
    },
  });

  return app;
}
