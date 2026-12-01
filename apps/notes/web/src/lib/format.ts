/** A date and time as the reader's own locale writes them. */
export function when(text: string | null | undefined): string {
  if (!text) return "";
  const date = new Date(text);
  if (Number.isNaN(date.getTime())) return text;
  return date.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** A date alone. */
export function day(text: string | null | undefined): string {
  if (!text) return "";
  const date = new Date(text);
  if (Number.isNaN(date.getTime())) return text;
  return date.toLocaleDateString(undefined, { dateStyle: "medium" });
}

/** Lines of text with something on them, trimmed. */
export function lines(text: string): string[] {
  return text.split("\n").map((line) => line.trim()).filter(Boolean);
}

/** The parts of a comma-separated list, trimmed, without the empty ones. */
export function commaList(text: string): string[] {
  return text.split(",").map((part) => part.trim()).filter(Boolean);
}
