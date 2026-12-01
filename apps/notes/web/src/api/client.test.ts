import { describe, expect, it, vi } from "vitest";
import { ApiError, type Answered, createClient, messageOf, queryString } from "./client";

const BASE = "http://127.0.0.1:8711";

function answering(status: number, body: string) {
  return vi.fn<typeof fetch>(() => Promise.resolve(new Response(body, { status })));
}

function refusal(work: Promise<unknown>): Promise<ApiError> {
  return work.then(
    () => {
      throw new Error("the request was not refused");
    },
    (error: unknown) => {
      if (!(error instanceof ApiError)) throw error;
      return error;
    },
  );
}

describe("queryString", () => {
  it("leaves out what is not set and keeps false and zero", () => {
    expect(queryString({ notebook: null, tag: undefined, author: "", pinned: false, offset: 0, limit: 6 })).toBe(
      "?pinned=false&offset=0&limit=6",
    );
  });

  it("is empty when nothing is set", () => {
    expect(queryString({ notebook: null })).toBe("");
  });

  it("escapes what a value holds", () => {
    expect(queryString({ q: "a b&c" })).toBe("?q=a+b%26c");
  });
});

describe("createClient", () => {
  it("sends the user, and a JSON body only when there is one", async () => {
    const fetch = answering(200, '{"rows": []}');
    const client = createClient({ base: BASE, user: "ben", fetch });

    await client.get("/api/notes", { limit: 6, tag: null });
    expect(fetch).toHaveBeenLastCalledWith(`${BASE}/api/notes?limit=6`, {
      method: "GET",
      headers: { "X-User": "ben" },
      body: undefined,
      signal: undefined,
    });

    await client.post("/api/notebooks", { name: "Trips", parent: null });
    expect(fetch).toHaveBeenLastCalledWith(`${BASE}/api/notebooks`, {
      method: "POST",
      headers: { "X-User": "ben", "Content-Type": "application/json" },
      body: '{"name":"Trips","parent":null}',
      signal: undefined,
    });
  });

  it("gives the answer as it came, keys in their order", async () => {
    const client = createClient({ base: BASE, user: "ada", fetch: answering(200, '{"rows": [{"title": "a", "words": 3, "author": "b"}]}') });
    const answer = await client.get<{ rows: Record<string, unknown>[] }>("/api/x");
    expect(Object.keys(answer.rows[0] ?? {})).toEqual(["title", "words", "author"]);
  });

  it("throws a refusal with the server's status, code, message and problem", async () => {
    const problem = { code: "unknown_name", message: "no field 'wrds'", suggestion: "words", line: 1, column: 15 };
    const body = JSON.stringify({ error: { code: "rejected", message: "no field 'wrds'", problem } });
    const client = createClient({ base: BASE, user: "ada", fetch: answering(422, body) });

    const error = await refusal(client.post("/api/console/run", { query: "notes.where { .wrds > 1 }" }));
    expect(error.status).toBe(422);
    expect(error.code).toBe("rejected");
    expect(error.message).toBe("no field 'wrds'");
    expect(error.problem).toEqual(problem);
    expect(messageOf(error)).toBe("no field 'wrds'");
  });

  it("still refuses when the failure has no error in it", async () => {
    const client = createClient({ base: BASE, user: "ada", fetch: answering(500, "{}") });
    const error = await refusal(client.get("/api/stats"));
    expect(error.status).toBe(500);
    expect(error.code).toBe("refused");
    expect(error.message).toBe("The request was refused (500).");
    expect(error.problem).toBeUndefined();
  });

  it("says which backend is not answering when the request never arrives", async () => {
    const send = vi.fn<typeof fetch>(() => Promise.reject(new TypeError("Failed to fetch")));
    const client = createClient({ base: BASE, user: "ada", label: "python", fetch: send });
    const error = await refusal(client.get("/api/health"));
    expect(error.status).toBe(0);
    expect(error.code).toBe("unreachable");
    expect(error.message).toBe(`The python backend at ${BASE} is not answering.`);
  });

  it("lets an abandoned request fail as it is, not as an unreachable backend", async () => {
    const controller = new AbortController();
    controller.abort();
    const aborted = new DOMException("aborted", "AbortError");
    const client = createClient({ base: BASE, user: "ada", fetch: vi.fn<typeof fetch>(() => Promise.reject(aborted)) });
    await expect(client.get("/api/notes", undefined, controller.signal)).rejects.toBe(aborted);
  });

  it("reports an answer that is not JSON", async () => {
    const client = createClient({ base: BASE, user: "ada", label: "go", fetch: answering(502, "<html>Bad gateway</html>") });
    const error = await refusal(client.get("/api/notes"));
    expect(error.status).toBe(502);
    expect(error.code).toBe("not_json");
  });

  it("records each answer, refused or not, with its path and time", async () => {
    const answers: Answered[] = [];
    const clock = [100, 112.4, 200, 207];
    const client = createClient({
      base: BASE,
      user: "ada",
      fetch: vi
        .fn<typeof fetch>()
        .mockResolvedValueOnce(new Response('{"rows": []}', { status: 200 }))
        .mockResolvedValueOnce(new Response('{"error": {"code": "not_found", "message": "no note has the id zzz"}}', { status: 404 })),
      now: () => clock.shift() ?? 0,
      onAnswer: (answered) => answers.push(answered),
    });

    await client.get("/api/notes", { limit: 6 });
    await refusal(client.get("/api/notes/zzz"));
    expect(answers).toEqual([
      { method: "GET", path: "/api/notes", status: 200, ms: 12 },
      { method: "GET", path: "/api/notes/zzz", status: 404, ms: 7 },
    ]);
  });
});

describe("messageOf", () => {
  it("has words for what is not an error", () => {
    expect(messageOf("nope")).toBe("Something went wrong.");
  });
});
