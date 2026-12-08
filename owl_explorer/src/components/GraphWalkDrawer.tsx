import { useEffect, useState } from "react";
import { ArrowLeft, ArrowRight, ExternalLink, GitFork, Loader2, Terminal, X } from "lucide-react";
import type { CatalogueCollection, OwlCatalogue, OwlClient } from "../lib/owl";
import { PathChips } from "./OwlMark";

interface GraphNode {
  collection: string;
  id: string;
  doc: Record<string, unknown>;
}

interface OutgoingEdge {
  field: string;
  targetCollection: string;
  targetId: string;
  doc: Record<string, unknown> | null;
}

interface IncomingGroup {
  fromCollection: string;
  byField: string;
  total: number;
  rows: Record<string, unknown>[];
}

interface GraphWalkDrawerProps {
  client: OwlClient;
  catalogue: OwlCatalogue;
  startCollection: string;
  startDoc: Record<string, unknown>;
  onClose: () => void;
  onOpenInCollection: (collection: string, filter: string) => void;
  onOpenInShell: (oql: string) => void;
}

function summarizeDoc(doc: Record<string, unknown>): string {
  for (const key of ["title", "name", "slug", "key", "service", "message", "status", "email"]) {
    const v = doc[key];
    if (typeof v === "string" && v.trim()) {
      return v.length > 64 ? v.slice(0, 64) + "…" : v;
    }
  }
  return typeof doc.id === "string" ? doc.id : "document";
}

export function GraphWalkDrawer({
  client,
  catalogue,
  startCollection,
  startDoc,
  onClose,
  onOpenInCollection,
  onOpenInShell,
}: GraphWalkDrawerProps) {
  const [trail, setTrail] = useState<GraphNode[]>(() => [
    {
      collection: startCollection,
      id: String(startDoc.id || ""),
      doc: startDoc,
    },
  ]);

  const current = trail[trail.length - 1];
  const colMeta: CatalogueCollection | undefined = catalogue.collections.find((c) => c.name === current.collection);

  const [loading, setLoading] = useState(false);
  const [outgoing, setOutgoing] = useState<OutgoingEdge[]>([]);
  const [incoming, setIncoming] = useState<IncomingGroup[]>([]);

  useEffect(() => {
    if (!colMeta) return;
    let cancelled = false;
    setLoading(true);

    const loadNeighbors = async () => {
      // 1. Outgoing Ref(...) edges
      const refFields = colMeta.fields.filter(
        (f) => f.refers_to && typeof current.doc[f.name] === "string" && current.doc[f.name],
      );
      const outResults = await Promise.all(
        refFields.map(async (f): Promise<OutgoingEdge> => {
          const targetCol = f.refers_to!;
          const targetId = String(current.doc[f.name]);
          try {
            const res = await client.query<Record<string, unknown>>(
              `${targetCol}.where { .id == $id }.limit(1)`,
              { id: targetId },
              { readOnly: true },
            );
            return { field: f.name, targetCollection: targetCol, targetId, doc: res.rows[0] || null };
          } catch {
            return { field: f.name, targetCollection: targetCol, targetId, doc: null };
          }
        }),
      );

      // 2. Incoming back-reference edges from catalogue relationships
      const inResults = await Promise.all(
        colMeta.relationships.map(async (rel): Promise<IncomingGroup> => {
          try {
            const [rowsRes, countRes] = await Promise.all([
              client.query<Record<string, unknown>>(
                `${rel.from}.where { .${rel.by} == $id }.limit(6)`,
                { id: current.id },
                { readOnly: true },
              ),
              client
                .query<{ count: number }>(
                  `${rel.from}.where { .${rel.by} == $id }.count()`,
                  { id: current.id },
                  { readOnly: true },
                )
                .catch(() => null),
            ]);
            const total = countRes?.rows[0]?.count ?? rowsRes.rows.length;
            return { fromCollection: rel.from, byField: rel.by, total, rows: rowsRes.rows };
          } catch {
            return { fromCollection: rel.from, byField: rel.by, total: 0, rows: [] };
          }
        }),
      );

      if (!cancelled) {
        setOutgoing(outResults);
        setIncoming(inResults);
        setLoading(false);
      }
    };

    void loadNeighbors();
    return () => {
      cancelled = true;
    };
  }, [client, colMeta, current.collection, current.id, current.doc]);

  const stepInto = (collection: string, doc: Record<string, unknown>) => {
    setTrail((prev) => [...prev, { collection, id: String(doc.id || ""), doc }]);
  };

  const stepToIndex = (idx: number) => {
    setTrail((prev) => prev.slice(0, idx + 1));
  };

  const currentOql = `${current.collection}.where { .id == "${current.id}" }`;

  return (
    <div
      className="fixed inset-0 z-50 bg-black/45 backdrop-blur-[1.5px] flex justify-end"
      onClick={onClose}
    >
      <aside
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-xl h-full bg-[var(--bg)] border-l-2 border-[var(--border)] shadow-[-8px_0_0_rgba(20,18,15,0.25)] flex flex-col overflow-hidden"
      >
        {/* Header */}
        <div className="px-5 py-3.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between gap-3">
          <div className="flex items-center gap-2.5 min-w-0">
            <span className="p-1.5 rounded-lg bg-[#f2c230] border-2 border-[#14120f] text-[#14120f]">
              <GitFork className="w-4 h-4" />
            </span>
            <div className="min-w-0">
              <div className="font-display text-lg uppercase tracking-wide text-[var(--fg)] leading-none">
                Graph Walk
              </div>
              <div className="text-[11px] font-mono text-[var(--fg-muted)] mt-0.5 truncate">
                Follow live Ref(...) links across collections
              </div>
            </div>
          </div>

          <div className="flex items-center gap-1.5">
            {trail.length > 1 && (
              <button
                onClick={() => stepToIndex(trail.length - 2)}
                className="owl-btn px-2.5 py-1 text-xs"
              >
                <ArrowLeft className="w-3.5 h-3.5" />
                Back
              </button>
            )}
            <button onClick={onClose} className="p-1.5 rounded-full hover:bg-[var(--surface-hover)] text-[var(--fg-muted)]">
              <X className="w-4 h-4" />
            </button>
          </div>
        </div>

        {/* Trail PathChips */}
        <div className="px-5 py-2.5 border-b border-[var(--border-subtle)] bg-[var(--surface)] overflow-x-auto">
          <PathChips
            items={trail.map((node, idx) => ({
              label: `${node.collection}:${node.id.slice(0, 10)}`,
              onClick: idx < trail.length - 1 ? () => stepToIndex(idx) : undefined,
            }))}
          />
        </div>

        {/* Body */}
        <div className="flex-1 overflow-y-auto p-5 space-y-6">
          {/* Active Node Slip */}
          <div className="owl-card overflow-hidden">
            <div className="px-4 py-2.5 bg-[#14120f] text-[#f4eedd] flex items-center justify-between gap-2">
              <div className="font-mono text-xs font-bold flex items-center gap-2 min-w-0">
                <span className="px-2 py-0.5 rounded-full bg-[#f2c230] text-[#14120f]">{current.collection}</span>
                <span className="truncate">{current.id}</span>
              </div>
              <div className="flex items-center gap-1.5 shrink-0">
                <button
                  onClick={() => onOpenInShell(currentOql)}
                  title="Open in OQL Shell"
                  className="px-2 py-0.5 rounded bg-white/10 hover:bg-[#f2c230] hover:text-[#14120f] text-[11px] font-mono inline-flex items-center gap-1 transition"
                >
                  <Terminal className="w-3 h-3" />
                  OQL
                </button>
                <button
                  onClick={() => {
                    onOpenInCollection(current.collection, `.id == "${current.id}"`);
                    onClose();
                  }}
                  title="Open in Collection tab"
                  className="px-2 py-0.5 rounded bg-white/10 hover:bg-[#f2c230] hover:text-[#14120f] text-[11px] font-mono inline-flex items-center gap-1 transition"
                >
                  <ExternalLink className="w-3 h-3" />
                  Tab
                </button>
              </div>
            </div>
            <div className="p-4 font-mono text-xs space-y-1 max-h-56 overflow-y-auto">
              {Object.entries(current.doc).map(([k, v]) => (
                <div key={k} className="flex items-baseline gap-2">
                  <span className="font-bold text-[var(--fg)] shrink-0">{k}:</span>
                  <span className="text-[var(--fg-muted)] truncate">
                    {v === null || v === undefined ? "null" : typeof v === "object" ? JSON.stringify(v) : String(v)}
                  </span>
                </div>
              ))}
            </div>
          </div>

          {loading ? (
            <div className="py-8 flex items-center justify-center gap-2 text-xs font-mono text-[var(--fg-muted)]">
              <Loader2 className="w-4 h-4 animate-spin text-[#c4432c]" />
              Walking graph edges…
            </div>
          ) : (
            <>
              {/* Outgoing Refs */}
              <div className="space-y-2.5">
                <div className="font-mono text-[11px] font-bold uppercase tracking-[0.14em] text-[var(--fg-muted)] flex items-center gap-2">
                  <ArrowRight className="w-3.5 h-3.5 text-[#c4432c]" />
                  Points To ({outgoing.length})
                </div>
                {outgoing.length === 0 ? (
                  <div className="p-3.5 rounded-xl border-2 border-dashed border-[var(--border-subtle)] text-xs text-[var(--fg-muted)]">
                    No outgoing <code className="font-mono">Ref(...)</code> pointers on this document.
                  </div>
                ) : (
                  <div className="space-y-2">
                    {outgoing.map((edge) => (
                      <button
                        key={`${edge.field}:${edge.targetId}`}
                        disabled={!edge.doc}
                        onClick={() => edge.doc && stepInto(edge.targetCollection, edge.doc)}
                        className="w-full p-3.5 owl-card hover:bg-[#f2c230]/25 text-left flex items-center justify-between gap-3 transition disabled:opacity-50"
                      >
                        <div className="min-w-0">
                          <div className="flex items-center gap-2 font-mono text-xs">
                            <span className="text-[var(--fg-muted)]">.{edge.field}</span>
                            <span className="text-[var(--fg-muted)]">→</span>
                            <span className="px-2 py-0.5 rounded-full bg-[#f2c230] text-[#14120f] font-bold">
                              {edge.targetCollection}
                            </span>
                            <span className="text-[var(--fg-muted)] truncate">{edge.targetId}</span>
                          </div>
                          {edge.doc && (
                            <div className="text-xs text-[var(--fg)] font-medium mt-1 truncate">
                              {summarizeDoc(edge.doc)}
                            </div>
                          )}
                        </div>
                        <ArrowRight className="w-4 h-4 text-[var(--fg-muted)] shrink-0" />
                      </button>
                    ))}
                  </div>
                )}
              </div>

              {/* Incoming Back-References */}
              <div className="space-y-3">
                <div className="font-mono text-[11px] font-bold uppercase tracking-[0.14em] text-[var(--fg-muted)] flex items-center gap-2">
                  <ArrowLeft className="w-3.5 h-3.5 text-[#2f6f4e]" />
                  Referenced By ({incoming.reduce((a, g) => a + g.total, 0)})
                </div>
                {incoming.length === 0 ? (
                  <div className="p-3.5 rounded-xl border-2 border-dashed border-[var(--border-subtle)] text-xs text-[var(--fg-muted)]">
                    No collections point back to <code className="font-mono">{current.collection}</code>.
                  </div>
                ) : (
                  incoming.map((group) => (
                    <div key={`${group.fromCollection}.${group.byField}`} className="owl-card overflow-hidden">
                      <div className="px-3.5 py-2 bg-[var(--surface-2)] border-b border-[var(--border-subtle)] flex items-center justify-between text-xs font-mono">
                        <span>
                          <strong className="text-[var(--fg)]">{group.fromCollection}</strong>
                          <span className="text-[var(--fg-muted)]">.{group.byField}</span>
                        </span>
                        <div className="flex items-center gap-2">
                          <span className="px-2 py-0.5 rounded-full bg-[#14120f] text-[#f2c230] text-[10.5px] font-bold">
                            {group.total}
                          </span>
                          {group.total > 0 && (
                            <button
                              onClick={() => {
                                onOpenInCollection(group.fromCollection, `.${group.byField} == "${current.id}"`);
                                onClose();
                              }}
                              className="text-[11px] underline text-[var(--fg-muted)] hover:text-[var(--fg)]"
                            >
                              View all
                            </button>
                          )}
                        </div>
                      </div>
                      {group.rows.length === 0 ? (
                        <div className="px-3.5 py-2.5 text-xs text-[var(--fg-muted)] italic">0 linked rows</div>
                      ) : (
                        <div className="divide-y divide-[var(--border-subtle)]">
                          {group.rows.map((r, i) => (
                            <button
                              key={String(r.id || i)}
                              onClick={() => stepInto(group.fromCollection, r)}
                              className="w-full px-3.5 py-2 hover:bg-[#f2c230]/20 text-left flex items-center justify-between gap-2 transition"
                            >
                              <div className="min-w-0">
                                <div className="text-xs font-medium text-[var(--fg)] truncate">{summarizeDoc(r)}</div>
                                <div className="text-[11px] font-mono text-[var(--fg-muted)] truncate">{String(r.id || "")}</div>
                              </div>
                              <ArrowRight className="w-3.5 h-3.5 text-[var(--fg-muted)] shrink-0" />
                            </button>
                          ))}
                        </div>
                      )}
                    </div>
                  ))
                )}
              </div>
            </>
          )}
        </div>
      </aside>
    </div>
  );
}
