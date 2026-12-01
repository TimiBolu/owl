import { useNotebooks, useSearch } from "../../api/queries";
import type { SearchHit } from "../../api/types";
import { cx } from "../../components/classes";
import { Checkbox } from "../../components/Field";
import { Failure, Loading } from "../../components/Status";
import { Badge, Heading, Muted } from "../../components/Surface";
import { useAppState } from "../../state/AppStateContext";

const HITS = 6;

/** One search, answered two ways: by meaning (vectors) and by the words themselves. */
export function SearchView() {
  const { state, actions } = useAppState();
  const notebooks = useNotebooks();
  const picked = notebooks.data?.find((notebook) => notebook.id === state.filters.notebook);
  const inside = state.within && state.filters.notebook !== null ? state.filters.notebook : null;
  const found = useSearch(state.q, HITS, inside);

  return (
    <section aria-label="Search results">
      <div className="mb-2.5 flex flex-wrap items-center gap-x-4 gap-y-2">
        <h1 className="font-semibold">Search: {state.q}</h1>
        {picked && (
          <Checkbox
            label={`Only in ${picked.name} and below`}
            checked={state.within}
            onChange={(event) => {
              actions.searchWithin(event.target.checked);
            }}
          />
        )}
      </div>
      {found.isPending ? (
        <Loading what="Searching" />
      ) : found.isError ? (
        <Failure error={found.error} onRetry={() => void found.refetch()} />
      ) : (
        <div
          className={cx("grid grid-cols-1 gap-4 sm:grid-cols-2", found.isPlaceholderData && "opacity-60")}
          aria-busy={found.isFetching}
        >
          <Hits title="Nearest by meaning" hits={found.data.meaning} scored />
          <Hits title="Has the words" hits={found.data.words} scored={false} />
        </div>
      )}
    </section>
  );
}

function Hits({ title, hits, scored }: { title: string; hits: SearchHit[]; scored: boolean }) {
  const { actions } = useAppState();
  return (
    <section className="min-w-0">
      <Heading>{title}</Heading>
      {hits.length === 0 ? (
        <Muted>Nothing.</Muted>
      ) : (
        <ul className="space-y-2">
          {hits.map((hit) => (
            <li key={hit.id}>
              <button
                type="button"
                className="block w-full rounded-lg border border-line bg-card px-3 py-2 text-left hover:border-accent"
                onClick={() => {
                  actions.openNote(hit.id);
                }}
              >
                <strong className="block">
                  {hit.title}
                  {scored && hit.score !== undefined && <Badge>{hit.score}</Badge>}
                </strong>
                <span className="mt-0.5 mb-1 block text-[13px] text-soft">{hit.preview}</span>
                <span className="block text-[13px] text-soft">
                  {hit.notebook} · {hit.author}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
