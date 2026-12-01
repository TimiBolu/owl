import { join } from "node:path";

import { Client, loadQueries, type Params, type Queries, type Row, type Transaction } from "owl-client";

import type { Config } from "./config.js";
import { newId } from "./ids.js";

/**
 * The app's way to Owl. The backend holds no query text: every statement
 * is one of the named queries in queries.oql, run with its values as
 * parameters.
 */
export class Store {
  readonly db: Client;
  readonly queries: Queries;

  constructor(config: Config) {
    // A change and its activity row commit together. A commit that loses
    // to another is the whole of the work done again, three times at most;
    // the driver does that.
    this.db = new Client(config.owlUrl, { token: config.owlToken, transactionAttempts: 3 });
    this.queries = loadQueries(join(config.notesApp, "queries.oql"));
  }

  /** Run a named query and give its rows, inside `tx` if one is given. */
  run<R = Row>(name: string, params: Params = {}, tx?: Transaction): Promise<R[]> {
    return (tx ?? this.db).query<R>(this.queries.get(name), params);
  }

  /** Note in the activity feed what `who` did, as part of the same transaction. */
  async record(tx: Transaction, who: string, what: string, note: string | null): Promise<void> {
    await this.run("activity_insert", { id: newId("a"), note, who, what }, tx);
  }
}
