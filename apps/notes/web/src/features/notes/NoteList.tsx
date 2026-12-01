import { useNotes, useUsers } from "../../api/queries";
import type { NoteSummary } from "../../api/types";
import { Button } from "../../components/Button";
import { cx } from "../../components/classes";
import { Checkbox, Select } from "../../components/Field";
import { Failure, Loading } from "../../components/Status";
import { Badge, Muted, Tag } from "../../components/Surface";
import { hasFilters, PAGE_SIZE } from "../../state/appState";
import { useAppState } from "../../state/AppStateContext";

export function NoteList() {
  const { state, actions } = useAppState();
  const notes = useNotes(state.filters, state.offset, PAGE_SIZE);
  return (
    <section aria-label="Notes">
      <Filters />
      {notes.isPending ? (
        <Loading what="Fetching notes" />
      ) : notes.isError ? (
        <Failure error={notes.error} onRetry={() => void notes.refetch()} />
      ) : (
        <>
          <ul className={cx("space-y-2", notes.isPlaceholderData && "opacity-60")} aria-busy={notes.isFetching}>
            {notes.data.rows.map((note) => (
              <li key={note.id}>
                <NoteItem note={note} on={state.note === note.id} onOpen={actions.openNote} />
              </li>
            ))}
          </ul>
          {notes.data.rows.length === 0 && (
            <Muted className="my-3">{notes.data.total > 0 ? "No notes on this page." : "No notes match."}</Muted>
          )}
          <Pager offset={notes.data.offset} shown={notes.data.rows.length} total={notes.data.total} />
        </>
      )}
    </section>
  );
}

function Filters() {
  const { state, actions } = useAppState();
  const users = useUsers();
  const { author, pinned } = state.filters;
  return (
    <div className="mb-2.5 flex flex-wrap items-center gap-2">
      <Button variant="primary" onClick={actions.newNote}>
        New note
      </Button>
      <Select
        aria-label="Written by"
        value={author ?? ""}
        onChange={(event) => {
          actions.filter({ author: event.target.value || null });
        }}
      >
        <option value="">Anyone</option>
        {/* A filter from the address is offered even if the list of people has not arrived. */}
        {author !== null && !users.data?.some((user) => user.id === author) && <option value={author}>{author}</option>}
        {users.data?.map((user) => (
          <option key={user.id} value={user.id}>
            {user.name}
          </option>
        ))}
      </Select>
      <Checkbox
        label="Pinned"
        checked={pinned === true}
        onChange={(event) => {
          actions.filter({ pinned: event.target.checked ? true : null });
        }}
      />
      {hasFilters(state.filters) && <Button onClick={actions.clearFilters}>Clear</Button>}
    </div>
  );
}

function NoteItem({ note, on, onOpen }: { note: NoteSummary; on: boolean; onOpen: (id: string) => void }) {
  const facts = [note.notebook_name, note.author_name, `${note.words} words`];
  if (note.todo > 0) facts.push(`${note.done}/${note.todo} done`);
  if (note.links > 0) facts.push(`${note.links} links`);
  return (
    <button
      type="button"
      aria-current={on ? "true" : undefined}
      className={cx(
        "block w-full rounded-lg border bg-card px-3 py-2 text-left hover:border-accent",
        on ? "border-accent shadow-[inset_3px_0_0_var(--color-accent)]" : "border-line",
      )}
      onClick={() => {
        onOpen(note.id);
      }}
    >
      <strong className="block">
        {note.pinned && (
          <span className="text-accent" title="Pinned">
            <span aria-hidden="true">★ </span>
            <span className="sr-only">Pinned: </span>
          </span>
        )}
        {note.title}
        {note.stale && <Badge warn>stale</Badge>}
      </strong>
      <span className="mt-0.5 mb-1 block text-[13px] text-soft">{note.preview}</span>
      <span className="block text-[13px] text-soft">{facts.join(" · ")}</span>
      {note.tags.length > 0 && (
        <span className="mt-1.5 flex flex-wrap gap-1">
          {note.tags.map((tag) => (
            <Tag key={tag}>{tag}</Tag>
          ))}
        </span>
      )}
    </button>
  );
}

function Pager({ offset, shown, total }: { offset: number; shown: number; total: number }) {
  const { actions } = useAppState();
  const last = Math.min(offset + shown, total);
  return (
    <nav aria-label="Pages of notes" className="mt-2.5 flex items-center gap-2 text-[13px]">
      <Button
        disabled={offset === 0}
        onClick={() => {
          actions.page(-1);
        }}
      >
        Newer
      </Button>
      <span className="flex-1 text-center text-soft" aria-live="polite">
        {total === 0 ? "0 notes" : shown === 0 ? `none of ${total}` : `${offset + 1} to ${last} of ${total}`}
      </span>
      <Button
        disabled={last >= total}
        onClick={() => {
          actions.page(1);
        }}
      >
        Older
      </Button>
    </nav>
  );
}
