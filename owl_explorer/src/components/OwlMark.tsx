import { useEffect, useRef, useState } from "react";

const HOOTS = [
  "still linked.",
  "try ⌘K to jump.",
  "press ⌘J for OQL.",
  "your data is a graph.",
  "hoot.",
];

/** The OwlDB face mark with blinking eyes that glance toward the pointer + playful hoot bubble on click. */
export function OwlMark({ size = 28, interactive = false }: { size?: number; interactive?: boolean }) {
  const svgRef = useRef<SVGSVGElement>(null);
  const [pupil, setPupil] = useState({ x: 0, y: 0 });
  const [hoot, setHoot] = useState<string | null>(null);
  const [hop, setHop] = useState(false);
  const hootIdx = useRef(0);

  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const el = svgRef.current;
      if (!el) return;
      const r = el.getBoundingClientRect();
      const cx = r.left + r.width / 2;
      const cy = r.top + r.height / 2;
      const dx = e.clientX - cx;
      const dy = e.clientY - cy;
      const dist = Math.hypot(dx, dy) || 1;
      const max = 3.2;
      const scale = Math.min(max, dist / 60);
      setPupil({ x: (dx / dist) * scale, y: (dy / dist) * scale });
    };
    window.addEventListener("mousemove", onMove, { passive: true });
    return () => window.removeEventListener("mousemove", onMove);
  }, []);

  const triggerHoot = () => {
    if (!interactive) return;
    const msg = HOOTS[hootIdx.current % HOOTS.length];
    hootIdx.current += 1;
    setHoot(msg);
    setHop(true);
    window.setTimeout(() => setHop(false), 320);
    window.setTimeout(() => setHoot((curr) => (curr === msg ? null : curr)), 2200);
  };

  return (
    <span className="relative inline-flex items-center">
      <svg
        ref={svgRef}
        width={size}
        height={size}
        viewBox="0 0 64 64"
        onClick={triggerHoot}
        className={`shrink-0 transition-transform duration-200 ${interactive ? "cursor-pointer hover:-rotate-6" : ""} ${
          hop ? "-translate-y-1.5 rotate-6 scale-105" : ""
        }`}
        aria-label="OwlDB"
      >
        <rect width="64" height="64" rx="14" fill="#14120f" stroke="#f2c230" strokeWidth="2.5" />
        <g className="owl-eye-blink">
          <circle cx="21" cy="29" r="12.5" fill="#f4eedd" />
          <circle cx="43" cy="29" r="12.5" fill="#f4eedd" />
          <circle cx={21 + pupil.x} cy={29 + pupil.y} r="5.2" fill="#14120f" />
          <circle cx={43 + pupil.x} cy={29 + pupil.y} r="5.2" fill="#14120f" />
        </g>
        <path d="M32 39l-5 7 5 6 5-6z" fill="#f2c230" />
      </svg>

      {hoot && (
        <span className="absolute left-full ml-2.5 top-1/2 -translate-y-1/2 z-50 whitespace-nowrap px-2.5 py-1 rounded-xl bg-[#f4eedd] text-[#14120f] border-2 border-[#14120f] shadow-[2px_2px_0_#14120f] font-mono text-[11px] font-bold">
          {hoot}
        </span>
      )}
    </span>
  );
}

/** OwlDB-style connected path chips (`.path-chip` from owldb.tech). */
export function PathChips({
  items,
}: {
  items: { label: string; onClick?: () => void }[];
}) {
  return (
    <div className="inline-flex items-center flex-wrap font-mono text-xs font-semibold">
      {items.map((item, idx) => {
        const isLast = idx === items.length - 1;
        const cls = isLast
          ? "px-3 py-1 rounded-full border-2 border-[var(--border)] bg-[#f2c230] text-[#14120f] shadow-[2px_2px_0_var(--shadow-color)]"
          : "px-3 py-1 rounded-full border-2 border-[var(--border)] bg-[var(--surface)] text-[var(--fg)] hover:bg-[var(--surface-hover)] transition";
        return (
          <span key={idx} className="inline-flex items-center">
            {idx > 0 && <span className="w-4 h-[2px] bg-[var(--border)] inline-block" />}
            {item.onClick && !isLast ? (
              <button onClick={item.onClick} className={cls}>
                {item.label}
              </button>
            ) : (
              <span className={cls}>{item.label}</span>
            )}
          </span>
        );
      })}
    </div>
  );
}
