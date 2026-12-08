import { useMemo, useState } from "react";
import {
  Archive,
  ArrowUpDown,
  Folder,
  Loader2,
  Network,
  Plus,
  RefreshCw,
  Table2,
  Terminal,
  X,
} from "lucide-react";
import type { CatalogueCollection, OwlBackup, OwlCatalogue, OwlClient, OwlHealth } from "../lib/owl";
import type { SavedConnection } from "../lib/storage";
import { PathChips } from "./OwlMark";
import { SchemaGraph } from "./SchemaGraph";

interface DatabaseOverviewProps {
  connection: SavedConnection;
  client: OwlClient;
  health?: OwlHealth;
  catalogue?: OwlCatalogue;
  loading: boolean;
  error?: string;
  onRefresh: () => void;
  onSelectCollection: (name: string) => void;
  onOpenShell: () => void;
  onToast: (msg: string, isError?: boolean) => void;
}

type SortKey = "name" | "rows" | "fields" | "relationships" | "indexes";

export function DatabaseOverview({
  connection,
  client,
  health,
  catalogue,
  loading,
  error,
  onRefresh,
  onSelectCollection,
  onOpenShell,
  onToast,
}: DatabaseOverviewProps) {
  const [view, setView] = useState<"table" | "graph">("table");
  const [sortKey, setSortKey] = useState<SortKey>("name");
  const [sortDir, setSortDir] = useState<"asc" | "desc">("asc");
  const [createOpen, setCreateOpen] = useState(false);
  const [schemaSource, setSchemaSource] = useState(
    `schema new_collection {\n  id: String\n  name: String\n  created_at: DateTime\n}`,
  );
  const [creating, setCreating] = useState(false);
  const [backingUp, setBackingUp] = useState(false);

  const collections = catalogue?.collections || [];
  const totalDocs = collections.reduce((acc, c) => acc + c.rows, 0);
  const totalRels = collections.reduce((acc, c) => acc + c.relationships.length, 0);
  const totalIdx = collections.reduce((acc, c) => acc + c.indexes.length, 0);

  const sorted = useMemo(() => {
    const arr = [...collections];
    const val = (c: CatalogueCollection): string | number => {
      switch (sortKey) {
        case "rows":
          return c.rows;
        case "fields":
          return c.fields.length;
        case "relationships":
          return c.relationships.length;
        case "indexes":
          return c.indexes.length;
        default:
          return c.name;
      }
    };
    arr.sort((a, b) => {
      const av = val(a);
      const bv = val(b);
      const cmp = typeof av === "number" && typeof bv === "number" ? av - bv : String(av).localeCompare(String(bv));
      return sortDir === "asc" ? cmp : -cmp;
    });
    return arr;
  }, [collections, sortKey, sortDir]);

  const toggleSort = (k: SortKey) => {
    if (sortKey === k) setSortDir((d) => (d === "asc" ? "desc" : "asc"));
    else {
      setSortKey(k);
      setSortDir(k === "name" ? "asc" : "desc");
    }
  };

  const handleCreateCollection = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!schemaSource.trim()) return;
    setCreating(true);
    try {
      await client.script(schemaSource);
      setCreateOpen(false);
      onToast("Schema applied successfully");
      onRefresh();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), true);
    } finally {
      setCreating(false);
    }
  };

  const handleBackup = async () => {
    setBackingUp(true);
    try {
      const b: OwlBackup = await client.backup();
      onToast(`Backup created: ${b.name} (${b.files} files, ${(b.bytes / 1024).toFixed(1)} KB, LSN ${b.committed_lsn})`);
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), true);
    } finally {
      setBackingUp(false);
    }
  };

  return (
    <div className="flex-1 flex flex-col min-h-0 overflow-hidden">
      {/* Top PathChips bar + actions */}
      <div className="px-6 py-3.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3 flex-wrap">
          <PathChips
            items={[
              { label: connection.url.replace(/^https?:\/\//, "") },
              { label: connection.name },
            ]}
          />
          {health && (
            <span className="font-mono text-[11px] font-bold uppercase tracking-wider px-2.5 py-0.5 rounded-full bg-[#14120f] text-[#f2c230]">
              OwlDB v{health.version}
            </span>
          )}
        </div>

        <div className="flex items-center gap-2 flex-wrap">
          <button onClick={onOpenShell} className="owl-btn px-3.5 py-1.5 text-xs">
            <Terminal className="w-3.5 h-3.5" />
            OQL Shell
          </button>
          <button
            onClick={() => void handleBackup()}
            disabled={backingUp}
            className="owl-btn px-3.5 py-1.5 text-xs"
          >
            {backingUp ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Archive className="w-3.5 h-3.5" />}
            Backup
          </button>
          <button onClick={() => setCreateOpen(true)} className="owl-btn owl-btn-ink px-4 py-1.5 text-xs">
            <Plus className="w-3.5 h-3.5" />
            Create collection
          </button>
          <button onClick={onRefresh} className="owl-btn px-3 py-1.5 text-xs" title="Refresh">
            <RefreshCw className={`w-3.5 h-3.5 ${loading ? "animate-spin text-[#c4432c]" : ""}`} />
          </button>
        </div>
      </div>

      {/* Main Content */}
      <div className="flex-1 overflow-auto p-6 space-y-6">
        {error && (
          <div className="p-4 rounded-xl bg-[#c4432c]/12 border-2 border-[#c4432c] text-xs text-[#c4432c] font-mono">
            {error}
          </div>
        )}

        {/* Editorial KPI Strip + Table/Graph Switcher */}
        <div className="flex flex-wrap items-end justify-between gap-4">
          <div className="flex flex-wrap items-center gap-3">
            {[
              ["Collections", collections.length],
              ["Documents", totalDocs.toLocaleString()],
              ["Ref Links", totalRels],
              ["Indexes", totalIdx],
            ].map(([label, val]) => (
              <div
                key={String(label)}
                className="px-4 py-2.5 rounded-xl bg-[var(--surface)] border-2 border-[var(--border)] shadow-[3px_3px_0_var(--shadow-color)] min-w-[118px]"
              >
                <div className="font-mono text-[10px] font-bold uppercase tracking-[0.14em] text-[var(--fg-muted)]">
                  {label}
                </div>
                <div className="font-display text-2xl tracking-wide text-[var(--fg)] leading-tight mt-0.5">
                  {val}
                </div>
              </div>
            ))}
          </div>

          <div className="inline-flex rounded-full border-2 border-[var(--border)] bg-[var(--surface)] p-1 shadow-[3px_3px_0_var(--shadow-color)]">
            <button
              onClick={() => setView("table")}
              className={`inline-flex items-center gap-1.5 px-3.5 py-1.5 rounded-full text-xs font-semibold transition ${
                view === "table" ? "bg-[#14120f] text-[#f2c230]" : "text-[var(--fg)] hover:bg-[var(--surface-hover)]"
              }`}
            >
              <Table2 className="w-3.5 h-3.5" />
              Collections
            </button>
            <button
              onClick={() => setView("graph")}
              className={`inline-flex items-center gap-1.5 px-3.5 py-1.5 rounded-full text-xs font-semibold transition ${
                view === "graph" ? "bg-[#f2c230] text-[#14120f]" : "text-[var(--fg)] hover:bg-[var(--surface-hover)]"
              }`}
            >
              <Network className="w-3.5 h-3.5" />
              Schema Graph
            </button>
          </div>
        </div>

        {/* Graph View OR Collections Table */}
        {view === "graph" ? (
          <SchemaGraph collections={collections} onSelectCollection={onSelectCollection} />
        ) : (
          <div className="owl-card overflow-hidden">
            <table className="w-full text-left border-collapse">
              <thead>
                <tr className="border-b-2 border-[var(--border)] bg-[var(--surface-2)] font-mono text-[11px] font-bold uppercase tracking-wider text-[var(--fg-muted)]">
                  {(
                    [
                      ["name", "Collection"],
                      ["rows", "Documents"],
                      ["fields", "Fields"],
                      ["relationships", "Ref Links"],
                      ["indexes", "Indexes"],
                    ] as [SortKey, string][]
                  ).map(([key, label]) => (
                    <th key={key} className="py-3 px-4">
                      <button
                        onClick={() => toggleSort(key)}
                        className="inline-flex items-center gap-1.5 hover:text-[var(--fg)] transition"
                      >
                        {label}
                        <ArrowUpDown className={`w-3 h-3 ${sortKey === key ? "text-[#c4432c]" : "opacity-45"}`} />
                      </button>
                    </th>
                  ))}
                  <th className="py-3 px-4 text-right">Schema Fields</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-subtle)] text-[13px]">
                {sorted.map((col) => (
                  <tr
                    key={col.name}
                    onClick={() => onSelectCollection(col.name)}
                    className="cursor-pointer transition hover:bg-[#f2c230]/25"
                  >
                    <td className="py-3.5 px-4 font-mono font-bold text-[var(--fg)] flex items-center gap-2.5">
                      <Folder className="w-4 h-4 text-[#c4432c] shrink-0" />
                      {col.name}
                    </td>
                    <td className="py-3.5 px-4 font-mono font-semibold text-[var(--fg)] tabular-nums">
                      <span className="px-2 py-0.5 rounded-full bg-[#14120f] text-[#f2c230] text-xs">
                        {col.rows.toLocaleString()}
                      </span>
                    </td>
                    <td className="py-3.5 px-4 font-mono text-[var(--fg)] tabular-nums">{col.fields.length}</td>
                    <td className="py-3.5 px-4 font-mono text-[var(--fg)] tabular-nums">{col.relationships.length}</td>
                    <td className="py-3.5 px-4 font-mono text-[var(--fg)] tabular-nums">{col.indexes.length}</td>
                    <td className="py-3.5 px-4 text-right font-mono text-[11.5px] text-[var(--fg-muted)] truncate max-w-[340px]">
                      {col.fields
                        .slice(0, 5)
                        .map((f) => f.name)
                        .join(", ")}
                      {col.fields.length > 5 ? ` +${col.fields.length - 5}` : ""}
                    </td>
                  </tr>
                ))}
                {sorted.length === 0 && !loading && (
                  <tr>
                    <td colSpan={6} className="py-12 text-center text-sm text-[var(--fg-muted)]">
                      No collections yet. Click <strong>Create collection</strong> to declare an OQL schema.
                    </td>
                  </tr>
                )}
              </tbody>
            </table>
          </div>
        )}
      </div>

      {/* Create collection modal */}
      {createOpen && (
        <div
          className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px] flex items-center justify-center p-4"
          onClick={() => setCreateOpen(false)}
        >
          <form
            onSubmit={(e) => void handleCreateCollection(e)}
            onClick={(e) => e.stopPropagation()}
            className="w-full max-w-lg owl-card overflow-hidden"
          >
            <div className="px-5 py-3.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between">
              <div>
                <h3 className="font-display text-lg uppercase tracking-wide text-[var(--fg)]">Create Collection</h3>
                <p className="text-xs text-[var(--fg-muted)] mt-0.5">
                  Executed via <code className="font-mono font-semibold">POST /v1/script</code>
                </p>
              </div>
              <button type="button" onClick={() => setCreateOpen(false)} className="p-1 text-[var(--fg-muted)] hover:text-[var(--fg)]">
                <X className="w-4 h-4" />
              </button>
            </div>
            <div className="p-5">
              <textarea
                rows={8}
                value={schemaSource}
                onChange={(e) => setSchemaSource(e.target.value)}
                spellCheck={false}
                className="w-full p-3.5 rounded-xl bg-[var(--code-bg)] border-2 border-[var(--border)] font-mono text-xs text-[var(--code-fg)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
              />
            </div>
            <div className="px-5 py-3 border-t-2 border-[var(--border)] bg-[var(--surface-2)] flex justify-end gap-2">
              <button type="button" onClick={() => setCreateOpen(false)} className="px-3 py-1.5 text-xs text-[var(--fg-muted)] hover:text-[var(--fg)]">
                Cancel
              </button>
              <button type="submit" disabled={creating} className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
                {creating ? "Applying…" : "Create Collection"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
