import { useCallback, useEffect, useMemo, useState } from "react";
import { Bookmark, Database, Folder, Plus, Terminal, Trash2, X } from "lucide-react";
import { OwlClient } from "./lib/owl";
import {
  loadConnections,
  loadSavedQueries,
  loadTheme,
  saveConnections,
  saveSavedQueries,
  saveTheme,
  type OwlTheme,
  type SavedConnection,
  type SavedQuery,
} from "./lib/storage";
import { CollectionView } from "./components/CollectionView";
import { CommandPalette } from "./components/CommandPalette";
import { ConnectionModal } from "./components/ConnectionModal";
import { DatabaseOverview } from "./components/DatabaseOverview";
import { GraphWalkDrawer } from "./components/GraphWalkDrawer";
import { OqlShell } from "./components/OqlShell";
import { OwlMark } from "./components/OwlMark";
import { Sidebar, type ConnectionRuntime } from "./components/Sidebar";

type WorkspaceTab =
  | { id: string; kind: "overview"; connectionId: string }
  | { id: string; kind: "collection"; connectionId: string; collection: string; filter?: string }
  | { id: string; kind: "shell"; connectionId: string; initialQuery?: string };

export function App() {
  const [theme, setTheme] = useState<OwlTheme>(() => loadTheme());
  const [connections, setConnections] = useState<SavedConnection[]>(() => loadConnections());
  const [runtime, setRuntime] = useState<Record<string, ConnectionRuntime>>({});
  const [savedQueries, setSavedQueries] = useState<SavedQuery[]>(() => loadSavedQueries());

  const [tabs, setTabs] = useState<WorkspaceTab[]>(() => {
    const initial = loadConnections();
    if (initial.length > 0) {
      return [{ id: `overview:${initial[0].id}`, kind: "overview", connectionId: initial[0].id }];
    }
    return [];
  });
  const [activeTabId, setActiveTabId] = useState<string>(() => {
    const initial = loadConnections();
    return initial.length > 0 ? `overview:${initial[0].id}` : "";
  });

  const [connModal, setConnModal] = useState<{ open: boolean; editing: SavedConnection | null }>({
    open: false,
    editing: null,
  });
  const [shellDrawerOpen, setShellDrawerOpen] = useState(false);
  const [shellSeed, setShellSeed] = useState<string | undefined>();
  const [queriesModalOpen, setQueriesModalOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [walkState, setWalkState] = useState<{ collection: string; doc: Record<string, unknown> } | null>(null);

  const [toast, setToast] = useState<{ msg: string; isError?: boolean } | null>(null);
  const showToast = useCallback((msg: string, isError = false) => {
    setToast({ msg, isError });
    window.setTimeout(() => setToast((curr) => (curr?.msg === msg ? null : curr)), 3500);
  }, []);

  // Sync theme class on <html>
  useEffect(() => {
    document.documentElement.classList.toggle("night", theme === "night");
    saveTheme(theme);
  }, [theme]);

  const clients = useMemo(() => {
    const map: Record<string, OwlClient> = {};
    for (const c of connections) map[c.id] = new OwlClient(c.url, c.token);
    return map;
  }, [connections]);

  const refreshConnection = useCallback(async (conn: SavedConnection) => {
    const client = new OwlClient(conn.url, conn.token);
    setRuntime((prev) => ({
      ...prev,
      [conn.id]: { ...prev[conn.id], status: "connecting", error: undefined },
    }));
    try {
      const [health, catalogue] = await Promise.all([client.health(), client.catalogue()]);
      setRuntime((prev) => ({
        ...prev,
        [conn.id]: { status: "connected", health, catalogue },
      }));
    } catch (err) {
      setRuntime((prev) => ({
        ...prev,
        [conn.id]: {
          status: "error",
          error: err instanceof Error ? err.message : String(err),
        },
      }));
    }
  }, []);

  useEffect(() => {
    for (const c of connections) void refreshConnection(c);
  }, [connections, refreshConnection]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "j") {
        e.preventDefault();
        setShellDrawerOpen((v) => !v);
      } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPaletteOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  const activeTab = tabs.find((t) => t.id === activeTabId) || tabs[0];
  const activeConnectionId = activeTab?.connectionId || connections[0]?.id || "";
  const activeConn = connections.find((c) => c.id === activeConnectionId) || connections[0];
  const activeClient = activeConn ? clients[activeConn.id] : undefined;
  const activeRuntime = activeConn ? runtime[activeConn.id] : undefined;

  const openOverviewTab = (connId: string) => {
    const id = `overview:${connId}`;
    setTabs((prev) => (prev.some((t) => t.id === id) ? prev : [...prev, { id, kind: "overview", connectionId: connId }]));
    setActiveTabId(id);
  };

  const openCollectionTab = (connId: string, collection: string, filter?: string) => {
    const id = `col:${connId}:${collection}`;
    setTabs((prev) => {
      const exists = prev.find((t) => t.id === id);
      if (exists) {
        return prev.map((t) => (t.id === id && t.kind === "collection" ? { ...t, filter: filter ?? t.filter } : t));
      }
      return [...prev, { id, kind: "collection", connectionId: connId, collection, filter }];
    });
    setActiveTabId(id);
  };

  const openShellTab = (connId: string, initialQuery?: string) => {
    const id = `shell:${Date.now()}`;
    setTabs((prev) => [...prev, { id, kind: "shell", connectionId: connId, initialQuery }]);
    setActiveTabId(id);
  };

  const closeTab = (id: string) => {
    setTabs((prev) => {
      const idx = prev.findIndex((t) => t.id === id);
      const next = prev.filter((t) => t.id !== id);
      if (activeTabId === id) {
        const fallback = next[Math.max(0, idx - 1)] || next[0];
        setActiveTabId(fallback?.id || "");
      }
      return next;
    });
  };

  const handleSaveConnection = (conn: SavedConnection) => {
    setConnections((prev) => {
      const exists = prev.some((c) => c.id === conn.id);
      const next = exists ? prev.map((c) => (c.id === conn.id ? conn : c)) : [...prev, conn];
      saveConnections(next);
      return next;
    });
    setConnModal({ open: false, editing: null });
    openOverviewTab(conn.id);
    showToast(`Saved connection "${conn.name}"`);
  };

  const handleDeleteConnection = (id: string) => {
    setConnections((prev) => {
      const next = prev.filter((c) => c.id !== id);
      saveConnections(next);
      return next;
    });
    setTabs((prev) => prev.filter((t) => t.connectionId !== id));
    setConnModal({ open: false, editing: null });
    showToast("Connection removed");
  };

  const handleSaveQuery = (name: string, query: string) => {
    const next: SavedQuery[] = [
      { id: `sq_${Date.now()}`, name, connectionId: activeConnectionId, query, createdAt: new Date().toISOString() },
      ...savedQueries,
    ];
    setSavedQueries(next);
    saveSavedQueries(next);
    showToast(`Saved query "${name}"`);
  };

  const handleDeleteSavedQuery = (id: string) => {
    const next = savedQueries.filter((q) => q.id !== id);
    setSavedQueries(next);
    saveSavedQueries(next);
  };

  return (
    <div className="h-screen w-screen flex overflow-hidden bg-[var(--bg)] text-[var(--fg)]">
      {/* Left Sidebar */}
      <Sidebar
        connections={connections}
        runtime={runtime}
        activeConnectionId={activeConnectionId}
        activeCollection={activeTab?.kind === "collection" ? activeTab.collection : undefined}
        theme={theme}
        onToggleTheme={() => setTheme((t) => (t === "paper" ? "night" : "paper"))}
        onSelectOverview={openOverviewTab}
        onSelectCollection={(connId, col) => openCollectionTab(connId, col)}
        onAddConnection={() => setConnModal({ open: true, editing: null })}
        onEditConnection={(c) => setConnModal({ open: true, editing: c })}
        onRefreshConnection={(connId) => {
          const c = connections.find((x) => x.id === connId);
          if (c) void refreshConnection(c);
        }}
        onOpenShell={() => setShellDrawerOpen((v) => !v)}
        onOpenSavedQueries={() => setQueriesModalOpen(true)}
        onOpenCommandPalette={() => setPaletteOpen(true)}
        savedQueriesCount={savedQueries.length}
      />

      {/* Right Workspace Column */}
      <div className="flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden">
        {/* Multi-Tab Strip */}
        <div className="h-11 px-2 pt-1.5 bg-[var(--bg)] border-b-2 border-[var(--border)] flex items-end gap-1 overflow-x-auto shrink-0">
          {tabs.map((tab) => {
            const isActive = tab.id === activeTab?.id;
            const conn = connections.find((c) => c.id === tab.connectionId);
            const label =
              tab.kind === "overview"
                ? conn?.name || "Database"
                : tab.kind === "collection"
                ? tab.collection
                : "OQL Shell";
            const Icon = tab.kind === "overview" ? Database : tab.kind === "collection" ? Folder : Terminal;

            return (
              <div
                key={tab.id}
                onClick={() => setActiveTabId(tab.id)}
                className={`group h-9 px-3.5 rounded-t-xl flex items-center gap-2 border-2 border-b-0 text-xs cursor-pointer shrink-0 transition ${
                  isActive
                    ? "bg-[var(--surface-2)] text-[var(--fg)] border-[var(--border)] font-bold -mb-[2px] pb-[2px]"
                    : "bg-[var(--surface)]/70 text-[var(--fg-muted)] border-transparent hover:bg-[var(--surface)] hover:text-[var(--fg)]"
                }`}
              >
                <Icon className={`w-3.5 h-3.5 ${isActive ? "text-[#c4432c]" : "opacity-60"}`} />
                <span className="font-mono max-w-[160px] truncate">{label}</span>
                {tabs.length > 1 && (
                  <button
                    onClick={(e) => {
                      e.stopPropagation();
                      closeTab(tab.id);
                    }}
                    className="ml-0.5 p-0.5 rounded-full hover:bg-[#f2c230] hover:text-[#14120f] opacity-55 group-hover:opacity-100"
                  >
                    <X className="w-3 h-3" />
                  </button>
                )}
              </div>
            );
          })}

          {activeConn && (
            <button
              onClick={() => openShellTab(activeConn.id)}
              title="New OQL Shell tab"
              className="h-8 w-8 mb-0.5 rounded-full flex items-center justify-center text-[var(--fg-muted)] hover:bg-[#f2c230] hover:text-[#14120f] transition shrink-0"
            >
              <Plus className="w-4 h-4" />
            </button>
          )}
        </div>

        {/* Main Content */}
        <div className="flex-1 flex flex-col min-h-0 overflow-hidden">
          {!activeConn || !activeClient ? (
            <div className="flex-1 flex flex-col items-center justify-center p-8 text-center space-y-5">
              <OwlMark size={56} />
              <div className="space-y-1.5">
                <h1 className="font-display text-3xl uppercase tracking-wide text-[var(--fg)]">
                  Your data is already a graph.
                </h1>
                <p className="text-xs text-[var(--fg-muted)] max-w-sm">
                  Add a connection to any running <code className="font-mono font-bold">owl-server</code> to browse collections, inspect schemas, and run OQL.
                </p>
              </div>
              <button
                onClick={() => setConnModal({ open: true, editing: null })}
                className="owl-btn owl-btn-tape px-5 py-2.5 text-xs"
              >
                <Plus className="w-4 h-4" />
                Add Connection
              </button>
            </div>
          ) : activeTab?.kind === "collection" ? (
            (() => {
              const colObj = activeRuntime?.catalogue?.collections.find((c) => c.name === activeTab.collection);
              if (!colObj) {
                return (
                  <div className="flex-1 flex items-center justify-center text-xs text-[var(--fg-muted)] font-mono">
                    {activeRuntime?.status === "connecting"
                      ? `Loading ${activeTab.collection}…`
                      : `Collection "${activeTab.collection}" not found in catalogue.`}
                  </div>
                );
              }
              return (
                <CollectionView
                  key={`${activeConn.id}:${colObj.name}`}
                  connection={activeConn}
                  client={activeClient}
                  collection={colObj}
                  initialFilter={activeTab.filter || ""}
                  onSelectOverview={() => openOverviewTab(activeConn.id)}
                  onJumpRef={(targetCol, targetId) =>
                    openCollectionTab(activeConn.id, targetCol, targetId ? `.id == "${targetId}"` : "")
                  }
                  onWalkGraph={(colName, doc) => setWalkState({ collection: colName, doc })}
                  onRefreshCatalogue={() => void refreshConnection(activeConn)}
                  onOpenShell={(seed) => {
                    setShellSeed(seed);
                    setShellDrawerOpen(true);
                  }}
                  onToast={showToast}
                />
              );
            })()
          ) : activeTab?.kind === "shell" ? (
            <OqlShell
              key={activeTab.id}
              mode="tab"
              client={activeClient}
              connectionName={activeConn.name}
              initialQuery={activeTab.initialQuery}
              savedQueries={savedQueries}
              onSaveQuery={handleSaveQuery}
              onDeleteSavedQuery={handleDeleteSavedQuery}
              onRefreshCatalogue={() => void refreshConnection(activeConn)}
            />
          ) : (
            <DatabaseOverview
              connection={activeConn}
              client={activeClient}
              health={activeRuntime?.health}
              catalogue={activeRuntime?.catalogue}
              loading={activeRuntime?.status === "connecting"}
              error={activeRuntime?.error}
              onRefresh={() => void refreshConnection(activeConn)}
              onSelectCollection={(name) => openCollectionTab(activeConn.id, name)}
              onOpenShell={() => setShellDrawerOpen(true)}
              onToast={showToast}
            />
          )}

          {/* Slide-up OQL Shell Drawer */}
          {shellDrawerOpen && activeConn && activeClient && activeTab?.kind !== "shell" && (
            <OqlShell
              key={`drawer:${activeConn.id}:${shellSeed || ""}`}
              mode="drawer"
              client={activeClient}
              connectionName={activeConn.name}
              initialQuery={shellSeed}
              savedQueries={savedQueries}
              onSaveQuery={handleSaveQuery}
              onDeleteSavedQuery={handleDeleteSavedQuery}
              onRefreshCatalogue={() => void refreshConnection(activeConn)}
              onClose={() => setShellDrawerOpen(false)}
            />
          )}
        </div>
      </div>

      {/* Graph Walk Drawer */}
      {walkState && activeConn && activeClient && activeRuntime?.catalogue && (
        <GraphWalkDrawer
          client={activeClient}
          catalogue={activeRuntime.catalogue}
          startCollection={walkState.collection}
          startDoc={walkState.doc}
          onClose={() => setWalkState(null)}
          onOpenInCollection={(col, filter) => openCollectionTab(activeConn.id, col, filter)}
          onOpenInShell={(oql) => {
            setWalkState(null);
            setShellSeed(oql);
            setShellDrawerOpen(true);
          }}
        />
      )}

      {/* Command Palette (⌘K) */}
      {paletteOpen && (
        <CommandPalette
          connections={connections}
          runtime={runtime}
          savedQueries={savedQueries}
          theme={theme}
          onClose={() => setPaletteOpen(false)}
          onSelectOverview={openOverviewTab}
          onSelectCollection={(connId, col) => openCollectionTab(connId, col)}
          onOpenShell={(q) => {
            if (q && activeConn) {
              openShellTab(activeConn.id, q);
            } else {
              setShellDrawerOpen(true);
            }
          }}
          onAddConnection={() => setConnModal({ open: true, editing: null })}
          onToggleTheme={() => setTheme((t) => (t === "paper" ? "night" : "paper"))}
        />
      )}

      {/* Modals */}
      {connModal.open && (
        <ConnectionModal
          initial={connModal.editing}
          onClose={() => setConnModal({ open: false, editing: null })}
          onSave={handleSaveConnection}
          onDelete={handleDeleteConnection}
        />
      )}

      {queriesModalOpen && (
        <div
          className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px] flex items-center justify-center p-4"
          onClick={() => setQueriesModalOpen(false)}
        >
          <div onClick={(e) => e.stopPropagation()} className="w-full max-w-lg owl-card overflow-hidden">
            <div className="px-5 py-3.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between">
              <div className="flex items-center gap-2">
                <Bookmark className="w-4 h-4 text-[#c4432c]" />
                <h3 className="font-display text-lg uppercase tracking-wide text-[var(--fg)]">My Saved Queries</h3>
              </div>
              <button onClick={() => setQueriesModalOpen(false)} className="p-1 text-[var(--fg-muted)] hover:text-[var(--fg)]">
                <X className="w-4 h-4" />
              </button>
            </div>
            <div className="p-4 max-h-[60vh] overflow-y-auto space-y-2">
              {savedQueries.length === 0 ? (
                <div className="py-8 text-center text-xs text-[var(--fg-muted)]">
                  No saved queries yet. Open the OQL Shell (<kbd className="font-mono font-bold">⌘J</kbd>) and click <strong>Save</strong>.
                </div>
              ) : (
                savedQueries.map((sq) => (
                  <div
                    key={sq.id}
                    className="p-3 rounded-xl bg-[var(--bg)] border-2 border-[var(--border-subtle)] hover:border-[var(--border)] flex items-start justify-between gap-3 transition"
                  >
                    <button
                      onClick={() => {
                        setQueriesModalOpen(false);
                        if (activeConn) openShellTab(activeConn.id, sq.query);
                      }}
                      className="flex-1 text-left min-w-0"
                    >
                      <div className="text-xs font-bold text-[var(--fg)]">{sq.name}</div>
                      <div className="text-[11px] font-mono text-[var(--fg-muted)] truncate mt-1">{sq.query}</div>
                    </button>
                    <button onClick={() => handleDeleteSavedQuery(sq.id)} className="p-1 text-[var(--fg-muted)] hover:text-[#c4432c]">
                      <Trash2 className="w-3.5 h-3.5" />
                    </button>
                  </div>
                ))
              )}
            </div>
          </div>
        </div>
      )}

      {/* Toast */}
      {toast && (
        <div
          className={`fixed bottom-4 right-4 z-50 px-4 py-2.5 rounded-full border-2 shadow-[3px_3px_0_#14120f] text-xs font-semibold ${
            toast.isError
              ? "bg-[#c4432c] border-[#14120f] text-[#f4eedd]"
              : "bg-[#14120f] border-[#14120f] text-[#f2c230]"
          }`}
        >
          {toast.msg}
        </div>
      )}
    </div>
  );
}
export default App;
