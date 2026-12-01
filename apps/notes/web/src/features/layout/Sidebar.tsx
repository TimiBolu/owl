import { useAddNotebook, useDeleteNotebook } from "../../api/mutations";
import { useNotebooks, useTags } from "../../api/queries";
import { Button } from "../../components/Button";
import { cx } from "../../components/classes";
import { InlineForm } from "../../components/InlineForm";
import { Failure, Loading } from "../../components/Status";
import { Muted } from "../../components/Surface";
import { type NotebookNode, notebookTree } from "../../lib/tree";
import type { View } from "../../state/appState";
import { useAppState } from "../../state/AppStateContext";

const SHOWN: readonly { view: View; label: string }[] = [
  { view: "notes", label: "Notes" },
  { view: "insights", label: "Insights" },
  { view: "activity", label: "Activity" },
  { view: "console", label: "Console" },
  { view: "benchmarks", label: "Benchmarks" },
];

const PICK = "flex w-full min-w-0 items-baseline justify-between gap-2 rounded-md px-1.5 py-0.5 text-left hover:bg-accent-soft";
const PICKED = "bg-accent-soft font-semibold text-accent";

function SideHeading({ children }: { children: string }) {
  return <h2 className="mt-4 mb-1.5 text-[11px] font-semibold tracking-[0.08em] text-soft uppercase first:mt-0">{children}</h2>;
}

export function Sidebar() {
  return (
    <nav aria-label="Views, notebooks and tags" className="border-b border-line p-3 text-sm md:border-r md:border-b-0">
      <SideHeading>Views</SideHeading>
      <Views />
      <SideHeading>Notebooks</SideHeading>
      <Notebooks />
      <SideHeading>Tags</SideHeading>
      <Tags />
    </nav>
  );
}

function Views() {
  const { state, actions } = useAppState();
  return (
    <ul className="flex flex-wrap gap-x-1 md:block">
      {SHOWN.map(({ view, label }) => (
        <li key={view}>
          <button
            type="button"
            className={cx(PICK, state.view === view && PICKED)}
            aria-current={state.view === view ? "page" : undefined}
            onClick={() => {
              actions.show(view);
            }}
          >
            {label}
          </button>
        </li>
      ))}
    </ul>
  );
}

function Notebooks() {
  const { state } = useAppState();
  const notebooks = useNotebooks();
  const add = useAddNotebook();

  if (notebooks.isPending) return <Loading what="Fetching notebooks" />;
  if (notebooks.isError) return <Failure error={notebooks.error} onRetry={() => void notebooks.refetch()} />;

  const picked = notebooks.data.find((notebook) => notebook.id === state.filters.notebook);
  return (
    <>
      {notebooks.data.length === 0 ? <Muted>None yet.</Muted> : <Branch nodes={notebookTree(notebooks.data)} />}
      <InlineForm
        label={picked ? `Name of a new notebook under ${picked.name}` : "Name of a new notebook"}
        placeholder={picked ? `New, under ${picked.name}` : "New notebook"}
        button="Add"
        pending={add.isPending}
        onSubmit={(name, done) => {
          add.mutate({ name, parent: picked?.id ?? null }, { onSuccess: done });
        }}
      />
    </>
  );
}

function Branch({ nodes }: { nodes: NotebookNode[] }) {
  return (
    <ul>
      {nodes.map((node) => (
        <NotebookRow key={node.notebook.id} node={node} />
      ))}
    </ul>
  );
}

function NotebookRow({ node }: { node: NotebookNode }) {
  const { notebook, children } = node;
  const { state, actions } = useAppState();
  const on = state.filters.notebook === notebook.id;
  // Owl refuses this while notes or notebooks still refer to the notebook;
  // the refusal is toasted in Owl's own words.
  const remove = useDeleteNotebook(() => {
    if (on) actions.filter({ notebook: null });
  });
  const shown = on && state.view === "notes";
  return (
    <li>
      <div className="flex items-center gap-0.5">
        <button
          type="button"
          className={cx(PICK, shown && PICKED)}
          aria-pressed={on}
          title={`${notebook.notes} here, ${notebook.all_notes} with the ${notebook.below} below. Owner: ${notebook.owner}`}
          onClick={() => {
            actions.filter({ notebook: on ? null : notebook.id });
          }}
        >
          <span className="min-w-0 truncate">{notebook.name}</span>
          <small className="text-soft tabular-nums" aria-label={`${notebook.all_notes} notes`}>
            {notebook.all_notes}
          </small>
        </button>
        <Button
          variant="quiet"
          title={`Delete ${notebook.name}`}
          aria-label={`Delete the notebook ${notebook.name}`}
          disabled={remove.isPending}
          onClick={() => {
            remove.mutate(notebook.id);
          }}
        >
          ×
        </Button>
      </div>
      {children.length > 0 && (
        <div className="pl-3.5">
          <Branch nodes={children} />
        </div>
      )}
    </li>
  );
}

function Tags() {
  const { state, actions } = useAppState();
  const tags = useTags();
  if (tags.isPending) return <Loading what="Fetching tags" />;
  if (tags.isError) return <Failure error={tags.error} onRetry={() => void tags.refetch()} />;
  if (tags.data.length === 0) return <Muted>None yet.</Muted>;
  return (
    <ul className="flex flex-wrap gap-1">
      {tags.data.map(({ tag, n }) => {
        const on = state.filters.tag === tag;
        return (
          <li key={tag}>
            <button
              type="button"
              aria-pressed={on}
              className={cx(
                "inline-flex items-center gap-1 rounded-full bg-accent-soft px-2 py-px text-xs text-accent hover:opacity-80",
                on && "ring-2 ring-accent",
              )}
              onClick={() => {
                actions.filter({ tag: on ? null : tag });
              }}
            >
              {tag}
              <span className="text-soft tabular-nums" aria-label={`${n} notes`}>
                {n}
              </span>
            </button>
          </li>
        );
      })}
    </ul>
  );
}
