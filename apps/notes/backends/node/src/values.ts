// How the backends read what a client sent. They are lenient in the same
// way: text is trimmed, and a number that cannot be read is its default.

/** The text trimmed, or "" for anything that is not text. */
export function textOf(value: unknown): string {
  return typeof value === "string" ? value.trim() : "";
}

/** A whole number held between `least` and `most`, or `fallback` if `value` is not one. */
export function whole(value: unknown, fallback: number, least: number, most: number): number {
  let number: number;
  if (typeof value === "number" && Number.isFinite(value)) number = Math.trunc(value);
  else if (typeof value === "string" && /^\s*[+-]?\d+\s*$/.test(value)) number = parseInt(value, 10);
  else return fallback;
  return Math.max(least, Math.min(most, number));
}

export function countWords(text: string): number {
  return text.split(/\s+/).filter(Boolean).length;
}

/**
 * One value of the query string by name: the last, if it was given more
 * than once. Undefined if it was not given.
 */
export function queryValue(query: unknown, name: string): string | undefined {
  if (typeof query !== "object" || query === null) return undefined;
  const value: unknown = (query as Record<string, unknown>)[name];
  const last: unknown = Array.isArray(value) ? value.at(-1) : value;
  return typeof last === "string" ? last : undefined;
}
