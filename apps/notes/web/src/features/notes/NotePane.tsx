import { useState } from "react";
import { useDeleteNote, usePin } from "../../api/mutations";
import { useNote } from "../../api/queries";
import type { Note, SimilarNote } from "../../api/types";
import { Button } from "../../components/Button";
import { Failure, Loading } from "../../components/Status";
import { Badge, Card, Heading, Muted } from "../../components/Surface";
import { day, when } from "../../lib/format";
import { useAppState } from "../../state/AppStateContext";
import { NoteChecklist } from "./NoteChecklist";
import { EditNote } from "./NoteForm";
import { Backlinks, LinkGraph, Links, Similar } from "./NoteLinks";
import { NoteTags } from "./NoteTags";

/** The open note: read, or being edited. */
export function NotePane({ id }: { id: string }) {
  const { state, actions } = useAppState();
  const note = useNote(id);

  if (note.isPending) {
    return (
      <Card>
        <Loading what="Fetching the note" />
      </Card>
    );
  }
  if (note.isError) {
    return (
      <Card>
        <Failure error={note.error} onRetry={() => void note.refetch()} />
        <Button className="mt-2.5" onClick={actions.closeNote}>
          Close
        </Button>
      </Card>
    );
  }
  if (state.mode === "edit") return <EditNote note={note.data.row} />;
  return <NoteRead note={note.data.row} similar={note.data.similar} />;
}

function NoteRead({ note, similar }: { note: Note; similar: SimilarNote[] }) {
  // The notebooks above come nearest first; a path reads from the top down.
  const path = [...note.path].reverse().map((step) => step.name).concat(note.notebook_name);
  return (
    <Card>
      <article aria-labelledby="note-title">
        <nav aria-label="Where this note is kept">
          <ol className="flex flex-wrap text-[13px] text-soft">
            {path.map((name, at) => (
              <li key={at}>
                {at > 0 && <span aria-hidden="true"> › </span>}
                {name}
              </li>
            ))}
          </ol>
        </nav>
        <h1 id="note-title" className="my-1 text-2xl leading-tight font-semibold break-words">
          {note.title}
          {note.stale && <Badge warn>stale</Badge>}
        </h1>
        <p className="text-[13px] text-soft">
          {note.author_name} · {note.words} words · written {day(note.created)} · changed {when(note.updated)}
        </p>
        <NoteActions note={note} />
        <div className="my-3 break-words whitespace-pre-wrap">{note.body}</div>

        <Heading className="mt-4">Tags</Heading>
        <NoteTags id={note.id} tags={note.tags} />

        <Heading className="mt-4">Checklist</Heading>
        <NoteChecklist id={note.id} items={note.checklist} />

        <div className="mt-4 grid grid-cols-[repeat(auto-fit,minmax(220px,1fr))] gap-x-6 gap-y-4">
          <Links id={note.id} links={note.links} />
          <Backlinks links={note.backlinks} />
          <Similar similar={similar} hasVector={note.has_vector} />
          <LinkGraph id={note.id} />
        </div>

        <Heading className="mt-4">History</Heading>
        {note.history.length === 0 ? (
          <Muted>Nothing yet.</Muted>
        ) : (
          <ul className="space-y-0.5 text-[13px]">
            {note.history.map((entry, at) => (
              <li key={at}>
                {entry.who} {entry.what}
                <span className="text-soft"> · {when(entry.at)}</span>
              </li>
            ))}
          </ul>
        )}
      </article>
    </Card>
  );
}

function NoteActions({ note }: { note: Note }) {
  const { actions } = useAppState();
  const pin = usePin(note.id);
  const remove = useDeleteNote(actions.closeNote);
  const [asking, setAsking] = useState(false);
  return (
    <div className="mt-2.5 flex flex-wrap items-center gap-2">
      <Button
        aria-pressed={note.pinned}
        disabled={pin.isPending}
        onClick={() => {
          pin.mutate(undefined);
        }}
      >
        {note.pinned ? "Unpin" : "Pin"}
      </Button>
      <Button
        onClick={() => {
          actions.edit(true);
        }}
      >
        Edit
      </Button>
      {asking ? (
        <span className="inline-flex flex-wrap items-center gap-2 text-[13px]">
          Delete this note and its links?
          <Button
            className="border-bad text-bad"
            disabled={remove.isPending}
            onClick={() => {
              remove.mutate(note.id);
            }}
          >
            {remove.isPending ? "Deleting…" : "Yes, delete"}
          </Button>
          <Button
            disabled={remove.isPending}
            onClick={() => {
              setAsking(false);
            }}
          >
            Keep
          </Button>
        </span>
      ) : (
        <Button
          onClick={() => {
            setAsking(true);
          }}
        >
          Delete
        </Button>
      )}
    </div>
  );
}
