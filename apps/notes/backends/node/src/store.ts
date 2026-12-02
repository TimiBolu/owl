import { Client, type Transaction } from "owl-client";

import type { Config } from "./config.js";
import { newId } from "./ids.js";
import { activityInsert } from "./notesdb.js";

/**
 * The app's way to Owl. The backend holds no query text of its own: every
 * statement is one of the named queries in queries.oql, called as the
 * typed function notesdb.ts has for it, with `db` or a transaction.
 */
export class Store {
  readonly db: Client;

  constructor(config: Config) {
    // A change and its activity row commit together. A commit that loses
    // to another is the whole of the work done again, three times at most;
    // the driver does that.
    this.db = new Client(config.owlUrl, { token: config.owlToken, transactionAttempts: 3 });
  }

  /** Note in the activity feed what `who` did, as part of the same transaction. */
  async record(tx: Transaction, who: string, what: string, note: string | null): Promise<void> {
    await activityInsert(tx, { id: newId("a"), note, who, what });
  }
}
