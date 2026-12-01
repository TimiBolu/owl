import type { Check, Params, Querier, QueryOptions, Row } from "./client.js";
import { OwlNoRowError } from "./errors.js";

/**
 * A name and its type, written as a schema declares one: `String`,
 * `Optional(Ref(people))`, `List(String)`.
 */
export interface Typed {
  name: string;
  type: string;
}

/**
 * Run a statement and give its rows as `R`. It is `db.query` with the
 * client or transaction as an argument, which is what the functions owlgen
 * writes are made of.
 */
export function many<R = Row>(db: Querier, text: string, params?: Params, options?: QueryOptions): Promise<R[]> {
  return db.query<R>(text, params, options);
}

/**
 * Run a statement that gives one row at most, and give the row. With no
 * row it throws an `OwlNoRowError`.
 */
export async function one<R = Row>(db: Querier, text: string, params?: Params, options?: QueryOptions): Promise<R> {
  const [row] = await db.query<R>(text, params, options);
  if (row === undefined) throw new OwlNoRowError();
  return row;
}

/**
 * What an accepted statement takes and gives, on one line:
 * `takes(who:Ref(customers)) gives(id:String, total:Float) one writes`.
 * Two statements with the same signature are used the same way by code.
 * owlgen keeps each query's signature beside the function it wrote, and
 * the `verify` it writes compares it with what the server says now. The
 * drivers for other languages write the same line.
 */
export function signature(checked: Extract<Check, { ok: true }>): string {
  const list = (fields: Typed[]): string => fields.map((field) => `${field.name}:${field.type}`).join(", ");
  let line = `takes(${list(checked.takes ?? [])})`;
  line += checked.gives == null ? " gives rows" : ` gives(${list(checked.gives)})`;
  if (checked.one) line += " one";
  if (checked.writes) line += " writes";
  return line;
}
