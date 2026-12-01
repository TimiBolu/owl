import { type SyntheticEvent, useState } from "react";
import { useAddNote, useChangeNote } from "../../api/mutations";
import { useNotebooks } from "../../api/queries";
import type { Note } from "../../api/types";
import { Button } from "../../components/Button";
import { Field, Select, TextArea, TextInput } from "../../components/Field";
import { Failure } from "../../components/Status";
import { Card } from "../../components/Surface";
import { commaList, lines } from "../../lib/format";
import { useAppState } from "../../state/AppStateContext";

interface Written {
  title: string;
  body: string;
  notebook: string;
  /** Asked for only when the note is new. */
  tags: string;
  checklist: string;
}

interface FormProps {
  heading: string;
  start: Pick<Written, "title" | "body" | "notebook">;
  isNew: boolean;
  save: string;
  pending: boolean;
  onSave: (written: Written) => void;
  onCancel: () => void;
}

function NoteForm({ heading, start, isNew, save, pending, onSave, onCancel }: FormProps) {
  const notebooks = useNotebooks();
  const [title, setTitle] = useState(start.title);
  const [body, setBody] = useState(start.body);
  const [picked, setPicked] = useState(start.notebook);
  const [tags, setTags] = useState("");
  const [checklist, setChecklist] = useState("");

  // Until one is picked, the first notebook is the one the select shows.
  const notebook = picked || (notebooks.data?.[0]?.id ?? "");

  const submit = (event: SyntheticEvent) => {
    event.preventDefault();
    if (!pending) onSave({ title, body, notebook, tags, checklist });
  };

  return (
    <Card>
      <form onSubmit={submit} aria-label={heading}>
        <h2 className="mb-3 text-lg font-semibold">{heading}</h2>
        <Field label="Title">
          <TextInput
            className="w-full"
            required
            value={title}
            onChange={(event) => {
              setTitle(event.target.value);
            }}
          />
        </Field>
        <Field label="Notebook">
          <Select
            className="w-full"
            required
            value={notebook}
            onChange={(event) => {
              setPicked(event.target.value);
            }}
          >
            {notebooks.isPending && <option value={notebook}>Fetching notebooks…</option>}
            {notebooks.data?.map((each) => (
              <option key={each.id} value={each.id}>
                {each.name}
              </option>
            ))}
          </Select>
        </Field>
        {notebooks.isError && <Failure className="mb-3" error={notebooks.error} onRetry={() => void notebooks.refetch()} />}
        <Field label="Body">
          <TextArea
            rows={9}
            value={body}
            onChange={(event) => {
              setBody(event.target.value);
            }}
          />
        </Field>
        {isNew && (
          <>
            <Field label="Tags, with commas between">
              <TextInput
                className="w-full"
                value={tags}
                onChange={(event) => {
                  setTags(event.target.value);
                }}
              />
            </Field>
            <Field label="Checklist, one item to a line">
              <TextArea
                rows={3}
                value={checklist}
                onChange={(event) => {
                  setChecklist(event.target.value);
                }}
              />
            </Field>
          </>
        )}
        <div className="flex flex-wrap gap-2">
          <Button type="submit" variant="primary" disabled={pending}>
            {pending ? "Saving…" : save}
          </Button>
          <Button onClick={onCancel}>Cancel</Button>
        </div>
      </form>
    </Card>
  );
}

export function NewNote() {
  const { state, actions } = useAppState();
  const add = useAddNote();
  return (
    <NoteForm
      heading="New note"
      isNew
      save="Add the note"
      start={{ title: "", body: "", notebook: state.filters.notebook ?? "" }}
      pending={add.isPending}
      onCancel={actions.closeNote}
      onSave={(written) => {
        add.mutate(
          {
            title: written.title,
            body: written.body,
            notebook: written.notebook,
            tags: commaList(written.tags),
            checklist: lines(written.checklist),
          },
          {
            onSuccess: (saved) => {
              actions.openNote(saved.row.id);
            },
          },
        );
      }}
    />
  );
}

export function EditNote({ note }: { note: Note }) {
  const { actions } = useAppState();
  const change = useChangeNote(note.id);
  const done = () => {
    actions.edit(false);
  };
  return (
    <NoteForm
      heading="Edit the note"
      isNew={false}
      save="Save"
      start={{ title: note.title, body: note.body, notebook: note.notebook }}
      pending={change.isPending}
      onCancel={done}
      onSave={(written) => {
        change.mutate({ title: written.title, body: written.body, notebook: written.notebook }, { onSuccess: done });
      }}
    />
  );
}
