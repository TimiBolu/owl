import type { FastifyRequest } from "fastify";

import type { Config } from "../config.js";
import type { Store } from "../store.js";

/** What every group of routes is given. */
export interface RouteOptions {
  config: Config;
  store: Store;
}

/** The person acting: the X-User header, or ada. */
export function userOf(request: FastifyRequest): string {
  const header = request.headers["x-user"];
  return (Array.isArray(header) ? header[0] : header) || "ada";
}
