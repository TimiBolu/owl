import { useState } from "react";
import { CheckCircle2, Loader2, Trash2, X, XCircle } from "lucide-react";
import { OwlClient } from "../lib/owl";
import { CONNECTION_COLORS, type ConnectionColor, type SavedConnection } from "../lib/storage";

interface ConnectionModalProps {
  initial?: SavedConnection | null;
  onClose: () => void;
  onSave: (conn: SavedConnection) => void;
  onDelete?: (id: string) => void;
}

export function ConnectionModal({ initial, onClose, onSave, onDelete }: ConnectionModalProps) {
  const [name, setName] = useState(initial?.name || "");
  const [url, setUrl] = useState(initial?.url || "http://127.0.0.1:7878");
  const [token, setToken] = useState(initial?.token || "");
  const [color, setColor] = useState<ConnectionColor>(initial?.color || "tape");

  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<{ ok: boolean; text: string } | null>(null);

  const handleTest = async () => {
    if (!url.trim()) return;
    setTesting(true);
    setTestResult(null);
    try {
      const client = new OwlClient(url, token);
      const h = await client.health();
      const cat = await client.catalogue();
      setTestResult({
        ok: true,
        text: `Connected — OwlDB v${h.version} (${cat.collections.length} collections)`,
      });
    } catch (err) {
      setTestResult({
        ok: false,
        text: err instanceof Error ? err.message : String(err),
      });
    } finally {
      setTesting(false);
    }
  };

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    const cleanUrl = url.trim().replace(/\/+$/, "");
    if (!cleanUrl) return;
    onSave({
      id: initial?.id || `conn_${Date.now()}`,
      name: name.trim() || cleanUrl.replace(/^https?:\/\//, ""),
      url: cleanUrl,
      token: token.trim() || undefined,
      color,
    });
  };

  return (
    <div className="fixed inset-0 z-50 bg-black/55 backdrop-blur-[2px] flex items-center justify-center p-4" onClick={onClose}>
      <form
        onSubmit={handleSubmit}
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-lg owl-card overflow-hidden"
      >
        <div className="px-5 py-4 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between">
          <div>
            <h2 className="font-display text-xl uppercase tracking-wide text-[var(--fg)]">
              {initial ? "Edit Connection" : "New OwlDB Connection"}
            </h2>
            <p className="text-xs text-[var(--fg-muted)] mt-0.5">Point Owl Explorer at any local or remote owl-server.</p>
          </div>
          <button type="button" onClick={onClose} className="p-1.5 rounded-full hover:bg-[var(--surface-hover)] text-[var(--fg-muted)]">
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="p-5 space-y-4 text-xs">
          <label className="block space-y-1.5">
            <span className="font-mono font-bold uppercase tracking-wider text-[11px] text-[var(--fg-muted)]">Connection Name</span>
            <input
              autoFocus
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="e.g. Zirro Prod OwlDB"
              className="w-full px-3 py-2 rounded-lg bg-[var(--bg)] border-2 border-[var(--border)] text-sm text-[var(--fg)] placeholder-[var(--fg-muted)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
            />
          </label>

          <label className="block space-y-1.5">
            <span className="font-mono font-bold uppercase tracking-wider text-[11px] text-[var(--fg-muted)]">Server URL</span>
            <input
              required
              value={url}
              onChange={(e) => setUrl(e.target.value)}
              placeholder="http://127.0.0.1:7878"
              className="w-full px-3 py-2 rounded-lg bg-[var(--bg)] border-2 border-[var(--border)] text-sm font-mono text-[var(--fg)] placeholder-[var(--fg-muted)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
            />
          </label>

          <label className="block space-y-1.5">
            <span className="font-mono font-bold uppercase tracking-wider text-[11px] text-[var(--fg-muted)]">
              Bearer Token <span className="font-normal normal-case">(optional — OWL_TOKEN)</span>
            </span>
            <input
              type="password"
              value={token}
              onChange={(e) => setToken(e.target.value)}
              placeholder="Leave blank if server has no token"
              className="w-full px-3 py-2 rounded-lg bg-[var(--bg)] border-2 border-[var(--border)] text-sm font-mono text-[var(--fg)] placeholder-[var(--fg-muted)] focus:outline-none focus:ring-2 focus:ring-[#f2c230]"
            />
          </label>

          <div className="space-y-1.5">
            <span className="font-mono font-bold uppercase tracking-wider text-[11px] text-[var(--fg-muted)]">Environment Tag Color</span>
            <div className="grid grid-cols-3 gap-2">
              {(Object.keys(CONNECTION_COLORS) as ConnectionColor[]).map((c) => {
                const meta = CONNECTION_COLORS[c];
                const active = color === c;
                return (
                  <button
                    key={c}
                    type="button"
                    onClick={() => setColor(c)}
                    className={`flex items-center gap-2 px-2.5 py-2 rounded-lg border-2 text-left transition ${
                      active
                        ? "border-[var(--border)] bg-[#f2c230] text-[#14120f] font-semibold shadow-[2px_2px_0_var(--shadow-color)]"
                        : "border-[var(--border-subtle)] bg-[var(--bg)] text-[var(--fg)] hover:border-[var(--border)]"
                    }`}
                  >
                    <span className={`w-2.5 h-2.5 rounded-full shrink-0 border border-black/30 ${meta.dot}`} />
                    <span className="truncate text-[11px]">{meta.label}</span>
                  </button>
                );
              })}
            </div>
          </div>

          {testResult && (
            <div
              className={`flex items-start gap-2 p-3 rounded-lg border-2 text-xs font-mono ${
                testResult.ok
                  ? "bg-[#2f6f4e]/15 border-[#2f6f4e] text-[var(--fg)]"
                  : "bg-[#c4432c]/15 border-[#c4432c] text-[#c4432c]"
              }`}
            >
              {testResult.ok ? <CheckCircle2 className="w-4 h-4 shrink-0 mt-0.5 text-[#2f6f4e]" /> : <XCircle className="w-4 h-4 shrink-0 mt-0.5" />}
              <span className="break-all">{testResult.text}</span>
            </div>
          )}
        </div>

        <div className="px-5 py-3.5 border-t-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => void handleTest()}
              disabled={testing}
              className="owl-btn px-3.5 py-1.5 text-xs"
            >
              {testing && <Loader2 className="w-3.5 h-3.5 animate-spin" />}
              Test Connection
            </button>
            {initial && onDelete && (
              <button
                type="button"
                onClick={() => onDelete(initial.id)}
                className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-full text-xs font-semibold text-[#c4432c] hover:bg-[#c4432c]/10 transition"
              >
                <Trash2 className="w-3.5 h-3.5" />
                Remove
              </button>
            )}
          </div>

          <div className="flex items-center gap-2">
            <button type="button" onClick={onClose} className="px-3 py-1.5 text-xs font-medium text-[var(--fg-muted)] hover:text-[var(--fg)]">
              Cancel
            </button>
            <button type="submit" className="owl-btn owl-btn-tape px-4 py-1.5 text-xs">
              {initial ? "Save & Reconnect" : "Save & Connect"}
            </button>
          </div>
        </div>
      </form>
    </div>
  );
}
