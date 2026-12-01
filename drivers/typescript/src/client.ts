import { randomUUID } from "node:crypto";
import { setTimeout as sleep } from "node:timers/promises";

import { OwlError, OwlUnreachableError, isConflict, type Problem } from "./errors.js";
import type { Typed } from "./typed.js";

/** The values of a query's `$name` parameters. */
export type Params = Record<string, unknown>;

/**
 * One result row. Its fields are in the order the query asked for them. A
 * timestamp is RFC 3339 text and a reference is the id of the document it
 * points at.
 */
export type Row = Record<string, unknown>;

export interface ClientOptions {
  /** Sent as the bearer token on every request. */
  token?: string;
  /** How many times `transaction` runs its work before giving up on a conflict. The default is 3. */
  transactionAttempts?: number;
  /**
   * How many more times a write is sent when the server gave no answer.
   * The default is 2; 0 sends it once. A query marked `readOnly` is always
   * sent once. See `Client.query`.
   */
  writeRetries?: number;
  /** Give up on a request after this long. The default is to wait. */
  timeoutMs?: number;
  /** Used in place of the built-in `fetch`, for a proxy, a connection pool or a test. */
  fetch?: typeof globalThis.fetch;
}

export interface QueryOptions {
  /**
   * Refuse the statement if it would write. Outside a transaction, a
   * statement so marked is sent once, with no idempotency key.
   */
  readOnly?: boolean;
  /**
   * The statement is known not to write, so it is sent once, with no
   * idempotency key. Unlike `readOnly` it asks nothing of the server: say
   * it only of a statement `check` said does not write. The functions
   * owlgen writes use it.
   */
  reads?: boolean;
  /**
   * Answer only from a server that has reached this commit number, such as
   * another client's `lastLsn`. A server that has not refuses with
   * `stale_replica` (see `isStale`), and the query is not sent again.
   */
  minLsn?: number;
  /** Stop the statement if it runs longer than this. */
  maxMs?: number;
  /** Stop the statement if it reads more rows than this. */
  maxRows?: number;
}

export interface Health {
  status: string;
  version: string;
}

/**
 * What `check` says of a statement, without running it. For one it
 * accepts: whether it writes, whether it gives one row at most (`one`),
 * the parameters it `takes` with their types, and the fields of each row
 * it `gives`, in order, or null when the rows cannot be told beforehand.
 */
export type Check =
  | {
      ok: true;
      collection: string;
      writes: boolean;
      one: boolean;
      parameters: string[];
      takes: Typed[];
      gives: Typed[] | null;
    }
  | { ok: false; problem: Problem };

/**
 * What runs a statement: a `Client`, or a `Transaction` to run it inside
 * one. The functions owlgen writes take one, so each can be used either way.
 */
export interface Querier {
  query<R = Row>(text: string, params?: Params, options?: QueryOptions): Promise<R[]>;
}

/** What is in the database. `text` is the same as a schema short enough to read. */
export interface Catalogue {
  text: string;
  [part: string]: unknown;
}

export interface Backup {
  name: string;
  committed_lsn: number;
  files: number;
  bytes: number;
}

/**
 * The failures the server answered with when a request was sent again
 * after a try that got no answer.
 */
const answeredOnRetry = new WeakSet<OwlError>();

/**
 * Whether `error` says a commit was not made: the commit got no answer,
 * and when it was sent again the server did not have the transaction.
 */
function commitNotMade(error: unknown): boolean {
  return error instanceof OwlError && error.code === "no_such_transaction" && answeredOnRetry.has(error);
}

/** One HTTP request to the server, and its answer or its failure. */
class Transport {
  readonly base: string;
  readonly #token: string | undefined;
  readonly #timeoutMs: number | undefined;
  readonly #fetch: typeof globalThis.fetch;
  readonly #retries: number;
  /** The highest `lsn` in any answer so far. */
  lastLsn = 0;

  constructor(url: string, options: ClientOptions) {
    this.base = url.replace(/\/+$/, "");
    this.#token = options.token || undefined;
    this.#timeoutMs = options.timeoutMs;
    this.#fetch = options.fetch ?? globalThis.fetch;
    const retries = options.writeRetries ?? 2;
    this.#retries = Number.isInteger(retries) && retries >= 0 ? retries : 2;
  }

  /**
   * With `safeToRepeat`, the request carries a new idempotency key, and is
   * sent again with the same key when the server gives no answer: the
   * server runs a write once however many times it arrives. Only a query
   * not marked read-only or an insert, outside a transaction, and a commit,
   * may carry a key. An answer from the server, whatever its status, is
   * never sent again.
   */
  async call<Answer>(method: "GET" | "POST", path: string, body?: unknown, safeToRepeat = false): Promise<Answer> {
    const headers: Record<string, string> = {};
    if (this.#token) headers["Authorization"] = `Bearer ${this.#token}`;
    if (safeToRepeat) headers["Idempotency-Key"] = randomUUID();
    const request: RequestInit = { method, headers };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      request.body = JSON.stringify(body);
    }
    const retries = safeToRepeat ? this.#retries : 0;

    let response: Response;
    let text: string;
    let sent = 0;
    for (; ; sent++) {
      if (this.#timeoutMs !== undefined) request.signal = AbortSignal.timeout(this.#timeoutMs);
      try {
        response = await this.#fetch(this.base + path, request);
        text = await response.text();
        break;
      } catch (cause) {
        if (sent >= retries) throw new OwlUnreachableError(this.base, cause);
        // 50 ms, then 200 ms, and no longer than two seconds.
        await sleep(Math.min(50 * 4 ** sent, 2000));
      }
    }
    if (!response.ok) {
      const failure = failureOf(response, text);
      if (sent > 0) answeredOnRetry.add(failure);
      throw failure;
    }
    let answer: Answer;
    try {
      answer = JSON.parse(text) as Answer;
    } catch (cause) {
      throw new OwlError(response.status, "internal", `the server's answer is not JSON: ${text.slice(0, 200)}`, undefined, { cause });
    }
    const lsn = (answer as { lsn?: unknown } | null)?.lsn;
    if (typeof lsn === "number" && lsn > this.lastLsn) this.lastLsn = lsn;
    return answer;
  }

  query<R>(transaction: number | undefined, text: string, params?: Params, options?: QueryOptions): Promise<R[]> {
    const body: Record<string, unknown> = { query: text };
    if (params !== undefined) body["params"] = params;
    if (transaction !== undefined) body["transaction"] = transaction;
    if (options?.readOnly !== undefined) body["read_only"] = options.readOnly;
    if (options?.maxMs !== undefined) body["max_ms"] = options.maxMs;
    if (options?.maxRows !== undefined) body["max_rows"] = options.maxRows;
    if (options?.minLsn !== undefined) body["min_lsn"] = options.minLsn;
    // The server does not keep a read, so one sent again would only run again.
    const safeToRepeat = transaction === undefined && options?.readOnly !== true && options?.reads !== true;
    return this.call<{ rows: R[] }>("POST", "/v1/query", body, safeToRepeat).then((answer) => answer.rows);
  }

  insert(transaction: number | undefined, collection: string, documents: readonly object[]): Promise<string[]> {
    const body: Record<string, unknown> = { collection, documents };
    if (transaction !== undefined) body["transaction"] = transaction;
    return this.call<{ ids: string[] }>("POST", "/v1/insert", body, transaction === undefined).then((answer) => answer.ids);
  }
}

function failureOf(response: Response, text: string): OwlError {
  try {
    const error: unknown = (JSON.parse(text) as { error?: unknown }).error;
    if (typeof error === "object" && error !== null) {
      const { code, message, problem } = error as { code?: unknown; message?: unknown; problem?: Problem | null };
      if (typeof code === "string" && code !== "") {
        return new OwlError(response.status, code, typeof message === "string" ? message : "", problem ?? undefined);
      }
    }
  } catch {
    // Not JSON: dealt with below.
  }
  // Not one of the server's own failures: a proxy, or a request the server
  // could not read.
  const code = response.status >= 500 ? "internal" : "invalid_request";
  return new OwlError(response.status, code, text.trim() || response.statusText || `HTTP ${response.status}`);
}

/**
 * An open transaction. What it writes is seen by nobody else until it
 * commits. Send its statements one after another, not at once.
 */
export class Transaction {
  /** The server's number for it. */
  readonly id: number;
  readonly #transport: Transport;
  #over = false;

  /** @internal Made by `Client.begin`. */
  constructor(transport: Transport, id: number) {
    this.#transport = transport;
    this.id = id;
  }

  /** Run one statement inside the transaction. */
  query<R = Row>(text: string, params?: Params, options?: QueryOptions): Promise<R[]> {
    return this.#transport.query<R>(this.id, text, params, options);
  }

  /** Add documents inside the transaction. Gives their ids. */
  insert(collection: string, documents: readonly object[]): Promise<string[]> {
    return this.#transport.insert(this.id, collection, documents);
  }

  /**
   * Apply everything the transaction wrote, or nothing. Either way the
   * transaction is over. If `isConflict` holds for the error, run the work
   * again in a new transaction.
   *
   * A commit the server gave no answer to is sent again, and is made once.
   * If that is answered with `no_such_transaction`, the commit was not
   * made and nothing was applied: run the work again in a new transaction.
   */
  async commit(): Promise<void> {
    if (this.#over) throw new Error("the transaction is already over");
    this.#over = true;
    await this.#transport.call("POST", `/v1/transactions/${this.id}/commit`, {}, true);
  }

  /** Abandon the transaction. After `commit`, or a second time, it does nothing. */
  async rollback(): Promise<void> {
    if (this.#over) return;
    this.#over = true;
    await this.#transport.call("POST", `/v1/transactions/${this.id}/rollback`, {});
  }
}

/**
 * A client for one owl-server. It holds no connection state of its own:
 * every call is one HTTP request, and one client serves a whole process.
 *
 * Values belong in parameters. A parameter is never read as OQL, whatever
 * it contains.
 */
export class Client {
  readonly #transport: Transport;
  readonly #attempts: number;

  /** `url` is where the server listens, such as `http://127.0.0.1:7878`. */
  constructor(url: string, options: ClientOptions = {}) {
    this.#transport = new Transport(url, options);
    const attempts = options.transactionAttempts ?? 3;
    this.#attempts = Number.isInteger(attempts) && attempts > 0 ? attempts : 3;
  }

  /** The address this client was made for. */
  get url(): string {
    return this.#transport.base;
  }

  /**
   * The number of the database's last commit, as of the latest answer this
   * client has had to a statement or insert outside a transaction, or to a
   * commit: the highest seen, and 0 before any. A write this client made
   * is that commit or an earlier one, so a query sent to another server
   * with `minLsn` set to this is answered with the write in it.
   */
  get lastLsn(): number {
    return this.#transport.lastLsn;
  }

  /** Whether the server is up, and its version. Needs no token. */
  health(): Promise<Health> {
    return this.#transport.call<Health>("GET", "/v1/health");
  }

  /**
   * Run one OQL statement and give its rows. Name the shape of a row to
   * have it typed: `query<{ id: string; total: number }>(...)`. The shape
   * is taken on trust, not checked.
   *
   * If the server gives no answer, the statement is sent again, up to
   * `writeRetries` more times. The server runs a write once however many
   * times it arrives, and gives the first answer again. The same holds for
   * `insert` and for a commit, but not for a statement inside a
   * transaction, nor for one marked `readOnly` or `reads`: the server does
   * not keep a read, so that is sent once, with no key.
   */
  query<R = Row>(text: string, params?: Params, options?: QueryOptions): Promise<R[]> {
    return this.#transport.query<R>(undefined, text, params, options);
  }

  /**
   * Add documents to a collection in one commit: all of them or, if any is
   * refused, none. A reference is given as the id it points at and a
   * timestamp as RFC 3339 text or a `Date`. Gives the ids of the documents
   * inserted.
   */
  insert(collection: string, documents: readonly object[]): Promise<string[]> {
    return this.#transport.insert(undefined, collection, documents);
  }

  /**
   * Run an OQL script: schema declarations, functions and statements, in
   * order. It is how a schema is created or changed.
   */
  async script(source: string): Promise<void> {
    await this.#transport.call("POST", "/v1/script", { source });
  }

  /**
   * Open a transaction. Prefer `transaction`, which commits, rolls back
   * and retries for you. A transaction left untouched for longer than the
   * server's idle time is rolled back by the server.
   */
  async begin(): Promise<Transaction> {
    const opened = await this.#transport.call<{ transaction: number }>("POST", "/v1/transactions", {});
    return new Transaction(this.#transport, opened.transaction);
  }

  /**
   * Run `work` in a transaction, commit it, and give what `work` returned.
   *
   * If `work` throws, the transaction is rolled back and the error thrown
   * on. If the commit is refused because another commit changed a document
   * this one wrote, `work` is run again in a new transaction, so it must
   * read what it needs afresh each time and must not do anything outside
   * the database that cannot be repeated. After the configured number of
   * attempts the conflict is thrown. A commit that got no answer and is
   * then found not to have been made is treated the same way.
   */
  async transaction<Result>(work: (tx: Transaction) => Result | Promise<Result>): Promise<Result> {
    let conflict: unknown;
    for (let attempt = 0; attempt < this.#attempts; attempt++) {
      const tx = await this.begin();
      let result: Result;
      try {
        result = await work(tx);
      } catch (error) {
        // The work's error is the one worth reporting.
        await tx.rollback().catch(() => undefined);
        throw error;
      }
      try {
        await tx.commit();
        return result;
      } catch (error) {
        if (!isConflict(error) && !commitNotMade(error)) throw error;
        conflict = error;
      }
    }
    throw conflict;
  }

  /** Say whether a statement would be accepted, without running it. */
  check(text: string): Promise<Check> {
    return this.#transport.call<Check>("POST", "/v1/check", { query: text });
  }

  /** What is in the database: collections, fields, relationships, indexes and functions. */
  catalogue(): Promise<Catalogue> {
    return this.#transport.call<Catalogue>("GET", "/v1/catalogue");
  }

  /** Take a backup into the server's backup directory, while it keeps serving. */
  backup(): Promise<Backup> {
    return this.#transport.call<Backup>("POST", "/v1/backups", {});
  }
}
