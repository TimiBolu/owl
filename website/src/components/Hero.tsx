import { useRef, useState } from "react";
import type { CSSProperties, PointerEvent } from "react";
import { Owl, Valley } from "./Depth";

type Say = (text: string, ms?: number) => void;

const START = [
  ["customer", 212, 245], ["order", 130, 407], ["order", 300, 437], ["item", 216, 567],
  ["product", 1401, 233], ["item", 1290, 387], ["review", 1480, 425], ["customer", 1384, 567],
] as const;
const LINKS = [[1, 0], [2, 0], [1, 3], [5, 4], [6, 4], [6, 7]] as const;

/** The chips beside the headline. Each can be dragged, and its links follow. */
function HeroGraph({ say }: { say: Say }) {
  const svg = useRef<SVGSVGElement>(null);
  const [at, setAt] = useState<{ x: number; y: number }[]>(() => START.map(([, x, y]) => ({ x, y })));
  const [held, setHeld] = useState<number | null>(null);
  const drag = useRef<{ i: number; from: { x: number; y: number }; start: DOMPoint } | null>(null);

  const toGraph = (e: PointerEvent) =>
    new DOMPoint(e.clientX, e.clientY).matrixTransform(svg.current!.getScreenCTM()!.inverse());

  const down = (i: number) => (e: PointerEvent<SVGGElement>) => {
    e.currentTarget.setPointerCapture(e.pointerId);
    drag.current = { i, from: at[i], start: toGraph(e) };
    setHeld(i);
  };
  const move = (e: PointerEvent) => {
    const d = drag.current;
    if (!d) return;
    const p = toGraph(e);
    setAt((all) => all.map((n, i) => (i === d.i ? { x: d.from.x + p.x - d.start.x, y: d.from.y + p.y - d.start.y } : n)));
  };
  const drop = () => {
    const d = drag.current;
    if (!d) return;
    if (Math.hypot(at[d.i].x - d.from.x, at[d.i].y - d.from.y) > 60) say("still linked.");
    drag.current = null;
    setHeld(null);
  };

  return (
    <svg ref={svg} className="hero-graph" viewBox="0 0 1600 900" preserveAspectRatio="xMidYMid meet" aria-hidden="true">
      <g className="links">
        {LINKS.map(([a, b], i) => (
          <line key={i} x1={at[a].x} y1={at[a].y} x2={at[b].x} y2={at[b].y} />
        ))}
        {/* A light walks each reference, from the record that holds it to the one it names. */}
        {LINKS.map(([a, b], i) => (
          <line
            key={`light ${i}`}
            className="light"
            pathLength={1}
            style={{ "--d": `${i * 0.7}s` } as CSSProperties}
            x1={at[a].x}
            y1={at[a].y}
            x2={at[b].x}
            y2={at[b].y}
          />
        ))}
      </g>
      {START.map(([label], i) => {
        const w = label.length * 10 + 44;
        return (
          <g
            key={i}
            className={held === i ? "n held" : "n"}
            transform={`translate(${at[i].x} ${at[i].y})`}
            onPointerDown={down(i)}
            onPointerMove={move}
            onPointerUp={drop}
            onPointerCancel={drop}
          >
            <g className="bob" style={{ "--d": `${-i * 0.9}s` } as CSSProperties}>
              <rect x={-w / 2} y={-19} width={w} height={38} rx={19} />
              <text y={6}>{label}</text>
            </g>
          </g>
        );
      })}
    </svg>
  );
}

export function Hero({ line, say, hoot }: { line: string | null; say: Say; hoot: () => void }) {
  // Keep the last words in the bubble while it shrinks away.
  const last = useRef("");
  if (line) last.current = line;
  return (
    <section className="hero home">
      <Valley />
      <HeroGraph say={say} />
      <h1 className="cut">
        <span className="cut-line l1">Your data is</span>
        <span className="cut-line l2">already a graph.</span>
        <span className="cut-line l3">Query it that way.</span>
      </h1>
      <p className="lede">
        Owl is a database for objects that point at each other.
        <br className="wide" /> You follow the references. You never write a join.
      </p>
      <div className="path-chip" aria-label="orders dot customer dot name">
        <span>orders</span>
        <i>.</i>
        <span>customer</span>
        <i>.</i>
        <span>name</span>
      </div>
      <div className="cta">
        <a className="btn solid" href="#language">
          See the language
        </a>
        <a className="btn" href="#start">
          Run it
        </a>
      </div>
      <div className="perch">
        <div className={line ? "bubble on" : "bubble"} role="status">
          {last.current}
        </div>
        <p className="hint">
          <kbd>H</kbd> to hoot
        </p>
        <Owl hoot={hoot} />
      </div>
    </section>
  );
}
