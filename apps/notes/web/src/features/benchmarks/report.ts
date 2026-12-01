/** What `benchmark.py` writes to `benchmarks.json`. */
export interface Timing {
  median_ms: number;
  p95_ms: number;
  mean_ms: number;
}

export interface Operation {
  id: string;
  name: string;
  what: string;
  /** How many requests to Owl answering it takes. */
  owl_calls: number;
}

export interface Target {
  /** `owl` for the queries sent straight to Owl; otherwise a backend's name. */
  name: string;
  label: string;
  stack: string;
  build: string;
  language?: string;
}

export interface Report {
  measured_at: string;
  machine: { system: string; processor: string; cores: number; load_before: number; load_after: number };
  method: { rounds: number; warmup: number; notes: number; client: string };
  owl: { version?: string; build: string };
  operations: Operation[];
  targets: Target[];
  results: Record<string, Record<string, Timing>>;
}

/** The target that is Owl asked directly: what every backend is held against. */
export const DIRECT = "owl";

export function isReport(value: unknown): value is Report {
  if (typeof value !== "object" || value === null) return false;
  const report = value as Partial<Report>;
  return Array.isArray(report.operations) && Array.isArray(report.targets) && typeof report.results === "object";
}

/** Milliseconds, to two places: the times here are a few milliseconds at most. */
export function ms(value: number | undefined): string {
  return value === undefined ? "" : value.toFixed(2);
}

/** With its sign, so that a backend quicker than the direct way shows as such. */
export function signed(value: number | undefined): string {
  if (value === undefined) return "";
  return (value >= 0 ? "+" : "−") + Math.abs(value).toFixed(2);
}

/**
 * What a backend added to one kind of request: its median less the median
 * of the same queries sent straight to Owl.
 */
export function overhead(report: Report, target: string, operation: string): number | undefined {
  const through = report.results[target]?.[operation];
  const direct = report.results[DIRECT]?.[operation];
  if (!through || !direct) return undefined;
  return through.median_ms - direct.median_ms;
}

/** One row of a backend's table, already written out. */
export interface BackendRow {
  request: string;
  owl_calls: number;
  owl_directly: string;
  through_backend: string;
  added: string;
  "95th_percentile": string;
}

export function backendRows(report: Report, target: string): BackendRow[] {
  return report.operations.map((operation) => ({
    request: operation.name,
    owl_calls: operation.owl_calls,
    owl_directly: ms(report.results[DIRECT]?.[operation.id]?.median_ms),
    through_backend: ms(report.results[target]?.[operation.id]?.median_ms),
    added: signed(overhead(report, target, operation.id)),
    "95th_percentile": ms(report.results[target]?.[operation.id]?.p95_ms),
  }));
}

/** The summary: one row for each request, one column for each target's median. */
export function summaryRows(report: Report): Record<string, string | number>[] {
  return report.operations.map((operation) => {
    const row: Record<string, string | number> = { request: operation.name, owl_calls: operation.owl_calls };
    for (const target of report.targets) {
      row[target.label] = ms(report.results[target.name]?.[operation.id]?.median_ms);
    }
    return row;
  });
}

/** What each backend added, side by side. */
export function overheadRows(report: Report): Record<string, string>[] {
  return report.operations.map((operation) => {
    const row: Record<string, string> = { request: operation.name };
    for (const target of report.targets) {
      if (target.name !== DIRECT) row[target.label] = signed(overhead(report, target.name, operation.id));
    }
    return row;
  });
}
