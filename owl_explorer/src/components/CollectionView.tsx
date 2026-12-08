import { useCallback, useEffect, useMemo, useState } from "react";
import {
  Braces,
  Check,
  CheckCircle2,
  ChevronLeft,
  ChevronRight,
  Copy,
  Download,
  GitFork,
  KeyRound,
  LayoutList,
  Loader2,
  Plus,
  RefreshCw,
  SlidersHorizontal,
  Table2,
  Terminal,
  X,
  XCircle,
} from "lucide-react";
import {
  buildDocumentTemplate,
  type CatalogueCollection,
  type OwlCheck,
  type OwlClient,
} from "../lib/owl";
import type { SavedConnection } from "../lib/storage";
import { DocumentCard } from "./DocumentCard";
import { PathChips } from "./OwlMark";

interface CollectionViewProps {
  connection: SavedConnection;
  client: OwlClient;
  collection: CatalogueCollection;
  initialFilter?: string;
  onSelectOverview: () => void;
  onJumpRef: (targetCollection: string, targetId: string) => void;
  onWalkGraph: (collection: string, doc: Record<string, unknown>) => void;
  onRefreshCatalogue: () => void;
  onOpenShell: (seedQuery?: string) => void;
  onToast: (msg: string, isError?: boolean) => void;
}

type SubTab = "documents" | "schema" | "relationships" | "indexes";
type ViewMode = "list" | "json" | "table";

export function CollectionView({
  connection,
  client,
  collection,
  initialFilter = "",
  onSelectOverview,
  onJumpRef,
  onWalkGraph,
  onRefreshCatalogue,
  onOpenShell,
  onToast,
}: CollectionViewProps) {
  const [subTab, setSubTab] = useState<SubTab>("documents");
  const [viewMode, setViewMode] = useState<ViewMode>("list");

  const [filterExpr, setFilterExpr] = useState(initialFilter);
  const [sortField, setSortField] = useState("");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc");
  const [showOptions, setShowOptions] = useState(false);
  const [pageSize, setPageSize] = useState(25);
  const [page, setPage] = useState(0);

  const [rows, setRows] = useState<Record<string, unknown>[]>([]);
  const [totalCount, setTotalCount] = useState<number>(collection.rows);
  const [elapsedMs, setElapsedMs] = useState<number | null>(null);
  const [lastLsn, setLastLsn] = useState<number | undefined>();
  const [loading, setLoading] = useState(false);
  const [queryError, setQueryError] = useState<string | null>(null);
  const [checkResult, setCheckResult] = useState<OwlCheck | null>(null);

  const [addOpen, setAddOpen] = useState(false);
  const [addDraft, setAddDraft] = useState("");
  const [inserting, setInserting] = useState(false);
  const [addError, setAddError] = useState<string | null>(null);
  const [copiedSchema, setCopiedSchema] = useState(false);

  useEffect(() => {
    setFilterExpr(initialFilter);
    setPage(0);
    setSubTab("documents");
  }, [collection.name, initialFilter]);

  const buildQuery = useCallback(
    (overrideFilter?: string, overridePage?: number, overrideLimit?: number) => {
      const f = (overrideFilter !== undefined ? overrideFilter : filterExpr).trim();
      const p = overridePage !== undefined ? overridePage : page;
      const lim = overrideLimit !== undefined ? overrideLimit : pageSize;

      let base = collection.name;
      if (f) base += `.where { ${f} }`;
      const countQuery = `${base}.count()`;

      let dataQuery = base;
      if (sortField.trim()) dataQuery += `.sort { .${sortField.trim()} ${sortDir} }`;
      if (p > 0) dataQuery += `.offset(${p * lim})`;
      dataQuery += `.limit(${lim})`;

      return { dataQuery, countQuery };
    },
    [collection.name, filterExpr, sortField, sortDir, page, pageSize],
  );

  const runFind = useCallback(
    async (overrideFilter?: string, overridePage?: number, overrideLimit?: number) => {
      setLoading(true);
      setQueryError(null);
      const { dataQuery, countQuery } = buildQuery(overrideFilter, overridePage, overrideLimit);
      try {
        const [dataRes, countRes] = await Promise.all([
          client.query<Record<string, unknown>>(dataQuery, undefined, { readOnly: true }),
          client.query<{ count: number }>(countQuery, undefined, { readOnly: true }).catch(() => null),
        ]);
        setRows(dataRes.rows);
        setElapsedMs(dataRes.elapsedMs);
        setLastLsn(dataRes.lsn);
        if (countRes && countRes.rows[0] && typeof countRes.rows[0].count === "number") {
          setTotalCount(countRes.rows[0].count);
        } else {
          setTotalCount(dataRes.rows.length);
        }
      } catch (err) {
        setQueryError(err instanceof Error ? err.message : String(err));
      } finally {
        setLoading(false);
      }
    },
    [buildQuery, client],
  );

  useEffect(() => {
    void runFind();
  }, [collection.name, page, pageSize, sortField, sortDir]);

  const handleCheck = async () => {
    const { dataQuery } = buildQuery();
    try {
      const res = await client.check(dataQuery);
      setCheckResult(res);
    } catch (err) {
      setQueryError(err instanceof Error ? err.message : String(err));
    }
  };

  const handleReset = () => {
    setFilterExpr("");
    setSortField("");
    setPage(0);
    setCheckResult(null);
    void runFind("", 0);
  };

  const handleQuickFilter = (expr: string) => {
    const trimmed = filterExpr.trim();
    const next = trimmed ? (trimmed.includes(expr) ? trimmed : `${trimmed} && ${expr}`) : expr;
    setFilterExpr(next);
    setPage(0);
    setCheckResult(null);
    void runFind(next, 0);
  };

  const openInsertModal = (seed?: Record<string, unknown>) => {
    const doc = seed ? { ...seed } : buildDocumentTemplate(collection);
    delete doc.id;
    setAddDraft(JSON.stringify(doc, null, 2));
    setAddError(null);
    setAddOpen(true);
  };

  const handleInsert = async (e: React.FormEvent) => {
    e.preventDefault();
    setAddError(null);
    let parsed: unknown;
    try {
      parsed = JSON.parse(addDraft);
    } catch (err) {
      setAddError(err instanceof Error ? err.message : "Invalid JSON");
      return;
    }
    const docs = Array.isArray(parsed) ? parsed : [parsed];
    if (docs.length === 0 || docs.some((d) => !d || typeof d !== "object" || Array.isArray(d))) {
      setAddError("Provide a JSON object or array of JSON objects.");
      return;
    }
    setInserting(true);
    try {
      const ids = await client.insert(collection.name, docs as object[]);
      setAddOpen(false);
      onToast(`Inserted ${ids.length} document${ids.length === 1 ? "" : "s"}`);
      onRefreshCatalogue();
      void runFind();
    } catch (err) {
      setAddError(err instanceof Error ? err.message : String(err));
    } finally {
      setInserting(false);
    }
  };

  const handleUpdateDoc = async (id: string, patch: Record<string, unknown>) => {
    const entries = Object.entries(patch);
    const params: Record<string, unknown> = { id };
    const assignments = entries.map(([k, v], i) => {
      const pName = `v${i}`;
      params[pName] = v;
      return `${k}: $${pName}`;
    });
    const q = `${collection.name}.where { .id == $id }.update { ${assignments.join(", ")} }`;
    await client.query(q, params);
    onToast(`Updated ${id}`);
    void runFind();
  };

  const handleDeleteDoc = async (id: string) => {
    await client.query(`${collection.name}.where { .id == $id }.delete()`, { id });
    onToast(`Deleted ${id}`);
    onRefreshCatalogue();
    void runFind();
  };

  const handleExport = (format: "json" | "csv") => {
    let content = "";
    let mime = "application/json";
    let ext = "json";

    if (format === "json") {
      content = JSON.stringify(rows, null, 2);
    } else {
      mime = "text/csv";
      ext = "csv";
      const cols = collection.fields.map((f) => f.name);
      const escape = (v: unknown) => {
        const s = v === null || v === undefined ? "" : typeof v === "object" ? JSON.stringify(v) : String(v);
        return `"${s.replace(/"/g, '""')}"`;
      };
      content = [cols.join(","), ...rows.map((r) => cols.map((c) => escape(r[c])).join(","))].join("\n");
    }

    const blob = new Blob([content], { type: mime });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `${collection.name}.${ext}`;
    a.click();
    URL.revokeObjectURL(url);
    onToast(`Exported ${rows.length} rows as ${ext.toUpperCase()}`);
  };

  const schemaDDL = useMemo(() => {
    const lines = [`schema ${collection.name} {`];
    for (const f of collection.fields) lines.push(`  ${f.name}: ${f.type}`);
    lines.push("}");
    return lines.join("\n");
  }, [collection]);

  const outgoingRefs = collection.fields.filter((f) => f.refers_to);
  const startIdx = totalCount === 0 ? 0 : page * pageSize + 1;
  const endIdx = Math.min(totalCount, (page + 1) * pageSize);
  const hasPrev = page > 0;
  const hasNext = endIdx < totalCount;

  return (
    <div className="flex-1 flex flex-col min-h-0 overflow-hidden">
      {/* Top PathChips + OwlDB Tour-Rail Pill Tabs */}
      <div className="px-6 py-3 border-b-2 border-[var(--border)] bg-[var(--surface-2)] space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <PathChips
            items={[
              { label: connection.url.replace(/^https?:\/\//, ""), onClick: onSelectOverview },
              { label: connection.name, onClick: onSelectOverview },
              { label: collection.name },
            ]}
          />

          <button onClick={() => onOpenShell(buildQuery().dataQuery)} className="owl-btn px-3.5 py-1.5 text-xs">
            <Terminal className="w-3.5 h-3.5" />
            Open OQL Shell
          </button>
        </div>

        {/* Tour-rail pill sub-tabs */}
        <div className="flex items-center gap-2 flex-wrap">
          {(
            [
              ["documents", "Documents", totalCount],
              ["schema", "Schema", collection.fields.length],
              ["relationships", "Ref Links", outgoingRefs.length + collection.relationships.length],
              ["indexes", "Indexes", collection.indexes.length],
            ] as [SubTab, string, number][]
          ).map(([id, label, badge]) => {
            const active = subTab === id;
            return (
              <button
                key={id}
                onClick={() => setSubTab(id)}
                className={`px-3.5 py-1.5 rounded-full border-2 text-xs font-semibold inline-flex items-center gap-2 transition ${
                  active
                    ? "bg-[#14120f] text-[#f4eedd] border-[#14120f] shadow-[3px_3px_0_#f2c230]"
                    : "bg-[var(--surface)] text-[var(--fg)] border-[var(--border)] hover:bg-[var(--surface-hover)]"
                }`}
              >
                <span>{label}</span>
                <span
                  className={`px-1.5 py-0.2 rounded-full text-[10.5px] font-mono ${
                    active ? "bg-[#f2c230] text-[#14120f] font-bold" : "bg-[var(--bg)] text-[var(--fg-muted)]"
                  }`}
                >
                  {badge}
                </span>
              </button>
            );
          })}
        </div>
      </div>

      {/* DOCUMENTS TAB */}
      {subTab === "documents" && (
        <div className="flex-1 flex flex-col min-h-0 overflow-hidden">
          {/* Dark Ink OQL Filter Bar (.code-card inspired) */}
          <div className="px-6 py-3 border-b-2 border-[var(--border)] bg-[var(--surface)] space-y-2.5">
            <form
              onSubmit={(e) => {
                e.preventDefault();
                setPage(0);
                setCheckResult(null);
                void runFind(filterExpr, 0);
              }}
              className="flex flex-wrap items-center gap-2"
            >
              <div className="flex-1 min-w-[260px] flex items-center rounded-xl bg-[var(--code-bg)] border-2 border-[var(--border)] focus-within:ring-2 focus-within:ring-[#f2c230] px-3.5 py-2 gap-2">
                <span className="text-xs font-mono text-[#f2c230] font-semibold shrink-0">
                  {collection.name}.where &#123;
                </span>
                <input
                  value={filterExpr}
                  onChange={(e) => {
                    setFilterExpr(e.target.value);
                    setCheckResult(null);
                  }}
                  placeholder='.severity == "critical" && .status_code == 401'
                  spellCheck={false}
                  className="flex-1 bg-transparent font-mono text-xs text-[#efe7d2] placeholder-[#7a7361] focus:outline-none min-w-0"
                />
                <span className="text-xs font-mono text-[#f2c230] font-semibold shrink-0">&#125;</span>
              </div>

              <button type="button" onClick={() => void handleCheck()} className="owl-btn px-3 py-1.5 text-xs">
                Check
              </button>
              <button type="button" onClick={handleReset} className="owl-btn px-3 py-1.5 text-xs">
                Reset
              </button>
              <button type="submit" disabled={loading} className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
                {loading ? "Finding…" : "Find"}
              </button>
              <button
                type="button"
                onClick={() => setShowOptions((v) => !v)}
                className={`owl-btn px-3 py-1.5 text-xs ${showOptions || sortField ? "bg-[#f2c230]/35" : ""}`}
              >
                <SlidersHorizontal className="w-3.5 h-3.5" />
                Sort
              </button>
            </form>

            {showOptions && (
              <div className="flex flex-wrap items-center gap-3 pt-1 text-xs">
                <label className="flex items-center gap-2">
                  <span className="font-mono font-bold uppercase text-[11px] text-[var(--fg-muted)]">Sort by</span>
                  <select
                    value={sortField}
                    onChange={(e) => {
                      setSortField(e.target.value);
                      setPage(0);
                    }}
                    className="px-2.5 py-1 rounded-lg bg-[var(--bg)] border-2 border-[var(--border)] font-mono text-xs text-[var(--fg)] focus:outline-none"
                  >
                    <option value="">Default order</option>
                    {collection.fields.map((f) => (
                      <option key={f.name} value={f.name}>
                        .{f.name} ({f.type})
                      </option>
                    ))}
                  </select>
                </label>
                {sortField && (
                  <div className="inline-flex rounded-full bg-[var(--bg)] border-2 border-[var(--border)] p-0.5 font-mono text-[11px]">
                    {(["asc", "desc"] as const).map((d) => (
                      <button
                        key={d}
                        type="button"
                        onClick={() => {
                          setSortDir(d);
                          setPage(0);
                        }}
                        className={`px-2.5 py-0.5 rounded-full font-semibold ${
                          sortDir === d ? "bg-[#14120f] text-[#f2c230]" : "text-[var(--fg-muted)]"
                        }`}
                      >
                        {d}
                      </button>
                    ))}
                  </div>
                )}
              </div>
            )}

            {checkResult && (
              <div
                className={`flex items-start gap-2 px-3 py-2 rounded-lg border-2 text-xs font-mono ${
                  checkResult.ok
                    ? "bg-[#2f6f4e]/15 border-[#2f6f4e] text-[var(--fg)]"
                    : "bg-[#c4432c]/15 border-[#c4432c] text-[#c4432c]"
                }`}
              >
                {checkResult.ok ? (
                  <>
                    <CheckCircle2 className="w-3.5 h-3.5 shrink-0 mt-0.5 text-[#2f6f4e]" />
                    <span>
                      Valid OQL ({checkResult.writes ? "writes" : "read-only"}) · returns{" "}
                      {checkResult.gives ? `${checkResult.gives.length} typed fields` : "dynamic rows"}
                    </span>
                  </>
                ) : (
                  <>
                    <XCircle className="w-3.5 h-3.5 shrink-0 mt-0.5" />
                    <span className="whitespace-pre-wrap">{checkResult.problem.message}</span>
                  </>
                )}
              </div>
            )}

            {queryError && (
              <div className="flex items-start gap-2 px-3 py-2 rounded-lg bg-[#c4432c]/15 border-2 border-[#c4432c] text-xs font-mono text-[#c4432c]">
                <XCircle className="w-3.5 h-3.5 shrink-0 mt-0.5" />
                <span className="whitespace-pre-wrap">{queryError}</span>
              </div>
            )}
          </div>

          {/* Action Toolbar */}
          <div className="px-6 py-2.5 border-b border-[var(--border-subtle)] bg-[var(--surface-2)] flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-center gap-2">
              <button onClick={() => openInsertModal()} className="owl-btn owl-btn-ink px-3.5 py-1.5 text-xs">
                <Plus className="w-3.5 h-3.5" />
                Add Data
              </button>
              <button onClick={() => handleExport("json")} className="owl-btn px-3 py-1.5 text-xs">
                <Download className="w-3.5 h-3.5" />
                JSON
              </button>
              <button onClick={() => handleExport("csv")} className="owl-btn px-3 py-1.5 text-xs">
                <Download className="w-3.5 h-3.5" />
                CSV
              </button>
              {elapsedMs !== null && (
                <span className="hidden md:inline-block ml-2 text-[11px] font-mono text-[var(--fg-muted)]">
                  {elapsedMs} ms{lastLsn ? ` · LSN ${lastLsn}` : ""}
                </span>
              )}
            </div>

            <div className="flex items-center gap-2.5 text-xs">
              <select
                value={pageSize}
                onChange={(e) => {
                  setPageSize(Number(e.target.value));
                  setPage(0);
                }}
                className="px-2 py-1 rounded-lg bg-[var(--bg)] border-2 border-[var(--border)] font-mono text-xs text-[var(--fg)] focus:outline-none"
              >
                {[25, 50, 100].map((n) => (
                  <option key={n} value={n}>
                    {n}
                  </option>
                ))}
              </select>

              <span className="font-mono font-semibold text-[var(--fg)] tabular-nums">
                {startIdx}–{endIdx} / {totalCount.toLocaleString()}
              </span>

              <div className="inline-flex items-center gap-1">
                <button
                  onClick={() => void runFind()}
                  title="Refresh"
                  className="p-1.5 rounded-lg border border-transparent hover:border-[var(--border)] hover:bg-[#f2c230] hover:text-[#14120f] transition"
                >
                  <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin text-[#c4432c]" : ""}`} />
                </button>
                <button
                  disabled={!hasPrev}
                  onClick={() => setPage((p) => Math.max(0, p - 1))}
                  className="p-1.5 rounded-lg border border-transparent hover:border-[var(--border)] hover:bg-[#f2c230] hover:text-[#14120f] disabled:opacity-30 transition"
                >
                  <ChevronLeft className="w-4 h-4" />
                </button>
                <button
                  disabled={!hasNext}
                  onClick={() => setPage((p) => p + 1)}
                  className="p-1.5 rounded-lg border border-transparent hover:border-[var(--border)] hover:bg-[#f2c230] hover:text-[#14120f] disabled:opacity-30 transition"
                >
                  <ChevronRight className="w-4 h-4" />
                </button>
              </div>

              {/* 3 View Modes */}
              <div className="inline-flex rounded-full bg-[var(--bg)] border-2 border-[var(--border)] p-0.5">
                {(
                  [
                    ["list", LayoutList, "Document Cards"],
                    ["json", Braces, "Raw JSON"],
                    ["table", Table2, "Table View"],
                  ] as [ViewMode, typeof LayoutList, string][]
                ).map(([mode, Icon, title]) => (
                  <button
                    key={mode}
                    onClick={() => setViewMode(mode)}
                    title={title}
                    className={`p-1.5 rounded-full transition ${
                      viewMode === mode ? "bg-[#14120f] text-[#f2c230]" : "text-[var(--fg-muted)] hover:text-[var(--fg)]"
                    }`}
                  >
                    <Icon className="w-3.5 h-3.5" />
                  </button>
                ))}
              </div>
            </div>
          </div>

          {/* Document Results */}
          <div className="flex-1 overflow-auto px-6 py-4">
            {loading && rows.length === 0 ? (
              <div className="py-16 flex items-center justify-center gap-2 text-sm text-[var(--fg-muted)]">
                <Loader2 className="w-4 h-4 animate-spin text-[#c4432c]" />
                Loading documents…
              </div>
            ) : rows.length === 0 ? (
              <div className="py-16 text-center space-y-2">
                <div className="font-display text-xl uppercase text-[var(--fg)]">Nothing matched.</div>
                {filterExpr && (
                  <button onClick={handleReset} className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
                    Reset filter
                  </button>
                )}
              </div>
            ) : viewMode === "list" ? (
              <div className="space-y-3.5">
                {rows.map((doc, idx) => (
                  <DocumentCard
                    key={typeof doc.id === "string" ? doc.id : idx}
                    doc={doc}
                    collection={collection}
                    onJumpRef={onJumpRef}
                    onWalkGraph={(d) => onWalkGraph(collection.name, d)}
                    onQuickFilter={handleQuickFilter}
                    onUpdate={handleUpdateDoc}
                    onDelete={handleDeleteDoc}
                    onClone={(d) => openInsertModal(d)}
                  />
                ))}
              </div>
            ) : viewMode === "json" ? (
              <pre className="p-5 rounded-2xl bg-[var(--code-bg)] border-2 border-[var(--border)] shadow-[4px_4px_0_var(--shadow-color)] font-mono text-xs text-[var(--code-fg)] overflow-x-auto leading-relaxed">
                {JSON.stringify(rows, null, 2)}
              </pre>
            ) : (
              <div className="owl-card overflow-x-auto">
                <table className="w-full text-left border-collapse font-mono text-xs">
                  <thead>
                    <tr className="bg-[var(--surface-2)] border-b-2 border-[var(--border)] text-[var(--fg)]">
                      {collection.fields.map((f) => (
                        <th key={f.name} className="py-2.5 px-3 font-bold whitespace-nowrap">
                          {f.name}
                          <span className="ml-1.5 text-[10px] font-normal text-[var(--fg-muted)]">{f.type}</span>
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-[var(--border-subtle)]">
                    {rows.map((r, i) => (
                      <tr key={typeof r.id === "string" ? r.id : i} className="hover:bg-[#f2c230]/20">
                        {collection.fields.map((f) => {
                          const v = r[f.name];
                          return (
                            <td key={f.name} className="py-2 px-3 max-w-[260px] truncate text-[var(--fg)]">
                              {f.refers_to && typeof v === "string" && v ? (
                                <button
                                  onClick={() => onJumpRef(f.refers_to!, v)}
                                  className="underline decoration-dotted font-semibold"
                                  style={{ color: "var(--syn-ref)" }}
                                >
                                  {v}
                                </button>
                              ) : v === null || v === undefined ? (
                                <span className="text-[var(--fg-muted)] italic">null</span>
                              ) : typeof v === "object" ? (
                                JSON.stringify(v)
                              ) : (
                                String(v)
                              )}
                            </td>
                          );
                        })}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </div>
      )}

      {/* SCHEMA TAB */}
      {subTab === "schema" && (
        <div className="flex-1 overflow-auto p-6 space-y-6">
          <div className="owl-card overflow-hidden">
            <table className="w-full text-left border-collapse text-xs">
              <thead>
                <tr className="bg-[var(--surface-2)] border-b-2 border-[var(--border)] font-mono uppercase tracking-wider text-[11px] text-[var(--fg-muted)]">
                  <th className="py-2.5 px-4 font-bold">Field</th>
                  <th className="py-2.5 px-4 font-bold">OwlDB Type</th>
                  <th className="py-2.5 px-4 font-bold">Reference</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-subtle)] font-mono">
                {collection.fields.map((f) => (
                  <tr key={f.name} className="hover:bg-[#f2c230]/15">
                    <td className="py-2.5 px-4 text-[var(--fg)] font-bold">{f.name}</td>
                    <td className="py-2.5 px-4">
                      <span className="px-2.5 py-0.5 rounded-full bg-[var(--bg)] border border-[var(--border)] text-[var(--fg)] font-semibold">
                        {f.type}
                      </span>
                    </td>
                    <td className="py-2.5 px-4">
                      {f.refers_to ? (
                        <button
                          onClick={() => onJumpRef(f.refers_to!, "")}
                          className="px-2.5 py-0.5 rounded-full bg-[#f2c230] text-[#14120f] font-bold hover:opacity-85"
                        >
                          → {f.refers_to}
                        </button>
                      ) : (
                        <span className="text-[var(--fg-muted)]">—</span>
                      )}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-mono text-xs font-bold uppercase tracking-wider text-[var(--fg-muted)]">
                OQL Schema Definition
              </span>
              <button
                onClick={() => {
                  void navigator.clipboard.writeText(schemaDDL);
                  setCopiedSchema(true);
                  window.setTimeout(() => setCopiedSchema(false), 1500);
                }}
                className="owl-btn px-3 py-1 text-xs"
              >
                {copiedSchema ? <Check className="w-3.5 h-3.5 text-[#2f6f4e]" /> : <Copy className="w-3.5 h-3.5" />}
                {copiedSchema ? "Copied" : "Copy OQL"}
              </button>
            </div>
            <pre className="p-4 rounded-2xl bg-[var(--code-bg)] border-2 border-[var(--border)] shadow-[4px_4px_0_var(--shadow-color)] font-mono text-xs text-[var(--code-fg)] overflow-x-auto">
              {schemaDDL}
            </pre>
          </div>
        </div>
      )}

      {/* RELATIONSHIPS TAB */}
      {subTab === "relationships" && (
        <div className="flex-1 overflow-auto p-6 grid md:grid-cols-2 gap-6">
          <div className="space-y-3">
            <h3 className="font-mono text-xs font-bold uppercase tracking-wider text-[var(--fg-muted)] flex items-center gap-2">
              <GitFork className="w-3.5 h-3.5 text-[#c4432c]" />
              Outgoing References ({outgoingRefs.length})
            </h3>
            <div className="space-y-2.5">
              {outgoingRefs.map((f) => (
                <button
                  key={f.name}
                  onClick={() => onJumpRef(f.refers_to!, "")}
                  className="w-full p-3.5 owl-card hover:bg-[#f2c230]/25 text-left flex items-center justify-between transition"
                >
                  <div className="font-mono text-xs font-semibold">
                    <span>{collection.name}.{f.name}</span>
                    <span className="mx-2 text-[var(--fg-muted)]">→</span>
                    <span className="px-2 py-0.5 rounded-full bg-[#f2c230] text-[#14120f]">{f.refers_to}</span>
                  </div>
                  <ChevronRight className="w-4 h-4 text-[var(--fg-muted)]" />
                </button>
              ))}
              {outgoingRefs.length === 0 && (
                <div className="p-4 owl-card text-xs text-[var(--fg-muted)]">
                  No outgoing <code className="font-mono">Ref(...)</code> fields.
                </div>
              )}
            </div>
          </div>

          <div className="space-y-3">
            <h3 className="font-mono text-xs font-bold uppercase tracking-wider text-[var(--fg-muted)] flex items-center gap-2">
              <GitFork className="w-3.5 h-3.5 text-[#2f6f4e] rotate-180" />
              Incoming Back-References ({collection.relationships.length})
            </h3>
            <div className="space-y-2.5">
              {collection.relationships.map((r) => (
                <button
                  key={`${r.from}.${r.by}`}
                  onClick={() => onJumpRef(r.from, "")}
                  className="w-full p-3.5 owl-card hover:bg-[#f2c230]/25 text-left flex items-center justify-between transition"
                >
                  <div className="font-mono text-xs font-semibold">
                    <span className="px-2 py-0.5 rounded-full bg-[#14120f] text-[#f2c230]">{r.from}</span>
                    <span className="text-[var(--fg-muted)]">.{r.by}</span>
                    <span className="mx-2 text-[var(--fg-muted)]">→</span>
                    <span>{collection.name}</span>
                  </div>
                  <ChevronRight className="w-4 h-4 text-[var(--fg-muted)]" />
                </button>
              ))}
              {collection.relationships.length === 0 && (
                <div className="p-4 owl-card text-xs text-[var(--fg-muted)]">
                  No other collections reference <code className="font-mono">{collection.name}</code>.
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* INDEXES TAB */}
      {subTab === "indexes" && (
        <div className="flex-1 overflow-auto p-6 space-y-4">
          {collection.indexes.length === 0 ? (
            <div className="p-6 owl-card text-sm text-[var(--fg-muted)] flex items-center gap-3">
              <KeyRound className="w-4 h-4 text-[#c4432c]" />
              No secondary indexes declared on <code className="font-mono font-bold text-[var(--fg)]">{collection.name}</code>.
            </div>
          ) : (
            <div className="space-y-2.5">
              {collection.indexes.map((idx, i) => (
                <div key={idx.name || i} className="p-4 owl-card font-mono text-xs text-[var(--fg)]">
                  {JSON.stringify(idx)}
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {/* INSERT DOCUMENT MODAL */}
      {addOpen && (
        <div
          className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px] flex items-center justify-center p-4"
          onClick={() => setAddOpen(false)}
        >
          <form
            onSubmit={(e) => void handleInsert(e)}
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-xl owl-card overflow-hidden"
          >
            <div className="px-5 py-3.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between">
              <div>
                <h3 className="font-display text-lg uppercase tracking-wide text-[var(--fg)]">
                  Insert into {collection.name}
                </h3>
                <p className="text-xs text-[var(--fg-muted)] mt-0.5">
                  Paste a JSON object or array · sent to <code className="font-mono font-semibold">POST /v1/insert</code>
                </p>
              </div>
              <button type="button" onClick={() => setAddOpen(false)} className="p-1 text-[var(--fg-muted)] hover:text-[var(--fg)]">
                <X className="w-4 h-4" />
              </button>
            </div>
            <div className="p-5 space-y-3">
              <textarea
                rows={12}
                value={addDraft}
                onChange={(e) => setAddDraft(e.target.value)}
                spellCheck={false}
                className="w-full p-3.5 rounded-xl bg-[var(--code-bg)] border-2 border-[var(--border)] font-mono text-xs text-[var(--code-fg)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
              />
              {addError && <div className="text-xs text-[#c4432c] font-mono">{addError}</div>}
            </div>
            <div className="px-5 py-3 border-t-2 border-[var(--border)] bg-[var(--surface-2)] flex justify-end gap-2">
              <button type="button" onClick={() => setAddOpen(false)} className="px-3 py-1.5 text-xs text-[var(--fg-muted)] hover:text-[var(--fg)]">
                Cancel
              </button>
              <button type="submit" disabled={inserting} className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
                {inserting ? "Inserting…" : "Insert"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
