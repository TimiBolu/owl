/** Join class names, leaving out whatever is false or absent. */
export function cx(...names: (string | false | null | undefined)[]): string {
  return names.filter(Boolean).join(" ");
}

/** The look shared by buttons, inputs, selects and text areas. */
export const CONTROL =
  "rounded-md border border-line bg-card px-2.5 py-1 text-ink placeholder:text-soft " +
  "enabled:hover:border-accent disabled:cursor-not-allowed disabled:opacity-50";
