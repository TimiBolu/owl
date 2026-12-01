import { useQuery } from "@tanstack/react-query";
import { type ReactNode, useMemo } from "react";
import { recordAnswer } from "../lib/answerStore";
import { ApiContext, type ApiValue } from "./ApiContext";
import { type BackendName, baseUrl } from "./backends";
import { createClient } from "./client";
import { createApi } from "./endpoints";
import { keysFor, seedKey } from "./keys";

interface Props {
  backend: BackendName;
  user: string;
  children: ReactNode;
}

/** The API for the chosen backend and user, and the seeding of that backend. */
export function ApiProvider({ backend, user, children }: Props) {
  const base = baseUrl(backend, window.location);

  const api = useMemo(
    () =>
      createApi(
        createClient({
          base,
          user,
          label: backend,
          onAnswer: (answered) => {
            recordAnswer({ ...answered, backend });
          },
        }),
      ),
    [base, user, backend],
  );

  // Asked once for each backend the page talks to. It is a request that
  // changes nothing when the database already has its rows, so it is safe
  // to hold as a query; everything else waits for it.
  const seed = useQuery({
    queryKey: seedKey(base),
    queryFn: () => api.seed(),
    staleTime: Infinity,
    gcTime: Infinity,
    meta: { toastOnError: true },
  });

  const value = useMemo<ApiValue>(
    () => ({ api, keys: keysFor(base, user), backend, base, user, ready: !seed.isPending }),
    [api, base, user, backend, seed.isPending],
  );
  return <ApiContext value={value}>{children}</ApiContext>;
}
