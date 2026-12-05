import { readFileSync } from "node:fs";
import { basename } from "node:path";

import type { Check, Client } from "./client.js";
import { Queries } from "./queries.js";
import { signature, type Typed } from "./typed.js";

const NAME = "-- name:";

/** One named query of a file, with the comment that stands above its text. */
export interface NamedQuery {
  name: string;
  doc: string[];
  text: string;
}

/** A query and what the server said of it. */
export interface CheckedQuery extends NamedQuery {
  checked: Extract<Check, { ok: true }>;
}

/**
 * The queries of a file in the order they are written. The text of each
 * is what `Queries.parse` gives for it. A name given to two queries is an
 * error that says where both are.
 */
export function readQueries(source: string): NamedQuery[] {
  const texts = Queries.parse(source);
  const found = new Map<string, NamedQuery>();
  const lineOf = new Map<string, number>();
  let current: NamedQuery | undefined;
  let inComment = false;
  source.split(/\r?\n/).forEach((line, index) => {
    if (line.startsWith(NAME)) {
      const name = line.slice(NAME.length).trim();
      const first = lineOf.get(name);
      if (name && first !== undefined) {
        throw new Error(`the name ${name} is given to two queries, at lines ${first} and ${index + 1}: rename one`);
      }
      current = { name, doc: [], text: texts.has(name) ? texts.get(name) : "" };
      if (name) {
        found.set(name, current);
        lineOf.set(name, index + 1);
      }
      inComment = true;
    } else if (current && inComment && line.startsWith("--")) {
      current.doc.push(line.slice(2).trim());
    } else {
      inComment = false;
    }
  });
  return [...found.values()];
}

/**
 * The words the language keeps, which a function cannot be named. No query
 * can be named into one of these, so the function for such a query has
 * `Query` after its name.
 */
const RESERVED = new Set(
  ("break case catch class const continue debugger default delete do else enum export extends false finally for " +
    "function if import in instanceof new null return super switch this throw true try typeof var void while with " +
    "yield let static implements interface package private protected public await async " +
    "undefined arguments eval").split(" "),
);

/** The names the file written declares or imports for itself, which no query may take. */
const OWN = new Set(["queries", "verify", "many", "one", "signature"]);

/** Turns `notes_list` into `notesList`, the name of its function. */
export function functionName(name: string): string {
  const pascal = typeName(name);
  const camel = pascal.charAt(0).toLowerCase() + pascal.slice(1);
  return RESERVED.has(camel) ? `${camel}Query` : camel;
}

/**
 * The names the file written declares for a query: its function, the
 * constant that holds its text, and the interfaces of its parameters and
 * its rows.
 */
export function identifiers(name: string): string[] {
  const func = functionName(name);
  const type = typeName(name);
  return [func, `${func}Query`, `${type}Params`, `${type}Row`];
}

/**
 * Throws if the file for these queries would declare a name twice: a name
 * given to two queries, two queries whose names come to the same
 * identifier, or a query whose identifier the file uses itself. Nothing is
 * renamed to make room; the error names the queries, and one is to be
 * renamed in the queries file.
 */
export function checkNames(queries: readonly { name: string }[]): void {
  const declaredBy = new Map<string, string>();
  for (const { name } of queries) {
    for (const identifier of identifiers(name)) {
      if (OWN.has(identifier)) {
        throw new Error(`the query ${name} would declare ${identifier}, a name the file written uses itself: rename it`);
      }
      const other = declaredBy.get(identifier);
      if (other === name) throw new Error(`the name ${name} is given to two queries: rename one`);
      if (other !== undefined) {
        throw new Error(`the queries ${other} and ${name} would both declare ${identifier}: rename one`);
      }
      declaredBy.set(identifier, name);
    }
  }
}

/** Turns `notes_list` into `NotesList`, which its types are named after. */
export function typeName(name: string): string {
  const words = name.split(/[^A-Za-z0-9$]+/).filter((word) => word !== "");
  const joined = words.map((word) => word.charAt(0).toUpperCase() + word.slice(1)).join("");
  return joined === "" || /^[0-9]/.test(joined) ? `X${joined}` : joined;
}

/**
 * The TypeScript type for a type written as a schema writes it. A type
 * that is not known is `unknown`.
 */
export function tsType(declared: string): string {
  declared = declared.trim();
  const inside = (prefix: string): string | undefined =>
    declared.startsWith(`${prefix}(`) && declared.endsWith(")") ? declared.slice(prefix.length + 1, -1) : undefined;
  switch (declared) {
    case "String":
      return "string";
    case "Integer":
    case "Float":
      return "number";
    case "Boolean":
      return "boolean";
    case "DateTime":
      // The driver gives a timestamp as the server wrote it: RFC 3339 text.
      return "string";
  }
  // A reference is the id of the row it points at.
  if (inside("Ref") !== undefined) return "string";
  if (inside("Vector") !== undefined) return "number[]";
  // A point is [latitude, longitude].
  if (declared === "Point") return "[number, number]";
  const optional = inside("Optional");
  if (optional !== undefined) {
    const of = tsType(optional);
    // Unknown already takes null, and an optional of an optional is null once.
    return of === "unknown" || of.endsWith(" | null") ? of : `${of} | null`;
  }
  const list = inside("List");
  if (list !== undefined) {
    const of = tsType(list);
    // A union is put in brackets, or `[]` would bind to its last member only.
    // The only union written here is `T | null`; one inside an object's
    // braces is closed off by them.
    return of.endsWith(" | null") ? `(${of})[]` : `${of}[]`;
  }
  if (declared.startsWith("{") && declared.endsWith("}")) {
    const fields: string[] = [];
    for (const part of split(declared.slice(1, -1))) {
      const colon = part.indexOf(":");
      if (colon < 0) return "unknown";
      fields.push(property({ name: part.slice(0, colon).trim(), type: part.slice(colon + 1) }));
    }
    return fields.length === 0 ? "{}" : `{ ${fields.join("; ")} }`;
  }
  return "unknown";
}

/**
 * A field as a property of an interface. An optional one may be absent or
 * null: a parameter may be left out or given as null, and the server
 * gives an optional field with no value as null, or leaves it out.
 */
export function property(field: Typed): string {
  const name = key(field.name);
  const declared = field.type.trim();
  if (!(declared.startsWith("Optional(") && declared.endsWith(")"))) return `${name}: ${tsType(declared)}`;
  return `${name}?: ${tsType(declared)}`;
}

/** A field's name as a property's key: as it is, or in quotes when it is not a name TypeScript takes bare. */
function key(name: string): string {
  return /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(name) ? name : JSON.stringify(name);
}

/** Cuts a list at the commas that are not inside brackets. */
function split(list: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index < list.length; index++) {
    const char = list[index];
    if (char === "(" || char === "{") depth++;
    else if (char === ")" || char === "}") depth--;
    else if (char === "," && depth === 0) {
      parts.push(list.slice(start, index));
      start = index + 1;
    }
  }
  if (list.slice(start).trim() !== "") parts.push(list.slice(start));
  return parts;
}

/** Text as a TypeScript string between backticks, so a query keeps its lines. */
function literal(text: string): string {
  return "`" + text.replace(/\\/g, "\\\\").replace(/`/g, "\\`").replace(/\$\{/g, "\\${") + "`";
}

function comment(lines: string[]): string {
  const safe = lines.map((line) => line.replace(/\*\//g, "*\\/"));
  if (safe.length === 1) return `/** ${safe[0]} */\n`;
  return `/**\n${safe.map((line) => (line === "" ? " *" : ` * ${line}`)).join("\n")}\n */\n`;
}

function renderQuery(query: CheckedQuery): string {
  const { name, checked } = query;
  const func = functionName(name);
  const type = typeName(name);
  const constant = `${func}Query`;
  let out = comment([`The text of the query ${name}.`]) + `const ${constant} = ${literal(query.text)};\n\n`;

  const takes = checked.takes ?? [];
  if (takes.length > 0) {
    out += comment([`What the query ${name} takes.`]);
    out += `export interface ${type}Params {\n${takes.map((field) => `  ${property(field)};\n`).join("")}}\n\n`;
  }
  let row = "Row";
  if (checked.gives != null) {
    row = `${type}Row`;
    out += comment([`A row the query ${name} gives.`]);
    out += `export interface ${row} {\n${checked.gives.map((field) => `  ${property(field)};\n`).join("")}}\n\n`;
  }

  const kind = checked.writes ? "writes" : "reads";
  const doc = query.doc.length > 0 ? [...query.doc, ""] : [];
  if (checked.one) doc.push(`Runs the query ${name}, which ${kind} and gives one row, or throws an OwlNoRowError.`);
  else if (checked.gives == null) doc.push(`Runs the query ${name}, which ${kind}. Its rows are given as the server wrote them.`);
  else doc.push(`Runs the query ${name}, which ${kind}.`);
  doc.push("`db` is a Client, or a Transaction to run it inside one.");
  out += comment(doc);

  const given = takes.map((field) => {
    const value = key(field.name) === field.name ? `p.${field.name}` : `p[${JSON.stringify(field.name)}]`;
    // A parameter left out is sent as null, which is what the query tests for.
    return `${key(field.name)}: ${field.type.trim().startsWith("Optional(") ? `${value} ?? null` : value}`;
  });
  const params = takes.length > 0 ? `{ ${given.join(", ")} }` : "undefined";
  // A statement the server said does not write is sent as a read.
  const call = `${checked.one ? "one" : "many"}<${row}>(db, ${constant}, ${params}${checked.writes ? "" : ", { reads: true }"})`;
  const result = checked.one ? row : `${row}[]`;
  out += `export function ${func}(db: Querier${takes.length > 0 ? `, p: ${type}Params` : ""}): Promise<${result}> {\n`;
  out += `  return ${call};\n}\n\n`;
  return out;
}

/**
 * The queries as a value a program can read, and the check it makes when
 * it starts: that the server still takes and gives what the file was made
 * for.
 */
function renderVerify(file: string, queries: CheckedQuery[]): string {
  const rows = queries.map(
    (query) =>
      `  { name: ${JSON.stringify(query.name)}, text: ${functionName(query.name)}Query, signature: ${JSON.stringify(signature(query.checked))} },\n`,
  );
  return `/**
 * The queries of this file, in the order ${file.replace(/\*\//g, "*\\/")} has them: the name of
 * each, its text, and what it took and gave when this file was written, on
 * one line as \`signature\` writes it. A program that lists its queries reads
 * them here, and needs no queries file when it runs.
 */
export const queries: ReadonlyArray<{ readonly name: string; readonly text: string; readonly signature: string }> = [
${rows.join("")}];

/**
 * Asks the server about every query in this file and compares the answer
 * with what the file was written for. It throws an error that names each
 * query the server no longer accepts, or now takes or gives something
 * else: the schema has moved on, and this file is to be made again. Call
 * it once when the program starts.
 */
export async function verify(db: Client): Promise<void> {
  const answers = await Promise.all(queries.map((query) => db.check(query.text)));
  const changed: string[] = [];
  answers.forEach((checked, index) => {
    const { name, signature: was } = queries[index]!;
    if (!checked.ok) changed.push(\`\${name}: the server does not accept it: \${checked.problem.message}\`);
    else if (signature(checked) !== was) changed.push(\`\${name}: was \${was}; is \${signature(checked)}\`);
  });
  if (changed.length > 0) {
    throw new Error(\`the queries no longer fit the schema:\\n  \${changed.join("\\n  ")}\\nrun owlgen again\`);
  }
}
`;
}

/**
 * The file owlgen writes for `queries`, read from a file named `file`.
 * `driver` is the name the file imports the driver by. It throws if two of
 * the queries would declare the same name: see `checkNames`.
 */
export function render(file: string, queries: CheckedQuery[], driver = "owl-client"): string {
  checkNames(queries);
  const imports = ["signature", "type Client", "type Querier"];
  if (queries.some((query) => !query.checked.one)) imports.push("many");
  if (queries.some((query) => query.checked.one)) imports.push("one");
  if (queries.some((query) => query.checked.gives == null)) imports.push("type Row");
  const bare = (name: string): string => name.replace(/^type /, "");
  imports.sort((a, b) => Number(a.startsWith("type ")) - Number(b.startsWith("type ")) || bare(a).localeCompare(bare(b)));
  return (
    `// Code generated by owlgen from ${file}; DO NOT EDIT.\n` +
    `//\n` +
    `// One function for each named query, with what it takes and what it gives\n` +
    `// as types. A DateTime is a string: RFC 3339 text, as the driver gives it.\n` +
    `// A reference is the id of the row it points at.\n\n` +
    `import { ${imports.join(", ")} } from ${JSON.stringify(driver)};\n\n` +
    queries.map(renderQuery).join("") +
    renderVerify(file, queries)
  );
}

/**
 * Ask the server behind `db` what each query in the file at `path` takes
 * and gives, and give the TypeScript file for them. It throws, naming each
 * one, if the schema does not accept a query, and before asking if two
 * queries would declare the same name.
 */
export async function generate(db: Client, path: string, driver?: string): Promise<string> {
  const found = readQueries(readFileSync(path, "utf8"));
  if (found.length === 0) throw new Error(`${path} has no query: one begins at a line \`-- name: <name>\``);
  // Before the server is asked anything: a clash of names is the file's own fault.
  checkNames(found);
  const checked: CheckedQuery[] = [];
  const refused: string[] = [];
  for (const query of found) {
    let answer: Check;
    try {
      answer = await db.check(query.text);
    } catch (cause) {
      throw new Error(`ask the server about ${query.name}: ${cause instanceof Error ? cause.message : String(cause)}`, { cause });
    }
    if (answer.ok) checked.push({ ...query, checked: answer });
    else refused.push(`  ${query.name}: ${answer.problem.message}`);
  }
  if (refused.length > 0) {
    throw new Error(`the schema does not accept ${refused.length} of the queries in ${path}:\n${refused.join("\n")}`);
  }
  return render(basename(path), checked, driver);
}
