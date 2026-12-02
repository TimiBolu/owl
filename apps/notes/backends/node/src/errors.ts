import { OwlError, OwlNoRowError, OwlUnreachableError } from "owl-client";

/** A refusal in the shape every notes backend answers with: `{"error": {code, message, problem?}}`. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly problem: unknown;

  constructor(status: number, code: string, message: string, problem?: unknown) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.problem = problem;
  }

  body(): { error: { code: string; message: string; problem?: unknown } } {
    const error: { code: string; message: string; problem?: unknown } = { code: this.code, message: this.message };
    if (this.problem !== undefined && this.problem !== null) error.problem = this.problem;
    return { error };
  }
}

export const invalid = (message: string): ApiError => new ApiError(400, "invalid_request", message);

export const missing = (what: string, id: string): ApiError => new ApiError(404, "not_found", `no ${what} has the id ${id}`);

/**
 * The row of a query that gives one row, asked for by id. A query with no
 * row throws an OwlNoRowError, and here that is the 404 for `what`.
 */
export async function found<R>(row: Promise<R>, what: string, id: string): Promise<R> {
  try {
    return await row;
  } catch (error) {
    if (error instanceof OwlNoRowError) throw missing(what, id);
    throw error;
  }
}

/** `what` is a path, or for an /api path the method and the path. */
export const nothingAt = (what: string): ApiError => new ApiError(404, "not_found", `there is nothing at ${what}`);

/** Any error a request can end in, as the refusal to answer with. */
export function toApiError(error: unknown): ApiError {
  if (error instanceof ApiError) return error;
  if (error instanceof OwlUnreachableError) return new ApiError(502, error.code, error.message);
  // Owl's refusals are passed on with Owl's status and words.
  if (error instanceof OwlError) return new ApiError(error.status, error.code, error.message, error.problem);
  if (isFrameworkError(error)) {
    if (error.validation) return invalid(`the request is not as this route takes it: ${error.message}`);
    // Fastify's own refusals of a request, such as a body that is too large.
    if (error.statusCode !== undefined && error.statusCode >= 400 && error.statusCode < 500) {
      return new ApiError(error.statusCode, "invalid_request", error.message);
    }
  }
  return new ApiError(500, "internal", error instanceof Error ? error.message : String(error));
}

interface FrameworkError extends Error {
  statusCode?: number;
  validation?: unknown;
}

function isFrameworkError(error: unknown): error is FrameworkError {
  return error instanceof Error && ("statusCode" in error || "validation" in error);
}
