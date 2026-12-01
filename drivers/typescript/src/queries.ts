import { readFileSync } from "node:fs";

const NAME = "-- name:";

/** A lookup of a query that the file does not have. */
export class UnknownQueryError extends Error {
  readonly queryName: string;

  constructor(name: string) {
    super(`there is no query named ${name}`);
    this.name = "UnknownQueryError";
    this.queryName = name;
  }
}

/**
 * Queries kept by name in one file, so that an application holds no query
 * text of its own.
 *
 * A query starts at a line `-- name: <name>` and runs to the next such
 * line. Other lines that start with `--` are comments and are dropped, as
 * is anything before the first name. Each query is trimmed.
 */
export class Queries {
  readonly #byName: Map<string, string>;

  private constructor(byName: Map<string, string>) {
    this.#byName = byName;
  }

  /** Read queries from the text of such a file. */
  static parse(text: string): Queries {
    const byName = new Map<string, string>();
    let name: string | undefined;
    let lines: string[] = [];
    const finish = (): void => {
      if (name) byName.set(name, lines.join("\n").trim());
    };
    for (const line of text.split(/\r?\n/)) {
      if (line.startsWith(NAME)) {
        finish();
        name = line.slice(NAME.length).trim();
        lines = [];
      } else if (name && !line.startsWith("--")) {
        lines.push(line);
      }
    }
    finish();
    return new Queries(byName);
  }

  /** The text of the query with this name. Throws {@link UnknownQueryError} if there is none. */
  get(name: string): string {
    const text = this.#byName.get(name);
    if (text === undefined) throw new UnknownQueryError(name);
    return text;
  }

  has(name: string): boolean {
    return this.#byName.has(name);
  }

  /** The names, in the order the file gives them. */
  get names(): string[] {
    return [...this.#byName.keys()];
  }

  /** Each name with its text, in the order the file gives them. */
  entries(): Array<{ name: string; query: string }> {
    return Array.from(this.#byName, ([name, query]) => ({ name, query }));
  }

  get size(): number {
    return this.#byName.size;
  }
}

/** Read the named queries in the file at `path`, such as `queries.oql`. */
export function loadQueries(path: string | URL): Queries {
  return Queries.parse(readFileSync(path, "utf8"));
}
