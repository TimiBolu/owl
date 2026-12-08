import { useState } from "react";
import {
  Bookmark,
  ChevronDown,
  ChevronRight,
  Database,
  Folder,
  Moon,
  MoreHorizontal,
  Plus,
  RefreshCw,
  Search,
  Sun,
  Terminal,
} from "lucide-react";
import type { OwlCatalogue, OwlHealth } from "../lib/owl";
import { CONNECTION_COLORS, type OwlTheme, type SavedConnection } from "../lib/storage";
import { OwlMark } from "./OwlMark";

export interface ConnectionRuntime {
  status: "idle" | "connecting" | "connected" | "error";
  health?: OwlHealth;
  catalogue?: OwlCatalogue;
  error?: string;
}

interface SidebarProps {
  connections: SavedConnection[];
  runtime: Record<string, ConnectionRuntime>;
  activeConnectionId: string;
  activeCollection?: string;
  theme: OwlTheme;
  onToggleTheme: () => void;
  onSelectOverview: (connId: string) => void;
  onSelectCollection: (connId: string, collection: string) => void;
  onAddConnection: () => void;
  onEditConnection: (conn: SavedConnection) => void;
  onRefreshConnection: (connId: string) => void;
  onOpenShell: () => void;
  onOpenSavedQueries: () => void;
  onOpenCommandPalette: () => void;
  savedQueriesCount: number;
}

export function Sidebar({
  connections,
  runtime,
  activeConnectionId,
  activeCollection,
  theme,
  onToggleTheme,
  onSelectOverview,
  onSelectCollection,
  onAddConnection,
  onEditConnection,
  onRefreshConnection,
  onOpenShell,
  onOpenSavedQueries,
  onOpenCommandPalette,
  savedQueriesCount,
}: SidebarProps) {
  const [search, setSearch] = useState("");
  const [collapsed, setCollapsed] = useState<Record<string, boolean>>({});

  const activeConn = connections.find((c) => c.id === activeConnectionId) || connections[0];
  const q = search.trim().toLowerCase();

  return (
    <aside className="w-[268px] shrink-0 h-full flex flex-col border-r-2 border-[var(--border)] bg-[var(--surface)] select-none">
      {/* Brand header with Blinking Owl + Anton wordmark + Paper/Night toggle */}
      <div className="h-14 px-3.5 flex items-center justify-between border-b-2 border-[var(--border)] bg-[var(--surface-2)]">
        <div className="flex items-center gap-2.5 min-w-0">
          <OwlMark size={30} interactive />
          <div className="leading-none">
            <div className="font-display text-[20px] tracking-[0.04em] uppercase text-[var(--fg)] leading-none">
              OWL <span className="text-[#c4432c]">EXPLORER</span>
            </div>
          </div>
        </div>
        <div className="flex items-center gap-1.5">
          <button
            onClick={onOpenCommandPalette}
            title="Command Palette (⌘K)"
            className="px-2 py-1 rounded-full border-2 border-[var(--border)] bg-[var(--bg)] hover:bg-[#f2c230] hover:text-[#14120f] font-mono text-[10px] font-bold text-[var(--fg)] transition"
          >
            ⌘K
          </button>
          <button
            onClick={onToggleTheme}
            title={theme === "paper" ? "Switch to Night Owl mode" : "Switch to Paper Day mode"}
            className="p-1.5 rounded-full border-2 border-[var(--border)] bg-[var(--bg)] hover:bg-[#f2c230] hover:text-[#14120f] text-[var(--fg)] transition"
          >
            {theme === "paper" ? <Moon className="w-3.5 h-3.5" /> : <Sun className="w-3.5 h-3.5" />}
          </button>
        </div>
      </div>

      {/* Quick Editorial Shortcuts (.key style) */}
      <div className="p-3 grid grid-cols-2 gap-2 border-b-2 border-[var(--border-subtle)]">
        <button
          onClick={onOpenShell}
          className="flex items-center justify-center gap-1.5 px-2.5 py-2 rounded-lg bg-[#14120f] hover:bg-[#f2c230] text-[#f4eedd] hover:text-[#14120f] font-mono text-[11px] font-semibold uppercase tracking-wider transition border-2 border-[#14120f]"
        >
          <Terminal className="w-3.5 h-3.5" />
          OQL Shell
        </button>
        <button
          onClick={onOpenSavedQueries}
          className="flex items-center justify-center gap-1.5 px-2.5 py-2 rounded-lg bg-[var(--bg)] hover:bg-[#f2c230] text-[var(--fg)] hover:text-[#14120f] font-mono text-[11px] font-semibold uppercase tracking-wider transition border-2 border-[var(--border)]"
        >
          <Bookmark className="w-3.5 h-3.5" />
          Queries
          {savedQueriesCount > 0 && (
            <span className="px-1.5 rounded-full bg-[#14120f] text-[#f2c230] text-[10px]">
              {savedQueriesCount}
            </span>
          )}
        </button>
      </div>

      {/* Connections header + search */}
      <div className="px-3 pt-3 pb-2.5 space-y-2 border-b border-[var(--border-subtle)]">
        <div className="flex items-center justify-between">
          <span className="font-mono text-[11px] font-bold uppercase tracking-[0.14em] text-[var(--fg-muted)]">
            Connections ({connections.length})
          </span>
          <div className="flex items-center gap-1">
            <button
              onClick={onAddConnection}
              title="New Connection"
              className="p-1 rounded-md border border-transparent hover:border-[var(--border)] hover:bg-[#f2c230] hover:text-[#14120f] text-[var(--fg-muted)] transition"
            >
              <Plus className="w-3.5 h-3.5" />
            </button>
            {activeConn && (
              <button
                onClick={() => onRefreshConnection(activeConn.id)}
                title="Refresh Active Connection"
                className="p-1 rounded-md border border-transparent hover:border-[var(--border)] hover:bg-[#f2c230] hover:text-[#14120f] text-[var(--fg-muted)] transition"
              >
                <RefreshCw
                  className={`w-3.5 h-3.5 ${
                    runtime[activeConn.id]?.status === "connecting" ? "animate-spin text-[#c4432c]" : ""
                  }`}
                />
              </button>
            )}
          </div>
        </div>

        <div className="relative">
          <Search className="w-3.5 h-3.5 text-[var(--fg-muted)] absolute left-2.5 top-1/2 -translate-y-1/2" />
          <input
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Filter collections…"
            className="w-full pl-8 pr-2.5 py-1.5 rounded-lg bg-[var(--bg)] border-2 border-[var(--border-subtle)] focus:border-[var(--border)] text-xs text-[var(--fg)] placeholder-[var(--fg-muted)] focus:outline-none font-mono"
          />
        </div>
      </div>

      {/* Connections & Collections Tree */}
      <div className="flex-1 overflow-y-auto p-2 space-y-2">
        {connections.map((conn) => {
          const rt = runtime[conn.id];
          const isConnActive = conn.id === activeConnectionId;
          const isCollapsed = !!collapsed[conn.id];
          const cols = (rt?.catalogue?.collections || []).filter(
            (c) => !q || c.name.toLowerCase().includes(q),
          );
          const cTheme = CONNECTION_COLORS[conn.color || "tape"];

          return (
            <div
              key={conn.id}
              className={`rounded-xl border-2 border-[var(--border-subtle)] overflow-hidden bg-[var(--surface-2)] border-l-[5px] ${cTheme.stripe}`}
            >
              <div
                className={`group flex items-center justify-between px-2 py-2 text-xs cursor-pointer transition ${
                  isConnActive && !activeCollection
                    ? "bg-[#14120f] text-[#f4eedd]"
                    : "hover:bg-[var(--surface-hover)] text-[var(--fg)]"
                }`}
              >
                <div className="flex items-center gap-1.5 min-w-0 flex-1">
                  <button
                    onClick={(e) => {
                      e.stopPropagation();
                      setCollapsed((p) => ({ ...p, [conn.id]: !p[conn.id] }));
                    }}
                    className="p-0.5 opacity-65 hover:opacity-100 shrink-0"
                  >
                    {isCollapsed ? <ChevronRight className="w-3.5 h-3.5" /> : <ChevronDown className="w-3.5 h-3.5" />}
                  </button>
                  <button
                    onClick={() => onSelectOverview(conn.id)}
                    className="flex items-center gap-2 min-w-0 flex-1 text-left"
                  >
                    <span
                      className={`w-2 h-2 rounded-full shrink-0 border border-black/30 ${
                        rt?.status === "connected"
                          ? cTheme.dot
                          : rt?.status === "error"
                          ? "bg-[#c4432c]"
                          : "bg-[#8c8470]"
                      }`}
                    />
                    <Database className="w-3.5 h-3.5 opacity-75 shrink-0" />
                    <span className="font-semibold truncate">{conn.name}</span>
                  </button>
                </div>

                <button
                  onClick={(e) => {
                    e.stopPropagation();
                    onEditConnection(conn);
                  }}
                  title="Edit connection"
                  className="opacity-0 group-hover:opacity-100 p-1 rounded hover:bg-black/15 transition"
                >
                  <MoreHorizontal className="w-3.5 h-3.5" />
                </button>
              </div>

              {!isCollapsed && (
                <div className="py-1 px-1.5 space-y-0.5 border-t border-[var(--border-subtle)]">
                  {rt?.status === "error" && (
                    <div className="m-1 px-2.5 py-1.5 rounded-lg bg-[#c4432c]/10 border border-[#c4432c]/40 text-[11px] text-[#c4432c] font-mono">
                      Offline — click ⋯ to edit
                    </div>
                  )}
                  {rt?.status === "connecting" && !rt.catalogue && (
                    <div className="px-3 py-1.5 text-[11px] text-[var(--fg-muted)] font-mono">Connecting…</div>
                  )}
                  {cols.map((col) => {
                    const isColActive = isConnActive && activeCollection === col.name;
                    return (
                      <button
                        key={col.name}
                        onClick={() => onSelectCollection(conn.id, col.name)}
                        className={`w-full flex items-center justify-between px-2.5 py-1.5 rounded-lg text-xs transition ${
                          isColActive
                            ? "bg-[#f2c230] text-[#14120f] font-bold border-2 border-[#14120f] shadow-[2px_2px_0_var(--shadow-color)]"
                            : "text-[var(--fg)] hover:bg-[var(--surface-hover)] border-2 border-transparent"
                        }`}
                      >
                        <span className="flex items-center gap-2 min-w-0">
                          <Folder className={`w-3.5 h-3.5 shrink-0 ${isColActive ? "text-[#14120f]" : "text-[var(--fg-muted)]"}`} />
                          <span className="truncate font-mono text-[12px]">{col.name}</span>
                        </span>
                        <span
                          className={`text-[10.5px] font-mono px-1.5 py-0.2 rounded-full tabular-nums ${
                            isColActive
                              ? "bg-[#14120f] text-[#f2c230] font-semibold"
                              : "text-[var(--fg-muted)]"
                          }`}
                        >
                          {col.rows}
                        </span>
                      </button>
                    );
                  })}
                  {rt?.status === "connected" && cols.length === 0 && (
                    <div className="px-3 py-1.5 text-[11px] text-[var(--fg-muted)] italic">
                      {q ? "No matching collections" : "No collections yet"}
                    </div>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>

      {/* Footer status strip */}
      {activeConn && (
        <div className="px-3.5 py-2 border-t-2 border-[var(--border)] bg-[#14120f] text-[#f4eedd] flex items-center justify-between text-[11px] font-mono">
          <span className="truncate opacity-85">{activeConn.url.replace(/^https?:\/\//, "")}</span>
          {runtime[activeConn.id]?.health && (
            <span className="text-[#f2c230] font-bold shrink-0">
              v{runtime[activeConn.id].health?.version}
            </span>
          )}
        </div>
      )}
    </aside>
  );
}
