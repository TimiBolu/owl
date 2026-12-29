import { useEffect, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { paintValley } from "../lib/valley";

// What gives the site its depth, on every page: the painted valley, the owl, the sculptures and
// the way paper leans to the cursor. How it looks is in depth.css.

/** The painted valley behind a page's opening, moving with the cursor and the scroll. */
export function Valley() {
  const image = useRef<HTMLImageElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const [alive, setAlive] = useState(false);
  useEffect(() => {
    if (matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    let stop: (() => void) | undefined;
    let gone = false;
    image.current!
      .decode()
      .then(() => {
        if (gone) return;
        stop = paintValley(canvas.current!, image.current!);
        setAlive(true);
      })
      .catch(() => {}); // The picture itself is still there.
    return () => {
      gone = true;
      stop?.();
    };
  }, []);
  return (
    <div className={alive ? "valley alive" : "valley"} aria-hidden="true">
      <img ref={image} src="/art/valley.webp" alt="" width={1536} height={864} fetchPriority="high" />
      <canvas ref={canvas} />
      {Array.from({ length: 16 }, (_, i) => (
        <i key={i} style={{ left: `${(i * 37 + 9) % 100}%`, bottom: `${(i * 23) % 46}%`, "--d": `${-i * 1.7}s`, "--s": `${3 + (i % 4)}px` } as CSSProperties} />
      ))}
    </div>
  );
}

// The eyes in the painting are blank; the pupils and lids are laid over them, so they can move.
const EYES = [617, 902];

export function Owl({ hoot }: { hoot?: () => void }) {
  return (
    <svg className="owl painted" id="owl" viewBox="0 0 1536 1024" role="img" aria-label="An owl whose eyes follow your cursor">
      <g className="bird" onClick={hoot}>
        <image href="/art/owl.webp" width="1536" height="1024" />
        {EYES.map((x) => (
          <g key={x}>
            <circle className="blank" cx={x} cy="313" r="113" />
            {/* Drawn at a quarter size and scaled up, so a pupil goes as far as the home page's does. */}
            <g transform={`translate(${x} 313) scale(4.2)`}>
              <circle r="27" fill="none" />
              <g className="pupil">
                <circle r="12" />
                <circle className="glint" cx="-4" cy="-4.4" r="3.1" />
              </g>
            </g>
            <path className="lid" d={`M${x - 116} 313 a116 116 0 0 1 232 0 a116 116 0 0 1 -232 0Z`} />
          </g>
        ))}
      </g>
    </svg>
  );
}

/** The page ends where it began. The sun is up, so the owl is asleep. */
export function Morning() {
  return (
    <div className="morning" aria-hidden="true">
      <img src="/art/valley.webp" alt="" loading="lazy" width={1536} height={864} />
      <svg className="sleeper" viewBox="0 0 1536 1024">
        <image href="/art/owl.webp" width="1536" height="1024" />
        {EYES.map((x) => (
          <g key={x}>
            <circle className="shut" cx={x} cy="313" r="115" />
            <path className="lash" d={`M${x - 78} 330 q78 62 156 0`} />
          </g>
        ))}
      </svg>
      <p>
        <span>z</span>
        <span>z</span>
        <span>z</span>
      </p>
    </div>
  );
}

/** A paper sculpture standing at the edge of a page's opening. */
export function Sculpture({ of }: { of: "book" | "machine" | "scale" | "lantern" }) {
  return <img className="hero-art" src={`/art/${of}.webp`} alt="" aria-hidden="true" />;
}

/** Layers of the hero slide apart as the cursor moves, and a card leans towards it and catches its light. */
export function useDepth() {
  useEffect(() => {
    if (!matchMedia("(hover: hover) and (pointer: fine) and (prefers-reduced-motion: no-preference)").matches) return;
    let leaning: HTMLElement | null = null;
    const move = (e: globalThis.PointerEvent) => {
      const hero = document.querySelector<HTMLElement>(".home");
      if (hero && scrollY < innerHeight) {
        hero.style.setProperty("--px", ((e.clientX / innerWidth) * 2 - 1).toFixed(3));
        hero.style.setProperty("--py", ((e.clientY / innerHeight) * 2 - 1).toFixed(3));
      }
      const over = e.target as Element;
      // Where someone is writing or reading their own rows, the paper keeps still.
      const card = over.closest?.(".bench, .learn-grid")
        ? null
        : (over.closest?.<HTMLElement>(".code-card, .tour-visual, .slip, .card, .join-card") ?? null);
      if (leaning && leaning !== card) leaning.style.removeProperty("rotate");
      leaning = card;
      if (!card) return;
      const box = card.getBoundingClientRect();
      const x = (e.clientX - box.left) / box.width;
      const y = (e.clientY - box.top) / box.height;
      const lean = Math.hypot(x - 0.5, y - 0.5) * 9;
      card.style.rotate = `${(0.5 - y).toFixed(3)} ${(x - 0.5).toFixed(3)} 0 ${lean.toFixed(2)}deg`;
      card.style.setProperty("--mx", `${(x * 100).toFixed(1)}%`);
      card.style.setProperty("--my", `${(y * 100).toFixed(1)}%`);
    };
    addEventListener("pointermove", move, { passive: true });
    return () => removeEventListener("pointermove", move);
  }, []);
}
