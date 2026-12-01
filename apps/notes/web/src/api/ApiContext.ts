import { createContext, use } from "react";
import type { BackendName } from "./backends";
import type { Api } from "./endpoints";
import type { keysFor } from "./keys";

export interface ApiValue {
  api: Api;
  keys: ReturnType<typeof keysFor>;
  backend: BackendName;
  base: string;
  user: string;
  /** False until the backend has answered the seeding request, one way or the other. */
  ready: boolean;
}

export const ApiContext = createContext<ApiValue | null>(null);

export function useApi(): ApiValue {
  const value = use(ApiContext);
  if (value === null) throw new Error("useApi is used outside ApiProvider");
  return value;
}
