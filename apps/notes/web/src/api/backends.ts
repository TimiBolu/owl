/** The four backends. They answer alike; only the language differs. */
export const BACKENDS = [
  { name: "python", port: 8711 },
  { name: "node", port: 8712 },
  { name: "go", port: 8713 },
  { name: "rust", port: 8714 },
] as const;

export type BackendName = (typeof BACKENDS)[number]["name"];

/** The part of `window.location` that decides where the backends are. */
export interface PageLocation {
  protocol: string;
  hostname: string;
  port: string;
}

export function isBackendName(value: unknown): value is BackendName {
  return BACKENDS.some((backend) => backend.name === value);
}

/** The backend that served this page, if one of the four did. */
export function servingBackend(location: PageLocation): BackendName | null {
  return BACKENDS.find((backend) => String(backend.port) === location.port)?.name ?? null;
}

/** The backend to start on: the one serving the page, otherwise python. */
export function defaultBackend(location: PageLocation): BackendName {
  return servingBackend(location) ?? "python";
}

/**
 * The base URL of a backend. A page served by one of the four reaches the
 * others on the same host; a page from anywhere else (the Vite dev server,
 * a file) reaches them on this machine.
 */
export function baseUrl(name: BackendName, location: PageLocation): string {
  const port = BACKENDS.find((backend) => backend.name === name)?.port ?? BACKENDS[0].port;
  return servingBackend(location) === null
    ? `http://127.0.0.1:${port}`
    : `${location.protocol}//${location.hostname}:${port}`;
}
