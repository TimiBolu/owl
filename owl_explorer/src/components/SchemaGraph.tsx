import { useEffect, useMemo, useRef, useState, type PointerEvent } from "react";
import type { CatalogueCollection } from "../lib/owl";

interface SchemaGraphProps {
  collections: CatalogueCollection[];
  onSelectCollection: (name: string) => void;
}

interface NodePos {
  x: number;
  y: number;
}

export function SchemaGraph({ collections, onSelectCollection }: SchemaGraphProps) {
  const svgRef = useRef<SVGSVGElement>(null);
  const [positions, setPositions] = useState<Record<string, NodePos>>({});
  const [hovered, setHovered] = useState<string | null>(null);
  const [dragging, setDragging] = useState<string | null>(null);
  const dragRef = useRef<{
    name: string;
    startPos: NodePos;
    startPtr: { x: number; y: number };
    moved: boolean;
  } | null>(null);

  // Initialize balanced elliptical layout around center (480, 260)
  useEffect(() => {
    setPositions((prev) => {
      const next: Record<string, NodePos> = {};
      const n = collections.length;
      const cx = 480;
      const cy = 245;
      const rx = n <= 4 ? 240 : 320;
      const ry = n <= 4 ? 130 : 165;

      collections.forEach((col, i) => {
        if (prev[col.name]) {
          next[col.name] = prev[col.name];
        } else {
          const angle = (i / Math.max(1, n)) * Math.PI * 2 - Math.PI / 2;
          next[col.name] = {
            x: Math.round(cx + Math.cos(angle) * rx),
            y: Math.round(cy + Math.sin(angle) * ry),
          };
        }
      });
      return next;
    });
  }, [collections]);

  const edges = useMemo(() => {
    const colSet = new Set(collections.map((c) => c.name));
    const list: { from: string; to: string; field: string }[] = [];
    for (const c of collections) {
      for (const f of c.fields) {
        if (f.refers_to && colSet.has(f.refers_to)) {
          list.push({ from: c.name, to: f.refers_to, field: f.name });
        }
      }
    }
    return list;
  }, [collections]);

  const toSvgCoords = (e: PointerEvent) => {
    const svg = svgRef.current!;
    const pt = new DOMPoint(e.clientX, e.clientY).matrixTransform(svg.getScreenCTM()!.inverse());
    return { x: pt.x, y: pt.y };
  };

  const onNodeDown = (name: string) => (e: PointerEvent<SVGGElement>) => {
    e.currentTarget.setPointerCapture(e.pointerId);
    const ptr = toSvgCoords(e);
    const startPos = positions[name] || { x: 480, y: 245 };
    dragRef.current = { name, startPos, startPtr: ptr, moved: false };
    setDragging(name);
  };

  const onNodeMove = (e: PointerEvent) => {
    const d = dragRef.current;
    if (!d) return;
    const ptr = toSvgCoords(e);
    const dx = ptr.x - d.startPtr.x;
    const dy = ptr.y - d.startPtr.y;
    if (Math.hypot(dx, dy) > 5) d.moved = true;
    setPositions((prev) => ({
      ...prev,
      [d.name]: {
        x: Math.max(95, Math.min(865, d.startPos.x + dx)),
        y: Math.max(42, Math.min(448, d.startPos.y + dy)),
      },
    }));
  };

  const onNodeUp = (name: string) => () => {
    const d = dragRef.current;
    dragRef.current = null;
    setDragging(null);
    if (d && !d.moved) {
      onSelectCollection(name);
    }
  };

  const resetLayout = () => {
    const next: Record<string, NodePos> = {};
    const n = collections.length;
    const cx = 480;
    const cy = 245;
    const rx = n <= 4 ? 240 : 320;
    const ry = n <= 4 ? 130 : 165;
    collections.forEach((col, i) => {
      const angle = (i / Math.max(1, n)) * Math.PI * 2 - Math.PI / 2;
      next[col.name] = {
        x: Math.round(cx + Math.cos(angle) * rx),
        y: Math.round(cy + Math.sin(angle) * ry),
      };
    });
    setPositions(next);
  };

  const hoveredCol = hovered ? collections.find((c) => c.name === hovered) : undefined;

  return (
    <div className="owl-card overflow-hidden flex flex-col">
      <div className="px-4 py-2.5 border-b-2 border-[var(--border)] bg-[var(--surface-2)] flex items-center justify-between text-xs gap-2">
        <div className="flex items-center gap-2 min-w-0">
          <span className="font-mono font-bold uppercase tracking-wider text-[11px] px-2 py-0.5 bg-[#14120f] text-[#f4eedd] rounded shrink-0">
            Schema Graph
          </span>
          <span className="text-[var(--fg-muted)] truncate">
            Drag any collection chip — links follow. Click a node to open its documents.
          </span>
        </div>
        <div className="flex items-center gap-3 shrink-0">
          <span className="font-mono text-[11px] text-[var(--fg-muted)]">
            {collections.length} nodes · {edges.length} ref links
          </span>
          <button
            onClick={resetLayout}
            className="px-2.5 py-0.5 rounded-full border border-[var(--border)] bg-[var(--surface)] hover:bg-[#f2c230] hover:text-[#14120f] font-mono text-[10.5px] font-semibold transition"
          >
            Reset layout
          </button>
        </div>
      </div>

      <div className="relative bg-[var(--bg)]">
        <svg
          ref={svgRef}
          viewBox="0 0 960 490"
          className="w-full h-[460px] select-none touch-none"
        >
          {/* Subtle dot grid */}
          <defs>
            <pattern id="owl-dots" width="24" height="24" patternUnits="userSpaceOnUse">
              <circle cx="2" cy="2" r="1.2" fill="var(--fg-muted)" opacity="0.22" />
            </pattern>
            <marker id="owl-arrow" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="var(--fg)" />
            </marker>
            <marker id="owl-arrow-lit" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">
              <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="#c4432c" />
            </marker>
          </defs>
          <rect width="960" height="490" fill="url(#owl-dots)" />

          {/* Edges */}
          {edges.map((edge, i) => {
            const a = positions[edge.from];
            const b = positions[edge.to];
            if (!a || !b) return null;
            const isLit = hovered === edge.from || hovered === edge.to;
            const mx = (a.x + b.x) / 2;
            const my = (a.y + b.y) / 2 - 14;
            const pathD = `M ${a.x} ${a.y} Q ${mx} ${my} ${b.x} ${b.y}`;
            return (
              <g key={`${edge.from}.${edge.field}.${i}`}>
                <path
                  d={pathD}
                  fill="none"
                  stroke={isLit ? "#c4432c" : "var(--fg)"}
                  strokeWidth={isLit ? 2.6 : 2}
                  strokeDasharray={isLit ? "6 5" : "3 7"}
                  opacity={hovered ? (isLit ? 1 : 0.16) : 0.45}
                  className={isLit ? "owl-edge-active" : ""}
                  markerEnd={isLit ? "url(#owl-arrow-lit)" : "url(#owl-arrow)"}
                />
                {isLit && (
                  <g transform={`translate(${mx} ${my})`}>
                    <rect x={-(edge.field.length * 4 + 10)} y={-10} width={edge.field.length * 8 + 20} height={19} rx={9} fill="#14120f" />
                    <text
                      textAnchor="middle"
                      y={3}
                      fill="#f2c230"
                      style={{ fontFamily: "JetBrains Mono, monospace", fontSize: "10px", fontWeight: 600 }}
                    >
                      .{edge.field}
                    </text>
                  </g>
                )}
              </g>
            );
          })}

          {/* Nodes (Draggable OwlDB pill chips) */}
          {collections.map((col) => {
            const pos = positions[col.name];
            if (!pos) return null;
            const isHeld = dragging === col.name;
            const isHover = hovered === col.name;
            const label = col.name;
            const countText = String(col.rows);
            const w = Math.max(138, label.length * 9 + countText.length * 8 + 46);
            const h = 42;

            return (
              <g
                key={col.name}
                transform={`translate(${pos.x} ${pos.y})`}
                onPointerDown={onNodeDown(col.name)}
                onPointerMove={onNodeMove}
                onPointerUp={onNodeUp(col.name)}
                onPointerCancel={onNodeUp(col.name)}
                onMouseEnter={() => setHovered(col.name)}
                onMouseLeave={() => setHovered((curr) => (curr === col.name ? null : curr))}
                style={{ cursor: isHeld ? "grabbing" : "grab" }}
              >
                {/* Offset ink shadow */}
                <rect x={-w / 2 + 3.5} y={-h / 2 + 4} width={w} height={h} rx={21} fill="var(--shadow-color)" />
                {/* Main pill */}
                <rect
                  x={-w / 2}
                  y={-h / 2}
                  width={w}
                  height={h}
                  rx={21}
                  fill={isHeld || isHover ? "#f2c230" : "var(--surface)"}
                  stroke="var(--border)"
                  strokeWidth="2.5"
                />
                {/* Collection name */}
                <text
                  x={-16}
                  y={4.5}
                  textAnchor="middle"
                  fill={isHeld || isHover ? "#14120f" : "var(--fg)"}
                  style={{ fontFamily: "JetBrains Mono, monospace", fontSize: "12.5px", fontWeight: 700 }}
                >
                  {label}
                </text>
                {/* Row count badge */}
                <rect
                  x={w / 2 - (countText.length * 7 + 20)}
                  y={-11}
                  width={countText.length * 7 + 14}
                  height={22}
                  rx={11}
                  fill="#14120f"
                />
                <text
                  x={w / 2 - (countText.length * 7 + 20) / 2 - 3}
                  y={4}
                  textAnchor="middle"
                  fill="#f2c230"
                  style={{ fontFamily: "JetBrains Mono, monospace", fontSize: "11px", fontWeight: 700 }}
                >
                  {countText}
                </text>
              </g>
            );
          })}
        </svg>

        {/* Live hovered node schema preview slip */}
        {hoveredCol && (
          <div className="pointer-events-none absolute bottom-3 left-3 max-w-sm p-3 rounded-xl bg-[var(--surface)] border-2 border-[var(--border)] shadow-[3px_3px_0_var(--shadow-color)] text-xs">
            <div className="flex items-center justify-between gap-3 mb-1.5">
              <span className="font-mono font-bold text-[var(--fg)]">{hoveredCol.name}</span>
              <span className="font-mono text-[10.5px] px-1.5 py-0.2 rounded-full bg-[#14120f] text-[#f2c230] font-bold">
                {hoveredCol.rows} docs
              </span>
            </div>
            <div className="flex flex-wrap gap-1 font-mono text-[10.5px]">
              {hoveredCol.fields.slice(0, 8).map((f) => (
                <span
                  key={f.name}
                  className={`px-1.5 py-0.5 rounded border ${
                    f.refers_to
                      ? "bg-[#f2c230] text-[#14120f] border-[#14120f] font-bold"
                      : "bg-[var(--bg)] text-[var(--fg-muted)] border-[var(--border-subtle)]"
                  }`}
                >
                  {f.name}: {f.refers_to ? `Ref(${f.refers_to})` : f.type}
                </span>
              ))}
              {hoveredCol.fields.length > 8 && (
                <span className="px-1.5 py-0.5 text-[var(--fg-muted)]">+{hoveredCol.fields.length - 8} more</span>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
