/** The column a row has when it is a bare value and not an object. */
export const VALUE_COLUMN = "value";

function isRecord(row: unknown): row is Record<string, unknown> {
  return typeof row === "object" && row !== null && !Array.isArray(row);
}

/**
 * The columns of a table of rows, in the order the keys arrive: the first
 * row's keys as they come, then any key a later row adds, where it first
 * appears. Nothing is sorted, because the server sends a row's fields in
 * the order the query asked for them.
 */
export function columnsOf(rows: readonly unknown[]): string[] {
  const seen = new Set<string>();
  for (const row of rows) {
    if (isRecord(row)) for (const name of Object.keys(row)) seen.add(name);
    else seen.add(VALUE_COLUMN);
  }
  return [...seen];
}

/** The value of one cell of a row. */
export function cellOf(row: unknown, column: string): unknown {
  if (isRecord(row)) return row[column];
  return column === VALUE_COLUMN ? row : undefined;
}

/** A cell as text: nothing for null, JSON for lists and objects. */
export function cellText(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "object") return JSON.stringify(value);
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") return String(value);
  // JSON holds nothing else.
  return "";
}

/** A column's heading: its name with spaces for underscores. */
export function heading(column: string): string {
  return column.replaceAll("_", " ");
}
