export type ConnectionColor = "tape" | "crimson" | "forest" | "slate" | "ochre" | "plum";
export type OwlTheme = "paper" | "night";

export interface SavedConnection {
  id: string;
  name: string;
  url: string;
  token?: string;
  color: ConnectionColor;
}

export interface SavedQuery {
  id: string;
  name: string;
  connectionId?: string;
  query: string;
  createdAt: string;
}

export const CONNECTION_COLORS: Record<
  ConnectionColor,
  { label: string; dot: string; stripe: string; pill: string }
> = {
  tape: {
    label: "Local · Tape Gold",
    dot: "bg-[#f2c230]",
    stripe: "border-l-[#f2c230]",
    pill: "bg-[#f2c230] text-[#14120f]",
  },
  crimson: {
    label: "Production · Stamp Red",
    dot: "bg-[#c4432c]",
    stripe: "border-l-[#c4432c]",
    pill: "bg-[#c4432c] text-[#f4eedd]",
  },
  forest: {
    label: "Staging · Pine Ink",
    dot: "bg-[#2f6f4e]",
    stripe: "border-l-[#2f6f4e]",
    pill: "bg-[#2f6f4e] text-[#f4eedd]",
  },
  ochre: {
    label: "Sandbox · Ochre",
    dot: "bg-[#d97706]",
    stripe: "border-l-[#d97706]",
    pill: "bg-[#d97706] text-[#14120f]",
  },
  plum: {
    label: "Analytics · Night Plum",
    dot: "bg-[#6d4c9c]",
    stripe: "border-l-[#6d4c9c]",
    pill: "bg-[#6d4c9c] text-[#f4eedd]",
  },
  slate: {
    label: "Neutral · Charcoal",
    dot: "bg-[#5c5646]",
    stripe: "border-l-[#5c5646]",
    pill: "bg-[#5c5646] text-[#f4eedd]",
  },
};

const CONN_KEY = "owl_explorer.connections.v2";
const QUERY_KEY = "owl_explorer.saved_queries.v2";
const THEME_KEY = "owl_explorer.theme.v2";

const DEFAULT_CONNECTIONS: SavedConnection[] = [
  {
    id: "conn_local_default",
    name: "Local OwlDB",
    url: "http://127.0.0.1:7878",
    color: "tape",
  },
];

export function loadConnections(): SavedConnection[] {
  try {
    const raw = localStorage.getItem(CONN_KEY);
    if (!raw) return DEFAULT_CONNECTIONS;
    const parsed = JSON.parse(raw) as SavedConnection[];
    if (!Array.isArray(parsed) || parsed.length === 0) return DEFAULT_CONNECTIONS;
    // Normalize any legacy color names from v2.0
    return parsed.map((c) => ({
      ...c,
      color: c.color in CONNECTION_COLORS ? c.color : "tape",
    }));
  } catch {
    return DEFAULT_CONNECTIONS;
  }
}

export function saveConnections(conns: SavedConnection[]) {
  localStorage.setItem(CONN_KEY, JSON.stringify(conns));
}

export function loadSavedQueries(): SavedQuery[] {
  try {
    const raw = localStorage.getItem(QUERY_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw) as SavedQuery[];
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

export function saveSavedQueries(queries: SavedQuery[]) {
  localStorage.setItem(QUERY_KEY, JSON.stringify(queries));
}

export function loadTheme(): OwlTheme {
  try {
    const t = localStorage.getItem(THEME_KEY);
    return t === "night" ? "night" : "paper";
  } catch {
    return "paper";
  }
}

export function saveTheme(theme: OwlTheme) {
  localStorage.setItem(THEME_KEY, theme);
}
