import { describe, expect, it } from "vitest";

import { backendRows, isReport, overhead, overheadRows, type Report, signed, summaryRows } from "./report";

const timing = (median: number) => ({ median_ms: median, p95_ms: median * 2, mean_ms: median });

const report: Report = {
  measured_at: "2026-12-01T06:00:00+00:00",
  machine: { system: "Darwin 23", processor: "arm64", cores: 8, load_before: 2, load_after: 3 },
  method: { rounds: 300, warmup: 30, notes: 15, client: "one client" },
  owl: { version: "0.1.0", build: "release" },
  operations: [
    { id: "one_query", name: "One query", what: "The tags.", owl_calls: 1 },
    { id: "insights", name: "Insights", what: "Eleven queries.", owl_calls: 11 },
  ],
  targets: [
    { name: "owl", label: "Owl directly", stack: "straight to Owl", build: "release build" },
    { name: "go", label: "go", stack: "Gin", build: "go build" },
    { name: "node", label: "node", stack: "Fastify", build: "tsc" },
  ],
  results: {
    owl: { one_query: timing(0.4), insights: timing(8) },
    go: { one_query: timing(0.65), insights: timing(8.2) },
    node: { one_query: timing(1), insights: timing(4) },
  },
};

describe("the benchmark report", () => {
  it("gives what a backend added as its median less Owl's", () => {
    expect(overhead(report, "go", "one_query")).toBeCloseTo(0.25);
    expect(overhead(report, "go", "missing")).toBeUndefined();
    expect(overhead(report, "missing", "one_query")).toBeUndefined();
  });

  it("writes a backend quicker than the direct way with a minus", () => {
    expect(signed(overhead(report, "node", "insights"))).toBe("−4.00");
    expect(signed(0.25)).toBe("+0.25");
    expect(signed(undefined)).toBe("");
  });

  it("lays out a backend's table one request to a row", () => {
    expect(backendRows(report, "go")).toEqual([
      { request: "One query", owl_calls: 1, owl_directly: "0.40", through_backend: "0.65", added: "+0.25", "95th_percentile": "1.30" },
      { request: "Insights", owl_calls: 11, owl_directly: "8.00", through_backend: "8.20", added: "+0.20", "95th_percentile": "16.40" },
    ]);
  });

  it("puts the targets side by side, in the order the report names them", () => {
    expect(Object.keys(summaryRows(report)[0] ?? {})).toEqual(["request", "owl_calls", "Owl directly", "go", "node"]);
    expect(overheadRows(report)[1]).toEqual({ request: "Insights", go: "+0.20", node: "−4.00" });
  });

  it("tells a report from a backend's answer for a missing file", () => {
    expect(isReport(report)).toBe(true);
    expect(isReport({ error: { code: "not_found", message: "there is nothing at /benchmarks.json" } })).toBe(false);
    expect(isReport(null)).toBe(false);
  });
});
