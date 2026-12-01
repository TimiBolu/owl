import { type SyntheticEvent, useState } from "react";
import { useAddLink, useDeleteLink } from "../../api/mutations";
import { useAllNotes, useGraph } from "../../api/queries";
import type { NoteLink as LinkRow, SimilarNote } from "../../api/types";
import { Button } from "../../components/Button";
import { Select, TextInput } from "../../components/Field";
import { NoteLink } from "../../components/NoteLink";
import { Failure, Loading } from "../../components/Status";
import { Heading, Muted } from "../../components/Surface";
import { MAX_DEPTH } from "../../state/appState";
import { useAppState } from "../../state/AppStateContext";

/** The links out of a note, with a way to remove one and to add one. */
export function Links({ id, links }: { id: string; links: LinkRow[] }) {
  const remove = useDeleteLink();
  return (
    <section>
      <Heading>Links to</Heading>
      {links.length === 0 ? (
        <Muted>None.</Muted>
      ) : (
        <ul className="space-y-0.5">
          {links.map((link) => (
            <li key={link.id}>
              <span className="text-soft">{link.kind} </span>
              <NoteLink id={link.note} title={link.title} />
              <Button
                variant="quiet"
                aria-label={`Remove the link to ${link.title}`}
                disabled={remove.isPending}
                onClick={() => {
                  remove.mutate(link.id);
                }}
              >
                ×
              </Button>
            </li>
          ))}
        </ul>
      )}
      <AddLink source={id} />
    </section>
  );
}

function AddLink({ source }: { source: string }) {
  const notes = useAllNotes();
  const add = useAddLink();
  const [kind, setKind] = useState("");
  const [picked, setPicked] = useState("");

  const others = notes.data?.rows.filter((note) => note.id !== source) ?? [];
  // Until one is picked, the first note is the one the select shows.
  const target = others.some((note) => note.id === picked) ? picked : (others[0]?.id ?? "");

  const submit = (event: SyntheticEvent) => {
    event.preventDefault();
    if (target === "" || add.isPending) return;
    // An empty kind is left to the backend, which calls it "see also".
    add.mutate(
      { source, target, kind: kind.trim() },
      {
        onSuccess: () => {
          setKind("");
        },
      },
    );
  };

  if (notes.isError) return <Failure className="mt-1.5" error={notes.error} onRetry={() => void notes.refetch()} />;
  return (
    <form className="mt-1.5 flex flex-wrap gap-1.5" onSubmit={submit}>
      <TextInput
        className="w-[6.5em] flex-none"
        aria-label="Kind of link"
        placeholder="see also"
        value={kind}
        onChange={(event) => {
          setKind(event.target.value);
        }}
      />
      <Select
        className="flex-[1_1_6em]"
        aria-label="Note to link to"
        value={target}
        disabled={others.length === 0}
        onChange={(event) => {
          setPicked(event.target.value);
        }}
      >
        {notes.isPending && <option value="">Fetching notes…</option>}
        {others.map((note) => (
          <option key={note.id} value={note.id}>
            {note.title}
          </option>
        ))}
      </Select>
      <Button type="submit" disabled={target === "" || add.isPending}>
        Link
      </Button>
    </form>
  );
}

export function Backlinks({ links }: { links: LinkRow[] }) {
  return (
    <section>
      <Heading>Linked from</Heading>
      {links.length === 0 ? (
        <Muted>None.</Muted>
      ) : (
        <ul className="space-y-0.5">
          {links.map((link) => (
            <li key={link.id}>
              <NoteLink id={link.note} title={link.title} />
              <span className="text-soft"> {link.kind}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

/** The nearest notes by their vectors, with how near each is. */
export function Similar({ similar, hasVector }: { similar: SimilarNote[]; hasVector: boolean }) {
  return (
    <section>
      <Heading>Notes like this one</Heading>
      {similar.length === 0 ? (
        <Muted>{hasVector ? "None." : "This note has no words to compare."}</Muted>
      ) : (
        <ul className="space-y-0.5">
          {similar.map((note) => (
            <li key={note.id}>
              <NoteLink id={note.id} title={note.title} />
              <span className="text-[13px] text-soft">
                {" "}
                <span className="tabular-nums" title="Cosine similarity">
                  {note.score}
                </span>{" "}
                · {note.notebook}
              </span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

const DEPTHS = Array.from({ length: MAX_DEPTH }, (_, at) => at + 1);

/** Every note reached by following links out of this one, to a chosen depth. */
export function LinkGraph({ id }: { id: string }) {
  const { state, actions } = useAppState();
  const graph = useGraph(id, state.depth);
  const reached = graph.data?.filter((node) => node.id !== id) ?? [];
  return (
    <section>
      <div className="mb-1.5 flex flex-wrap items-center gap-2">
        <Heading className="mb-0">Reached by following links</Heading>
        <Select
          className="py-0 text-xs"
          aria-label="How far to follow links"
          value={state.depth}
          onChange={(event) => {
            actions.followTo(Number(event.target.value));
          }}
        >
          {DEPTHS.map((depth) => (
            <option key={depth} value={depth}>
              {depth} deep
            </option>
          ))}
        </Select>
      </div>
      {graph.isPending ? (
        <Loading what="Following links" />
      ) : graph.isError ? (
        <Failure error={graph.error} onRetry={() => void graph.refetch()} />
      ) : reached.length === 0 ? (
        <Muted>Nothing.</Muted>
      ) : (
        <ul className="space-y-0.5" aria-busy={graph.isFetching}>
          {reached.map((node) => (
            <li key={node.id} style={{ paddingLeft: `${(node.depth - 1) * 14}px` }}>
              <NoteLink id={node.id} title={node.title} />
              <span className="text-[13px] text-soft"> step {node.depth}</span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
