import { useEffect, useMemo, useState } from "react";
import { Bookmark, Database, Folder, Moon, Plus, Search, Sun, Terminal } from "lucide-react";
import type { OwlTheme, SavedConnection, SavedQuery } from "../lib/storage";
import type { ConnectionRuntime } from "./Sidebar";

interface CommandItem {
  id: string;
  group: string;
  label: string;
  hint?: string;
  icon: typeof Folder;
  run: () => void;
}

interface CommandPaletteProps {
  connections: SavedConnection[];
  runtime: Record<string, ConnectionRuntime>;
  savedQueries: SavedQuery[];
  theme: OwlTheme;
  onClose: () => void;
  onSelectOverview: (connId: string) => void;
  onSelectCollection: (connId: string, collection: string) => void;
  onOpenShell: (query?: string) => void;
  onAddConnection: () => void;
  onToggleTheme: () => void;
}

export function CommandPalette({
  connections,
  runtime,
  savedQueries,
  theme,
  onClose,
  onSelectOverview,
  onSelectCollection,
  onOpenShell,
  onAddConnection,
  onToggleTheme,
}: CommandPaletteProps) {
  const [query, setQuery] = useState("");
  const [selectedIdx, setSelectedIdx] = useState(0);

  const items = useMemo<CommandItem[]>(() => {
    const list: CommandItem[] = [];

    // Collections across all connected servers
    for (const conn of connections) {
      list.push({
        id: `ov:${conn.id}`,
        group: "Databases",
        label: conn.name,
        hint: conn.url.replace(/^https?:\/\//, ""),
        icon: Database,
        run: () => onSelectOverview(conn.id),
      });
      const cols = runtime[conn.id]?.catalogue?.collections || [];
      for (const col of cols) {
        list.push({
          id: `col:${conn.id}:${col.name}`,
          group: `Collections · ${conn.name}`,
          label: col.name,
          hint: `${col.rows} docs · ${col.fields.length} fields`,
          icon: Folder,
          run: () => onSelectCollection(conn.id, col.name),
        });
      }
    }

    // Saved queries
    for (const sq of savedQueries) {
      list.push({
        id: `sq:${sq.id}`,
        group: "Saved Queries",
        label: sq.name,
        hint: sq.query,
        icon: Bookmark,
        run: () => onOpenShell(sq.query),
      });
    }

    // Actions
    list.push(
      {
        id: "act:shell",
        group: "Actions",
        label: "Open OQL Shell",
        hint: "⌘J",
        icon: Terminal,
        run: () => onOpenShell(),
      },
      {
        id: "act:theme",
        group: "Actions",
        label: theme === "paper" ? "Switch to Night Owl Mode" : "Switch to Paper Day Mode",
        hint: theme === "paper" ? "dark" : "light",
        icon: theme === "paper" ? Moon : Sun,
        run: onToggleTheme,
      },
      {
        id: "act:conn",
        group: "Actions",
        label: "New OwlDB Connection",
        icon: Plus,
        run: onAddConnection,
      },
    );

    const q = query.trim().toLowerCase();
    if (!q) return list;
    return list.filter(
      (item) =>
        item.label.toLowerCase().includes(q) ||
        item.group.toLowerCase().includes(q) ||
        (item.hint || "").toLowerCase().includes(q),
    );
  }, [connections, runtime, savedQueries, theme, query, onSelectOverview, onSelectCollection, onOpenShell, onAddConnection, onToggleTheme]);

  useEffect(() => {
    setSelectedIdx(0);
  }, [query]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onClose();
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        setSelectedIdx((i) => Math.min(items.length - 1, i + 1));
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        setSelectedIdx((i) => Math.max(0, i - 1));
      } else if (e.key === "Enter" && items[selectedIdx]) {
        e.preventDefault();
        items[selectedIdx].run();
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [items, selectedIdx, onClose]);

  return (
    <div
      className="fixed inset-0 z-50 bg-black/50 backdrop-blur-[2px] flex items-start justify-center pt-[14vh] p-4"
      onClick={onClose}
    >
      <div
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-xl owl-card overflow-hidden"
      >
        <div className="px-4 py-3 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center gap-3">
          <Search className="w-4 h-4 text-[var(--fg-muted)] shrink-0" />
          <input
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Jump to collection, saved query, or action…"
            className="flex-1 bg-transparent text-sm font-mono text-[var(--fg)] placeholder-[var(--fg-muted)] focus:outline-none"
          />
          <kbd className="px-2 py-0.5 rounded border border-[var(--border)] font-mono text-[10px] text-[var(--fg-muted)]">
            ESC
          </kbd>
        </div>

        <div className="max-h-[360px] overflow-y-auto p-2 space-y-1">
          {items.length === 0 ? (
            <div className="py-8 text-center text-xs font-mono text-[var(--fg-muted)]">
              No matches for "{query}"
            </div>
          ) : (
            items.map((item, idx) => {
              const Icon = item.icon;
              const active = idx === selectedIdx;
              return (
                <button
                  key={item.id}
                  onMouseEnter={() => setSelectedIdx(idx)}
                  onClick={() => {
                    item.run();
                    onClose();
                  }}
                  className={`w-full px-3 py-2 rounded-xl flex items-center justify-between gap-3 text-left transition ${
                    active
                      ? "bg-[#f2c230] text-[#14120f] font-bold border-2 border-[#14120f] shadow-[2px_2px_0_var(--shadow-color)]"
                      : "text-[var(--fg)] hover:bg-[var(--surface-hover)] border-2 border-transparent"
                  }`}
                >
                  <div className="flex items-center gap-2.5 min-w-0">
                    <Icon className={`w-4 h-4 shrink-0 ${active ? "text-[#14120f]" : "text-[var(--fg-muted)]"}`} />
                    <span className="font-mono text-xs truncate">{item.label}</span>
                  </div>
                  <div className="flex items-center gap-2 shrink-0">
                    {item.hint && (
                      <span
                        className={`font-mono text-[11px] truncate max-w-[200px] ${
                          active ? "text-[#14120f]/75" : "text-[var(--fg-muted)]"
                        }`}
                      >
                        {item.hint}
                      </span>
                    )}
                    <span
                      className={`text-[10px] font-mono uppercase px-1.5 py-0.2 rounded ${
                        active ? "bg-[#14120f] text-[#f2c230]" : "bg-[var(--bg)] text-[var(--fg-muted)]"
                      }`}
                    >
                      {item.group.split(" · ")[0]}
                    </span>
                  </div>
                </button>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
