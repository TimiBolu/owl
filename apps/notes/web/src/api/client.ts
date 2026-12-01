import type { ErrorBody, Problem } from "./types";

/** A request that was refused, or never answered. The message is the server's own. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly problem: Problem | undefined;

  constructor(status: number, code: string, message: string, problem?: Problem) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.problem = problem;
  }
}

/** One answered request, for the foot of the page. */
export interface Answered {
  method: string;
  /** The path without its query string. */
  path: string;
  status: number;
  ms: number;
}

export interface ClientOptions {
  /** For example `http://127.0.0.1:8711`. */
  base: string;
  /** Sent as `X-User`. */
  user: string;
  /** How the backend is named in a "not answering" message. */
  label?: string;
  onAnswer?: (answered: Answered) => void;
  fetch?: typeof fetch;
  now?: () => number;
}

export type QueryValue = string | number | boolean | null | undefined;

export interface Client {
  get<T>(path: string, query?: Record<string, QueryValue>, signal?: AbortSignal): Promise<T>;
  post<T>(path: string, body?: unknown): Promise<T>;
  put<T>(path: string, body: unknown): Promise<T>;
  delete<T>(path: string): Promise<T>;
}

/** A query string from the values that are set. Null, undefined and "" are left out. */
export function queryString(values: Record<string, QueryValue>): string {
  const params = new URLSearchParams();
  for (const [name, value] of Object.entries(values)) {
    if (value === null || value === undefined || value === "") continue;
    params.set(name, String(value));
  }
  const text = params.toString();
  return text ? `?${text}` : "";
}

function errorFrom(status: number, body: unknown): ApiError {
  const error = typeof body === "object" && body !== null ? (body as ErrorBody).error : undefined;
  return new ApiError(
    status,
    error?.code ?? "refused",
    error?.message ?? `The request was refused (${status}).`,
    error?.problem,
  );
}

export function createClient(options: ClientOptions): Client {
  const { base, user, onAnswer } = options;
  const send = options.fetch ?? ((input, init) => fetch(input, init));
  const now = options.now ?? (() => performance.now());
  const label = options.label ?? "chosen";

  async function request<T>(method: string, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
    const started = now();
    const headers: Record<string, string> = { "X-User": user };
    if (body !== undefined) headers["Content-Type"] = "application/json";

    let response: Response;
    try {
      response = await send(base + path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        signal,
      });
    } catch (cause) {
      // A request React Query gave up on is not a failure to report.
      if (signal?.aborted) throw cause;
      throw new ApiError(0, "unreachable", `The ${label} backend at ${base} is not answering.`);
    }

    const text = await response.text();
    onAnswer?.({
      method,
      path: path.split("?")[0] ?? path,
      status: response.status,
      ms: Math.round(now() - started),
    });

    let answer: unknown;
    try {
      answer = text === "" ? null : JSON.parse(text);
    } catch {
      throw new ApiError(
        response.status,
        "not_json",
        `The ${label} backend answered ${method} ${path} with something that is not JSON (${response.status}).`,
      );
    }
    if (!response.ok) throw errorFrom(response.status, answer);
    return answer as T;
  }

  return {
    get: (path, query, signal) => request("GET", path + (query ? queryString(query) : ""), undefined, signal),
    post: (path, body) => request("POST", path, body),
    put: (path, body) => request("PUT", path, body),
    delete: (path) => request("DELETE", path),
  };
}

/** The words to show a person for anything thrown. */
export function messageOf(error: unknown): string {
  if (error instanceof Error) return error.message;
  return "Something went wrong.";
}
