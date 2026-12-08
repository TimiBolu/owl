import { useState } from "react";
import { Check, ChevronDown, ChevronRight, Copy, CopyPlus, ExternalLink, Filter, GitFork, Pencil, Trash2, X } from "lucide-react";
import { formatHumanDate, type CatalogueCollection, type CatalogueField } from "../lib/owl";

interface DocumentCardProps {
  doc: Record<string, unknown>;
  collection: CatalogueCollection;
  onJumpRef: (targetCollection: string, targetId: string) => void;
  onWalkGraph: (doc: Record<string, unknown>) => void;
  onQuickFilter: (expr: string) => void;
  onUpdate: (id: string, patch: Record<string, unknown>) => Promise<void>;
  onDelete: (id: string) => Promise<void>;
  onClone: (doc: Record<string, unknown>) => void;
}

export function DocumentCard({ doc, collection, onJumpRef, onWalkGraph, onQuickFilter, onUpdate, onDelete, onClone }: DocumentCardProps) {
  const [expanded, setExpanded] = useState(true);
  const [expandedJsonFields, setExpandedJsonFields] = useState<Record<string, boolean>>({});
  const [copied, setCopied] = useState(false);
  const [editing, setEditing] = useState(false);
  const [editDraft, setEditDraft] = useState("");
  const [saving, setSaving] = useState(false);
  const [editError, setEditError] = useState<string | null>(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [deleting, setDeleting] = useState(false);

  const fieldMap = new Map<string, CatalogueField>(collection.fields.map((f) => [f.name, f]));
  const docId = typeof doc.id === "string" ? doc.id : undefined;

  const orderedKeys = (() => {
    const keys = Object.keys(doc);
    const schemaOrder = collection.fields.map((f) => f.name);
    return keys.sort((a, b) => {
      if (a === "id") return -1;
      if (b === "id") return 1;
      const ai = schemaOrder.indexOf(a);
      const bi = schemaOrder.indexOf(b);
      if (ai !== -1 && bi !== -1) return ai - bi;
      if (ai !== -1) return -1;
      if (bi !== -1) return 1;
      return a.localeCompare(b);
    });
  })();

  const handleCopy = () => {
    void navigator.clipboard.writeText(JSON.stringify(doc, null, 2));
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  const startEdit = () => {
    const editable = { ...doc };
    delete editable.id;
    setEditDraft(JSON.stringify(editable, null, 2));
    setEditError(null);
    setEditing(true);
  };

  const handleSave = async () => {
    if (!docId) return;
    setEditError(null);
    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(editDraft) as Record<string, unknown>;
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
        throw new Error("Document must be a JSON object");
      }
    } catch (err) {
      setEditError(err instanceof Error ? err.message : "Invalid JSON");
      return;
    }

    const patch: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (k === "id") continue;
      if (JSON.stringify(doc[k]) !== JSON.stringify(v)) {
        patch[k] = v;
      }
    }
    if (Object.keys(patch).length === 0) {
      setEditing(false);
      return;
    }

    setSaving(true);
    try {
      await onUpdate(docId, patch);
      setEditing(false);
    } catch (err) {
      setEditError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const handleDelete = async () => {
    if (!docId) return;
    setDeleting(true);
    try {
      await onDelete(docId);
    } finally {
      setDeleting(false);
      setConfirmDelete(false);
    }
  };

  const renderValue = (key: string, val: unknown) => {
    const field = fieldMap.get(key);
    const fType = field?.type || "";

    if (val === null || val === undefined) {
      return <span className="text-[var(--fg-muted)] italic">null</span>;
    }

    if (key === "id" && typeof val === "string") {
      return (
        <span style={{ color: "var(--syn-id)" }} className="font-semibold">
          Id(<span className="underline decoration-dotted underline-offset-2">'{val}'</span>)
        </span>
      );
    }

    if (field?.refers_to && typeof val === "string" && val !== "") {
      return (
        <button
          onClick={() => onJumpRef(field.refers_to!, val)}
          title={`Jump to ${field.refers_to} where .id == "${val}"`}
          className="inline-flex items-center gap-1 px-2 py-0.2 rounded-full border border-[var(--border)] bg-[#f2c230]/35 hover:bg-[#f2c230] text-[#14120f] dark:text-[var(--fg)] hover:text-[#14120f] text-[11.5px] font-semibold transition"
        >
          <span>{field.refers_to}</span>
          <span className="opacity-50">→</span>
          <span>{val}</span>
          <ExternalLink className="w-3 h-3 opacity-75" />
        </button>
      );
    }

    if ((fType === "DateTime" || fType === "Optional(DateTime)") && typeof val === "string") {
      const human = formatHumanDate(val);
      return (
        <span className="inline-flex flex-wrap items-baseline gap-2">
          <span style={{ color: "var(--syn-date)" }} className="font-medium">
            DateTime('{val}')
          </span>
          {human && (
            <span className="text-[var(--fg-muted)] underline decoration-dotted underline-offset-2 text-[11px]">
              {human}
            </span>
          )}
        </span>
      );
    }

    if (typeof val === "boolean") {
      return (
        <span style={{ color: "var(--syn-bool)" }} className="font-semibold">
          {String(val)}
        </span>
      );
    }

    if (typeof val === "number") {
      return (
        <span style={{ color: "var(--syn-num)" }} className="font-semibold">
          {val}
        </span>
      );
    }

    if (typeof val === "string") {
      const trimmed = val.trim();
      if ((trimmed.startsWith("{") && trimmed.endsWith("}")) || (trimmed.startsWith("[") && trimmed.endsWith("]"))) {
        try {
          const parsed = JSON.parse(trimmed);
          const isObj = typeof parsed === "object" && parsed !== null;
          if (isObj && Object.keys(parsed).length > 0) {
            const isOpen = !!expandedJsonFields[key];
            return (
              <span className="inline-flex flex-col">
                <button
                  onClick={() => setExpandedJsonFields((p) => ({ ...p, [key]: !p[key] }))}
                  className="inline-flex items-center gap-1 text-left font-semibold hover:underline"
                  style={{ color: "var(--syn-str)" }}
                >
                  {isOpen ? <ChevronDown className="w-3 h-3" /> : <ChevronRight className="w-3 h-3" />}
                  <span>
                    JSON ({Array.isArray(parsed) ? `${parsed.length} items` : `${Object.keys(parsed).length} keys`})
                  </span>
                </button>
                {isOpen && (
                  <pre className="mt-1.5 ml-3 p-3 rounded-lg bg-[var(--code-bg)] text-[var(--code-fg)] border border-[var(--border)] text-[11px] overflow-x-auto max-w-2xl">
                    {JSON.stringify(parsed, null, 2)}
                  </pre>
                )}
              </span>
            );
          }
        } catch {
          // regular string
        }
      }
      return (
        <span style={{ color: "var(--syn-str)" }} className="break-all">
          "{val}"
        </span>
      );
    }

    if (Array.isArray(val) || typeof val === "object") {
      return <span className="text-[var(--fg)] break-all">{JSON.stringify(val)}</span>;
    }

    return <span className="text-[var(--fg)]">{String(val)}</span>;
  };

  return (
    <div className="group relative owl-card transition hover:translate-x-[-1px] hover:translate-y-[-1px]">
      {/* Hover action toolbar */}
      <div className="absolute top-2.5 right-3 flex items-center gap-1 opacity-0 group-hover:opacity-100 focus-within:opacity-100 transition">
        {docId && !editing && (
          <button
            onClick={() => onWalkGraph(doc)}
            title="Walk Graph (inspect linked docs)"
            className="inline-flex items-center gap-1 px-2 py-1 rounded-lg bg-[#f2c230] hover:bg-[#14120f] border-2 border-[#14120f] text-[#14120f] hover:text-[#f2c230] text-[11px] font-mono font-bold transition"
          >
            <GitFork className="w-3 h-3" />
            Walk
          </button>
        )}
        {docId && !editing && (
          <button
            onClick={startEdit}
            title="Edit document"
            className="p-1.5 rounded-lg bg-[var(--surface-2)] hover:bg-[#f2c230] border-2 border-[var(--border)] text-[var(--fg)] hover:text-[#14120f] transition"
          >
            <Pencil className="w-3.5 h-3.5" />
          </button>
        )}
        <button
          onClick={handleCopy}
          title="Copy JSON"
          className="p-1.5 rounded-lg bg-[var(--surface-2)] hover:bg-[#f2c230] border-2 border-[var(--border)] text-[var(--fg)] hover:text-[#14120f] transition"
        >
          {copied ? <Check className="w-3.5 h-3.5 text-[#2f6f4e]" /> : <Copy className="w-3.5 h-3.5" />}
        </button>
        <button
          onClick={() => onClone(doc)}
          title="Clone document"
          className="p-1.5 rounded-lg bg-[var(--surface-2)] hover:bg-[#f2c230] border-2 border-[var(--border)] text-[var(--fg)] hover:text-[#14120f] transition"
        >
          <CopyPlus className="w-3.5 h-3.5" />
        </button>
        {docId && (
          <button
            onClick={() => setConfirmDelete(true)}
            title="Delete document"
            className="p-1.5 rounded-lg bg-[var(--surface-2)] hover:bg-[#c4432c] border-2 border-[var(--border)] text-[var(--fg)] hover:text-[#f4eedd] transition"
          >
            <Trash2 className="w-3.5 h-3.5" />
          </button>
        )}
      </div>

      {/* Delete confirmation banner (Stamp Red) */}
      {confirmDelete && (
        <div className="px-4 py-2.5 bg-[#c4432c] text-[#f4eedd] border-b-2 border-[var(--border)] rounded-t-[12px] flex items-center justify-between gap-3 text-xs">
          <span>
            Delete document <code className="font-mono font-bold underline">{docId}</code> permanently?
          </span>
          <div className="flex items-center gap-2">
            <button
              onClick={() => setConfirmDelete(false)}
              className="px-2.5 py-1 rounded-full bg-black/20 hover:bg-black/30 font-semibold"
            >
              Cancel
            </button>
            <button
              onClick={() => void handleDelete()}
              disabled={deleting}
              className="px-3 py-1 rounded-full bg-[#14120f] text-[#f2c230] font-bold disabled:opacity-50"
            >
              {deleting ? "Deleting…" : "Confirm Delete"}
            </button>
          </div>
        </div>
      )}

      <div className="px-4 py-3 font-mono text-[12.5px] leading-[1.7]">
        {editing ? (
          <div className="space-y-2.5 pr-2">
            <div className="flex items-center justify-between text-xs font-sans">
              <span className="font-mono font-bold px-2 py-0.5 rounded bg-[#f2c230] text-[#14120f]">
                Editing {docId}
              </span>
              <button onClick={() => setEditing(false)} className="text-[var(--fg-muted)] hover:text-[var(--fg)]">
                <X className="w-4 h-4" />
              </button>
            </div>
            <textarea
              rows={Math.min(18, Math.max(6, orderedKeys.length + 2))}
              value={editDraft}
              onChange={(e) => setEditDraft(e.target.value)}
              spellCheck={false}
              className="w-full p-3 rounded-xl bg-[var(--code-bg)] border-2 border-[var(--border)] font-mono text-xs text-[var(--code-fg)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
            />
            {editError && <div className="text-xs text-[#c4432c] font-sans font-medium">{editError}</div>}
            <div className="flex justify-end gap-2 font-sans">
              <button onClick={() => setEditing(false)} className="owl-btn px-3 py-1.5 text-xs">
                Cancel
              </button>
              <button onClick={() => void handleSave()} disabled={saving} className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
                {saving ? "Updating…" : "Update Document"}
              </button>
            </div>
          </div>
        ) : (
          <div className="flex items-start gap-2.5">
            <button
              onClick={() => setExpanded((v) => !v)}
              className="mt-1 p-0.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)] hover:bg-[#f2c230] hover:text-[#14120f] shrink-0 transition"
              title={expanded ? "Collapse" : "Expand"}
            >
              {expanded ? <ChevronDown className="w-3 h-3" /> : <ChevronRight className="w-3 h-3" />}
            </button>
            <div className="flex-1 min-w-0 pr-28">
              {!expanded ? (
                <div className="truncate text-[var(--fg-muted)]">
                  <span className="font-semibold text-[var(--fg)]">id: </span>
                  {renderValue("id", doc.id)}
                  <span className="ml-3 opacity-70">({orderedKeys.length} fields)</span>
                </div>
              ) : (
                <div className="space-y-0.5">
                  {orderedKeys.map((key) => {
                    const val = doc[key];
                    const canQuickFilter =
                      key !== "id" &&
                      (typeof val === "boolean" ||
                        typeof val === "number" ||
                        (typeof val === "string" && val.length > 0 && val.length <= 64 && !val.trim().startsWith("{")));
                    const filterLiteral =
                      typeof val === "string" ? `"${val.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"` : String(val);

                    return (
                      <div key={key} className="group/row flex items-baseline gap-2 hover:bg-[#f2c230]/15 rounded px-1.5 -mx-1.5">
                        <span className="text-[var(--fg)] font-semibold shrink-0">{key}:</span>
                        <div className="min-w-0 flex-1 flex items-baseline gap-2">
                          <div className="min-w-0">{renderValue(key, val)}</div>
                          {canQuickFilter && (
                            <button
                              onClick={() => onQuickFilter(`.${key} == ${filterLiteral}`)}
                              title={`Filter by .${key} == ${filterLiteral}`}
                              className="opacity-0 group-hover/row:opacity-100 inline-flex items-center gap-0.5 px-1.5 py-0.2 rounded-full border border-[var(--border)] bg-[var(--surface-2)] hover:bg-[#f2c230] text-[10px] font-mono text-[var(--fg-muted)] hover:text-[#14120f] shrink-0 transition"
                            >
                              <Filter className="w-2.5 h-2.5" />
                              filter
                            </button>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
