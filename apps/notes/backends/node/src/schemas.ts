// The request bodies, as Fastify validates them and TypeScript sees them.
//
// Every field is optional and may be null here: a field that is absent or
// blank is refused by the route itself, in the words every backend uses.
// What these schemas refuse is a field of the wrong kind.

import { Type, type Static } from "@fastify/type-provider-typebox";

const Text = Type.Optional(Type.Union([Type.String(), Type.Null()]));
const Texts = Type.Optional(Type.Union([Type.Array(Type.String()), Type.Null()]));

export const NotebookBody = Type.Object({ name: Text, parent: Text });

export const NewNoteBody = Type.Object({ title: Text, body: Text, notebook: Text, tags: Texts, checklist: Texts });

export const NoteChangesBody = Type.Object({ title: Text, body: Text, notebook: Text });

export const TagBody = Type.Object({ add: Text, remove: Text });

export const ChecklistBody = Type.Object({
  add: Text,
  /** The place of the item, counted from one. */
  toggle: Type.Optional(Type.Union([Type.Number(), Type.String(), Type.Null()])),
});

export const LinkBody = Type.Object({ source: Text, target: Text, kind: Text });

export const ConsoleBody = Type.Object({ query: Text });

export const IdParams = Type.Object({ id: Type.String() });

export type NewNote = Static<typeof NewNoteBody>;
