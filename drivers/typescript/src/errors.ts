/**
 * A failure of a statement as data a program can act on: where it is, and
 * which names do exist. The server sends it with failures of a statement
 * and with a refused `check`.
 */
export interface Problem {
  /**
   * `parse_error`, `unknown_collection`, `unknown_name`, `unknown_function`,
   * `type_mismatch`, `read_only`, `over_budget`, `rejected`, or the kind of
   * a refused write: `not_unique`, `missing_reference`, `still_referenced`,
   * `check_failed`.
   */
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

  /**
   * The code of the server's `problem` for a statement it refused:
   * `not_unique`, `still_referenced`, `missing_reference`, `check_failed`,
   * `type_mismatch`, `unknown_name` and the rest. It is empty when the
   * failure has no problem.
   */
  get problemCode(): string {
    return this.problem?.code ?? "";
  }

  /** Whether this is a write refused because a value that must be unique is already there. */
  get isNotUnique(): boolean {
    return this.problemCode === "not_unique";
  }

  /** Whether this is a write refused because it refers to a row that is not there. */
  get isMissingReference(): boolean {
    return this.problemCode === "missing_reference";
  }

  /** Whether this is a delete refused because other rows still refer to the row. */
  get isStillReferenced(): boolean {
    return this.problemCode === "still_referenced";
  }

  /** Whether this is a write refused by a schema's check. */
  get isCheckFailed(): boolean {
    return this.problemCode === "check_failed";
  }
}

/** Thrown by `one`, and by the functions owlgen writes for a query that gives one row, when there is none. */
export class OwlNoRowError extends Error {
  constructor() {
    super("the statement gave no row");
    this.name = "OwlNoRowError";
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

/** The code of the server's problem for a refused statement, or `""` when `error` is not one. */
export function problemCode(error: unknown): string {
  return error instanceof OwlError ? error.problemCode : "";
}

/** Whether `error` is a write refused because a value that must be unique is already there. */
export function isNotUnique(error: unknown): boolean {
  return problemCode(error) === "not_unique";
}

/** Whether `error` is a write refused because it refers to a row that is not there. */
export function isMissingReference(error: unknown): boolean {
  return problemCode(error) === "missing_reference";
}

/** Whether `error` is a delete refused because other rows still refer to the row. */
export function isStillReferenced(error: unknown): boolean {
  return problemCode(error) === "still_referenced";
}

/** Whether `error` is a write refused by a schema's check. */
export function isCheckFailed(error: unknown): boolean {
  return problemCode(error) === "check_failed";
}

/** fetch says only "fetch failed"; the reason is in the cause beneath it. */
function reasonOf(error: unknown): string {
  if (!(error instanceof Error)) return String(error);
  if (error.cause !== undefined) return reasonOf(error.cause);
  const code = (error as { code?: unknown }).code;
  return error.message || (typeof code === "string" ? code : error.name);
}
