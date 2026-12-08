import { useState } from "react";
import {
  BookmarkPlus,
  Braces,
  CheckCircle2,
  Loader2,
  Play,
  Table2,
  Terminal,
  Trash2,
  X,
  XCircle,
} from "lucide-react";
import type { OwlCheck, OwlClient } from "../lib/owl";
import type { SavedQuery } from "../lib/storage";

interface OqlShellProps {
  client: OwlClient;
  connectionName: string;
  initialQuery?: string;
  savedQueries: SavedQuery[];
  onSaveQuery: (name: string, query: string) => void;
  onDeleteSavedQuery: (id: string) => void;
  onRefreshCatalogue: () => void;
  onClose?: () => void;
  mode?: "drawer" | "tab";
}

export function OqlShell({
  client,
  connectionName,
  initialQuery = "",
  savedQueries,
  onSaveQuery,
  onDeleteSavedQuery,
  onRefreshCatalogue,
  onClose,
  mode = "drawer",
}: OqlShellProps) {
  const [execMode, setExecMode] = useState<"query" | "script">("query");
  const [source, setSource] = useState(initialQuery || "events.limit(20)");
  const [paramsText, setParamsText] = useState("");
  const [showParams, setShowParams] = useState(false);

  const [running, setRunning] = useState(false);
  const [rows, setRows] = useState<Record<string, unknown>[] | null>(null);
  const [elapsedMs, setElapsedMs] = useState<number | null>(null);
  const [lsn, setLsn] = useState<number | undefined>();
  const [scriptOk, setScriptOk] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [checkResult, setCheckResult] = useState<OwlCheck | null>(null);
  const [resultView, setResultView] = useState<"table" | "json">("table");
  const [saveName, setSaveName] = useState("");
  const [savingPrompt, setSavingPrompt] = useState(false);

  const runCheck = async () => {
    setError(null);
    try {
      const res = await client.check(source.trim());
      setCheckResult(res);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const runExecute = async () => {
    const trimmed = source.trim();
    if (!trimmed) return;
    setRunning(true);
    setError(null);
    setScriptOk(null);
    setCheckResult(null);

    try {
      if (execMode === "script") {
        await client.script(trimmed);
        setRows(null);
        setScriptOk("OQL script executed successfully.");
        onRefreshCatalogue();
      } else {
        let params: Record<string, unknown> | undefined;
        if (paramsText.trim()) params = JSON.parse(paramsText) as Record<string, unknown>;
        const res = await client.query<Record<string, unknown>>(trimmed, params);
        setRows(res.rows);
        setElapsedMs(res.elapsedMs);
        setLsn(res.lsn);
        if (trimmed.includes(".delete(") || trimmed.includes(".update")) onRefreshCatalogue();
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setRunning(false);
    }
  };

  const columns = rows && rows.length > 0 ? Array.from(new Set(rows.flatMap((r) => Object.keys(r)))) : [];

  return (
    <div
      className={`flex flex-col bg-[#14120f] text-[#efe7d2] ${
        mode === "drawer" ? "h-[370px] border-t-4 border-[#f2c230] shrink-0" : "flex-1 min-h-0"
      }`}
    >
      {/* Header */}
      <div className="px-4 py-2 border-b border-[#2e2a22] bg-[#1c1914] flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-3">
          <div className="flex items-center gap-1.5 font-mono text-xs font-bold uppercase tracking-wider text-[#f2c230]">
            <Terminal className="w-3.5 h-3.5" />
            <span>OQL Shell</span>
            <span className="text-[#8f8873] normal-case font-normal">({connectionName})</span>
          </div>

          <div className="inline-flex rounded-full bg-[#100e0b] border border-[#3a352b] p-0.5 text-[11px] font-mono">
            <button
              onClick={() => setExecMode("query")}
              className={`px-2.5 py-0.5 rounded-full font-semibold ${
                execMode === "query" ? "bg-[#f2c230] text-[#14120f]" : "text-[#9b937e] hover:text-white"
              }`}
            >
              Query
            </button>
            <button
              onClick={() => setExecMode("script")}
              className={`px-2.5 py-0.5 rounded-full font-semibold ${
                execMode === "script" ? "bg-[#f2c230] text-[#14120f]" : "text-[#9b937e] hover:text-white"
              }`}
            >
              Script / DDL
            </button>
          </div>
        </div>

        <div className="flex items-center gap-2 text-xs">
          {execMode === "query" && (
            <>
              <button
                onClick={() => setShowParams((v) => !v)}
                className={`px-2.5 py-1 rounded-full border text-[11px] font-mono ${
                  showParams ? "border-[#f2c230] text-[#f2c230]" : "border-[#3a352b] text-[#b8b09c]"
                }`}
              >
                $params
              </button>
              <button
                onClick={() => void runCheck()}
                className="px-2.5 py-1 rounded-full bg-[#26221b] hover:bg-[#332e24] border border-[#3a352b] text-xs font-mono text-[#efe7d2]"
              >
                Check
              </button>
            </>
          )}
          <button
            onClick={() => setSavingPrompt((v) => !v)}
            className="inline-flex items-center gap-1 px-2.5 py-1 rounded-full bg-[#26221b] hover:bg-[#332e24] border border-[#3a352b] text-xs text-[#efe7d2]"
          >
            <BookmarkPlus className="w-3.5 h-3.5" />
            Save
          </button>
          <button
            onClick={() => void runExecute()}
            disabled={running}
            className="inline-flex items-center gap-1.5 px-4 py-1 rounded-full bg-[#f2c230] hover:bg-[#ffd24d] text-[#14120f] text-xs font-bold disabled:opacity-50"
          >
            {running ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <Play className="w-3.5 h-3.5 fill-current" />}
            Run <span className="opacity-65 font-mono text-[10px]">⌘↵</span>
          </button>
          {onClose && (
            <button onClick={onClose} className="p-1 text-[#9b937e] hover:text-white">
              <X className="w-4 h-4" />
            </button>
          )}
        </div>
      </div>

      {/* Save prompt */}
      {savingPrompt && (
        <div className="px-4 py-2 border-b border-[#2e2a22] bg-[#1e1b16] flex items-center gap-2 text-xs">
          <input
            autoFocus
            value={saveName}
            onChange={(e) => setSaveName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && saveName.trim()) {
                onSaveQuery(saveName.trim(), source);
                setSaveName("");
                setSavingPrompt(false);
              }
            }}
            placeholder="Query name (e.g. Open critical incidents)…"
            className="flex-1 max-w-sm px-3 py-1 rounded-full bg-[#100e0b] border border-[#3a352b] text-[#efe7d2] focus:outline-none focus:border-[#f2c230]"
          />
          <button
            onClick={() => {
              if (!saveName.trim()) return;
              onSaveQuery(saveName.trim(), source);
              setSaveName("");
              setSavingPrompt(false);
            }}
            className="px-3.5 py-1 rounded-full bg-[#f2c230] text-[#14120f] font-bold"
          >
            Save
          </button>
        </div>
      )}

      {/* Editor + Results */}
      <div className="flex-1 min-h-0 flex flex-col lg:flex-row divide-y lg:divide-y-0 lg:divide-x divide-[#2e2a22]">
        <div className="lg:w-[44%] flex flex-col min-h-0 p-3 gap-2">
          <textarea
            value={source}
            onChange={(e) => setSource(e.target.value)}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                e.preventDefault();
                void runExecute();
              }
            }}
            spellCheck={false}
            placeholder='events.where { .severity == "critical" }.sort { .timestamp desc }.limit(25)'
            className="flex-1 min-h-[96px] p-3 rounded-xl bg-[#0c0b09] border border-[#342f26] font-mono text-xs text-[#efe7d2] focus:outline-none focus:border-[#f2c230] resize-none"
          />

          {showParams && execMode === "query" && (
            <textarea
              rows={3}
              value={paramsText}
              onChange={(e) => setParamsText(e.target.value)}
              spellCheck={false}
              placeholder='{"id": "inc_..."}'
              className="p-2.5 rounded-xl bg-[#0c0b09] border border-[#342f26] font-mono text-xs text-[#f2c230] focus:outline-none focus:border-[#f2c230] resize-none"
            />
          )}

          {savedQueries.length > 0 && (
            <div className="flex items-center gap-1.5 overflow-x-auto pb-0.5">
              {savedQueries.map((sq) => (
                <div
                  key={sq.id}
                  className="shrink-0 inline-flex items-center gap-1 rounded-full bg-[#242019] border border-[#3a352b] pl-2.5 pr-1.5 py-0.5 text-[11px]"
                >
                  <button onClick={() => setSource(sq.query)} className="text-[#efe7d2] hover:text-[#f2c230]">
                    {sq.name}
                  </button>
                  <button onClick={() => onDeleteSavedQuery(sq.id)} className="text-[#8f8873] hover:text-[#e79a83] p-0.5">
                    <Trash2 className="w-2.5 h-2.5" />
                  </button>
                </div>
              ))}
            </div>
          )}
        </div>

        <div className="flex-1 flex flex-col min-h-0 overflow-hidden">
          <div className="px-3.5 py-1.5 border-b border-[#2e2a22] bg-[#1a1713] flex items-center justify-between text-[11px]">
            <div className="font-mono text-[#9b937e]">
              {rows !== null
                ? `${rows.length} row${rows.length === 1 ? "" : "s"}${elapsedMs !== null ? ` · ${elapsedMs} ms` : ""}${lsn ? ` · LSN ${lsn}` : ""}`
                : "Output"}
            </div>
            {rows && rows.length > 0 && (
              <div className="inline-flex rounded-full bg-[#100e0b] border border-[#3a352b] p-0.5">
                <button
                  onClick={() => setResultView("table")}
                  className={`p-1 rounded-full ${resultView === "table" ? "bg-[#f2c230] text-[#14120f]" : "text-[#9b937e]"}`}
                >
                  <Table2 className="w-3 h-3" />
                </button>
                <button
                  onClick={() => setResultView("json")}
                  className={`p-1 rounded-full ${resultView === "json" ? "bg-[#f2c230] text-[#14120f]" : "text-[#9b937e]"}`}
                >
                  <Braces className="w-3 h-3" />
                </button>
              </div>
            )}
          </div>

          <div className="flex-1 overflow-auto p-3">
            {checkResult && (
              <div
                className={`mb-2 p-2.5 rounded-lg border text-xs font-mono flex items-start gap-2 ${
                  checkResult.ok
                    ? "bg-[#2f6f4e]/25 border-[#52a67a] text-[#c7f9db]"
                    : "bg-[#c4432c]/25 border-[#e79a83] text-[#ffd4c8]"
                }`}
              >
                {checkResult.ok ? (
                  <>
                    <CheckCircle2 className="w-3.5 h-3.5 shrink-0 mt-0.5" />
                    <span>
                      OK · {checkResult.collection || "—"} · {checkResult.writes ? "WRITES" : "READ-ONLY"} · gives:{" "}
                      {checkResult.gives ? checkResult.gives.map((g) => `${g.name}:${g.type}`).join(", ") : "dynamic"}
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

            {scriptOk && (
              <div className="p-3 rounded-lg bg-[#2f6f4e]/25 border border-[#52a67a] text-xs text-[#c7f9db] flex items-center gap-2">
                <CheckCircle2 className="w-4 h-4" />
                {scriptOk}
              </div>
            )}

            {error && (
              <div className="p-3 rounded-lg bg-[#c4432c]/25 border border-[#e79a83] text-xs font-mono text-[#ffd4c8] whitespace-pre-wrap">
                {error}
              </div>
            )}

            {rows && rows.length === 0 && !error && (
              <div className="text-xs text-[#8f8873] font-mono">Query returned 0 rows.</div>
            )}

            {rows && rows.length > 0 && resultView === "json" && (
              <pre className="font-mono text-xs text-[#efe7d2] whitespace-pre-wrap">{JSON.stringify(rows, null, 2)}</pre>
            )}

            {rows && rows.length > 0 && resultView === "table" && (
              <table className="w-full text-left border-collapse font-mono text-xs">
                <thead>
                  <tr className="border-b border-[#342f26] text-[#f2c230]">
                    {columns.map((c) => (
                      <th key={c} className="py-1.5 px-2.5 font-semibold whitespace-nowrap">
                        {c}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody className="divide-y divide-[#242019]">
                  {rows.map((r, i) => (
                    <tr key={i} className="hover:bg-[#242019]">
                      {columns.map((c) => {
                        const v = r[c];
                        return (
                          <td key={c} className="py-1.5 px-2.5 max-w-[260px] truncate text-[#efe7d2]">
                            {v === null || v === undefined
                              ? "null"
                              : typeof v === "object"
                              ? JSON.stringify(v)
                              : String(v)}
                          </td>
                        );
                      })}
                    </tr>
                  ))}
                </tbody>
              </table>
            )}

            {!rows && !error && !scriptOk && !checkResult && (
              <div className="text-xs text-[#8f8873] font-mono">
                Press <kbd className="px-1.5 py-0.5 rounded border border-[#4a4538] text-[#f2c230]">⌘ + Enter</kbd> to run an OQL query or script.
              </div>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
