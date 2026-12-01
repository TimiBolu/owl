import { MutationCache, QueryCache, QueryClient } from "@tanstack/react-query";
import { toast } from "../lib/toastStore";
import { messageOf } from "./client";

declare module "@tanstack/react-query" {
  interface Register {
    queryMeta: {
      /** Say so in a toast when this query fails: for those with no place of their own on the page. */
      toastOnError?: boolean;
    };
    mutationMeta: {
      /** The caller shows the failure itself; no toast. */
      showsOwnError?: boolean;
    };
  }
}

export function createQueryClient(): QueryClient {
  return new QueryClient({
    queryCache: new QueryCache({
      onError: (error, query) => {
        if (query.meta?.toastOnError) toast(messageOf(error));
      },
    }),
    mutationCache: new MutationCache({
      // A refused change is shown in the server's own words.
      onError: (error, _variables, _context, mutation) => {
        if (!mutation.meta?.showsOwnError) toast(messageOf(error));
      },
    }),
    defaultOptions: {
      queries: {
        // A refusal will be refused again, and a backend that is not
        // running should be reported at once.
        retry: false,
        staleTime: 5_000,
        refetchOnWindowFocus: false,
      },
    },
  });
}
