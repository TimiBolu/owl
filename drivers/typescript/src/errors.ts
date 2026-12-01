/**
 * A failure of a statement as data a program can act on: where it is, and
 * which names do exist. The server sends it with failures of a statement
 * and with a refused `check`.
 */
export interface Problem {
  /** `parse_error`, `unknown_collection`, `unknown_name`, `unknown_function`, `type_mismatch`, `read_only`, `over_budget` or `rejected`. */
  code: string;
  message: string;
  /** Where the statement stops being OQL, counted from one. */
  line?: number;
  column?: number;
  /** The name that was probably meant. */
  suggestion?: string;
  /** For each collection the message names, the fields and relationships it does have. */
  names?: Record<string, string[]>;
}

/**
 * A failure reported by the server, unchanged: the HTTP `status`, the
 * server's `code` (`conflict`, `rejected`, `parse_error`, `invalid_request`,
 * `read_only`, `over_budget`, `no_such_transaction`, `stale_replica`,
 * `unauthorized`, `not_found`, `internal`), its `message` and, for a statement, its
 * `problem`.
 */
export class OwlError extends Error {
  readonly status: number;
  readonly code: string;
  readonly problem: Problem | undefined;

  constructor(status: number, code: string, message: string, problem?: Problem, options?: ErrorOptions) {
    super(message, options);
    this.name = "OwlError";
    this.status = status;
    this.code = code;
    this.problem = problem;
  }

  /**
   * Whether this is a commit refused because another commit changed a
   * document the transaction wrote. Nothing was applied, and running the
   * transaction again from the start is the remedy.
   */
  get isConflict(): boolean {
    return this.code === "conflict";
  }

  /**
   * Whether this is a query refused because the server has not reached
   * the commit asked for with `minLsn`. Ask again shortly, or ask the
   * server that took the write.
   */
  get isStale(): boolean {
    return this.code === "stale_replica";
  }
}

/**
 * The server could not be reached, or did not answer in time. There is no
 * HTTP response, so `status` is 0; `code` is `owl_unreachable`. A write outside a
 * transaction, and a commit, are sent again before this is thrown; if it
 * still is, whether the write was applied is not known. A query marked
 * read-only is sent once.
 */
export class OwlUnreachableError extends OwlError {
  constructor(url: string, cause: unknown) {
    super(0, "owl_unreachable", `the Owl server at ${url} did not answer: ${reasonOf(cause)}`, undefined, { cause });
    this.name = "OwlUnreachableError";
  }
}

/** Whether `error` is a commit that lost to another commit. */
export function isConflict(error: unknown): boolean {
  return error instanceof OwlError && error.isConflict;
}

/** Whether `error` is a query refused by a server behind the commit asked for. */
export function isStale(error: unknown): boolean {
  return error instanceof OwlError && error.isStale;
}

/** fetch says only "fetch failed"; the reason is in the cause beneath it. */
function reasonOf(error: unknown): string {
  if (!(error instanceof Error)) return String(error);
  if (error.cause !== undefined) return reasonOf(error.cause);
  const code = (error as { code?: unknown }).code;
  return error.message || (typeof code === "string" ? code : error.name);
}
