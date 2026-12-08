/**
 * Browser-native OwlDB v1 HTTP client, aligned 1:1 with `drivers/typescript/src/client.ts`.
 * Routes requests through `/_owl_proxy/*` (with `X-Owl-Target`) so Explorer can connect
 * to any local or remote `owl-server` without CORS issues.
 */

export interface OwlProblem {
  code: string;
  message: string;
  line?: number;
  column?: number;
  suggestion?: string;
}

export class OwlError extends Error {
  readonly status: number;
  readonly code: string;
  readonly problem?: OwlProblem;

  constructor(status: number, code: string, message: string, problem?: OwlProblem) {
    super(message || code);
    this.name = "OwlError";
    this.status = status;
    this.code = code;
    this.problem = problem;
  }
}

export interface OwlHealth {
  status: string;
  version: string;
}

export interface CatalogueField {
  name: string;
  type: string;
  refers_to?: string;
}

export interface CatalogueRelationship {
  name: string;
  from: string;
  by: string;
}

export interface CatalogueIndex {
  name?: string;
  field?: string;
  fields?: string[];
  unique?: boolean;
  [k: string]: unknown;
}

export interface CatalogueCollection {
  name: string;
  rows: number;
  fields: CatalogueField[];
  relationships: CatalogueRelationship[];
  indexes: CatalogueIndex[];
}

export interface CatalogueFunction {
  name: string;
  params?: { name: string; type: string }[];
  returns?: string;
  [k: string]: unknown;
}

export interface OwlCatalogue {
  collections: CatalogueCollection[];
  functions?: CatalogueFunction[];
  builtin?: unknown;
  text: string;
}

export interface TypedField {
  name: string;
  type: string;
}

export type OwlCheck =
  | {
      ok: true;
      collection: string;
      writes: boolean;
      one: boolean;
      parameters: string[];
      takes: TypedField[];
      gives: TypedField[] | null;
    }
  | {
      ok: false;
      problem: OwlProblem;
    };

export interface OwlBackup {
  name: string;
  committed_lsn: number;
  files: number;
  bytes: number;
}

export interface QueryResult<R = Record<string, unknown>> {
  rows: R[];
  lsn?: number;
  elapsedMs: number;
}

export class OwlClient {
  readonly url: string;
  readonly token?: string;
  lastLsn = 0;

  constructor(url: string, token?: string) {
    this.url = url.trim().replace(/\/+$/, "");
    this.token = token?.trim() || undefined;
  }

  private async call<T>(method: "GET" | "POST", path: string, body?: unknown, idempotent = false): Promise<T> {
    const headers: Record<string, string> = {
      "X-Owl-Target": this.url,
    };
    if (this.token) headers["Authorization"] = `Bearer ${this.token}`;
    if (idempotent && typeof crypto !== "undefined" && crypto.randomUUID) {
      headers["Idempotency-Key"] = crypto.randomUUID();
    }
    const init: RequestInit = { method, headers };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(body);
    }

    const res = await fetch(`/_owl_proxy${path}`, init);
    const text = await res.text();
    if (!res.ok) {
      let code = res.status >= 500 ? "internal" : "invalid_request";
      let message = text.trim() || res.statusText || `HTTP ${res.status}`;
      let problem: OwlProblem | undefined;
      try {
        const parsed = JSON.parse(text) as { error?: { code?: string; message?: string; problem?: OwlProblem } };
        if (parsed?.error) {
          if (parsed.error.code) code = parsed.error.code;
          if (parsed.error.message) message = parsed.error.message;
          if (parsed.error.problem) problem = parsed.error.problem;
        }
      } catch {
        // plain text error
      }
      throw new OwlError(res.status, code, message, problem);
    }

    const parsed = JSON.parse(text) as T & { lsn?: number };
    if (typeof parsed?.lsn === "number" && parsed.lsn > this.lastLsn) {
      this.lastLsn = parsed.lsn;
    }
    return parsed;
  }

  health(): Promise<OwlHealth> {
    return this.call<OwlHealth>("GET", "/v1/health");
  }

  catalogue(): Promise<OwlCatalogue> {
    return this.call<OwlCatalogue>("GET", "/v1/catalogue");
  }

  check(query: string): Promise<OwlCheck> {
    return this.call<OwlCheck>("POST", "/v1/check", { query });
  }

  async query<R = Record<string, unknown>>(
    query: string,
    params?: Record<string, unknown>,
    options?: { readOnly?: boolean; maxMs?: number; maxRows?: number },
  ): Promise<QueryResult<R>> {
    const start = performance.now();
    const body: Record<string, unknown> = { query };
    if (params && Object.keys(params).length > 0) body.params = params;
    if (options?.readOnly !== undefined) body.read_only = options.readOnly;
    if (options?.maxMs !== undefined) body.max_ms = options.maxMs;
    if (options?.maxRows !== undefined) body.max_rows = options.maxRows;
    const answer = await this.call<{ rows: R[]; lsn?: number }>("POST", "/v1/query", body, !options?.readOnly);
    return {
      rows: answer.rows || [],
      lsn: answer.lsn,
      elapsedMs: Math.max(0.1, Number((performance.now() - start).toFixed(1))),
    };
  }

  async insert(collection: string, documents: object[]): Promise<string[]> {
    const answer = await this.call<{ ids: string[] }>("POST", "/v1/insert", { collection, documents }, true);
    return answer.ids || [];
  }

  async script(source: string): Promise<void> {
    await this.call("POST", "/v1/script", { source });
  }

  backup(): Promise<OwlBackup> {
    return this.call<OwlBackup>("POST", "/v1/backups", {});
  }
}

/** Build a schema-aware blank document template for the Insert Document modal. */
export function buildDocumentTemplate(col: CatalogueCollection): Record<string, unknown> {
  const doc: Record<string, unknown> = {};
  for (const f of col.fields) {
    if (f.name === "id") continue;
    const t = f.type;
    if (t.startsWith("Optional(")) {
      doc[f.name] = null;
    } else if (t === "Integer" || t === "Float") {
      doc[f.name] = 0;
    } else if (t === "Boolean") {
      doc[f.name] = false;
    } else if (t === "DateTime") {
      doc[f.name] = new Date().toISOString();
    } else if (t.startsWith("List(")) {
      doc[f.name] = [];
    } else if (t.startsWith("Ref(")) {
      doc[f.name] = "";
    } else {
      doc[f.name] = "";
    }
  }
  return doc;
}

/** Format an RFC 3339 timestamp into Compass-style human text. */
export function formatHumanDate(iso: string): string | null {
  if (!iso || typeof iso !== "string") return null;
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return null;
  return d.toLocaleString("en-US", {
    month: "long",
    day: "numeric",
    year: "numeric",
    hour: "numeric",
    minute: "2-digit",
    second: "2-digit",
    hour12: true,
    timeZone: "UTC",
  }) + " UTC";
}
