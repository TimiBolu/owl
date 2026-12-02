import type { FastifyPluginAsyncTypebox } from "@fastify/type-provider-typebox";
import { OwlNoRowError } from "owl-client";

import { noteVector } from "../embedding.js";
import { found, invalid } from "../errors.js";
import { newId } from "../ids.js";
import {
  checklistAdd,
  checklistToggle,
  noteDelete,
  noteEmbedding,
  noteGet,
  noteGraph,
  noteInsert,
  notePin,
  noteSimilar,
  noteText,
  noteUpdate,
  notesCount,
  notesList,
  tagAdd,
  tagRemove,
  type NoteGetRow,
} from "../notesdb.js";
import { ChecklistBody, IdParams, NewNoteBody, NoteChangesBody, TagBody } from "../schemas.js";
import type { Store } from "../store.js";
import { countWords, queryValue, textOf, whole } from "../values.js";
import { userOf, type RouteOptions } from "./context.js";

/** A note with all around it, as the `note_get` query gives it. */
function noteRow(store: Store, id: string): Promise<NoteGetRow> {
  return found(noteGet(store.db, { id }), "note", id);
}

/** The notes most like this one, or none if the note is not there. */
async function similarTo(store: Store, id: string): Promise<unknown> {
  try {
    return (await noteSimilar(store.db, { id, k: 4 })).similar ?? [];
  } catch (error) {
    if (error instanceof OwlNoRowError) return [];
    throw error;
  }
}

function listFilters(query: unknown): { notebook: string | null; tag: string | null; author: string | null; pinned: boolean | null } {
  const pinned = queryValue(query, "pinned");
  return {
    notebook: queryValue(query, "notebook") || null,
    tag: queryValue(query, "tag") || null,
    author: queryValue(query, "author") || null,
    pinned: pinned === undefined || pinned === "" ? null : pinned === "true",
  };
}

export const noteRoutes: FastifyPluginAsyncTypebox<RouteOptions> = async (app, { store }) => {
  const byId = { params: IdParams };

  app.get("/notes", async (request) => {
    const filters = listFilters(request.query);
    const offset = whole(queryValue(request.query, "offset"), 0, 0, 100000);
    const limit = whole(queryValue(request.query, "limit"), 20, 1, 100);
    const rows = await notesList(store.db, { ...filters, offset, limit });
    const counted = await notesCount(store.db, filters);
    return { rows, total: counted.count ?? 0, offset, limit };
  });

  app.post("/notes", { schema: { body: NewNoteBody } }, async (request, reply) => {
    const title = textOf(request.body.title);
    const body = textOf(request.body.body);
    const notebook = textOf(request.body.notebook);
    if (!title) throw invalid("a note needs a title");
    if (!notebook) throw invalid("a note needs a notebook");
    const tags = (request.body.tags ?? []).map(textOf).filter(Boolean);
    const checklist = (request.body.checklist ?? [])
      .map(textOf)
      .filter(Boolean)
      .map((text) => ({ text, done: false }));
    const author = userOf(request);
    const id = newId("n");
    await store.db.transaction(async (tx) => {
      await noteInsert(tx, {
        id,
        title,
        body,
        notebook,
        author,
        tags,
        words: countWords(body),
        checklist,
        embedding: noteVector(title, body, tags),
      });
      await store.record(tx, author, "created", id);
    });
    return reply.code(201).send({ row: await noteRow(store, id) });
  });

  app.get("/notes/:id", { schema: byId }, async (request) => {
    const { id } = request.params;
    const row = await noteRow(store, id);
    // A note with no words to speak of has no vector, and nothing is like
    // it. Asking Owl for the nearest to no vector is a type error.
    const similar = row.has_vector ? await similarTo(store, id) : [];
    return { row, similar };
  });

  app.put("/notes/:id", { schema: { ...byId, body: NoteChangesBody } }, async (request) => {
    const { id } = request.params;
    const { title, body, notebook } = request.body;
    const given = (value: string | null | undefined): value is string => value !== undefined && value !== null;
    if (given(title) && !textOf(title)) throw invalid("a note needs a title");
    await store.db.transaction(async (tx) => {
      const now = await found(noteText(tx, { id }), "note", id);
      const newTitle = given(title) ? textOf(title) : now.title;
      const newBody = given(body) ? textOf(body) : now.body;
      await noteUpdate(tx, {
        id,
        title: newTitle,
        body: newBody,
        notebook: notebook || null,
        words: countWords(newBody),
        embedding: noteVector(newTitle, newBody, now.tags),
      });
      await store.record(tx, userOf(request), "edited", id);
    });
    return { row: await noteRow(store, id) };
  });

  app.delete("/notes/:id", { schema: byId }, async (request) => {
    const { id } = request.params;
    await store.db.transaction(async (tx) => {
      const deleted = await found(noteDelete(tx, { id }), "note", id);
      // The note is gone, so the activity row names it and points at nothing.
      await store.record(tx, userOf(request), `deleted ${deleted.title}`, null);
    });
    return { deleted: id };
  });

  app.post("/notes/:id/pin", { schema: byId }, async (request) => {
    const { id } = request.params;
    const row = await store.db.transaction(async (tx) => {
      const pinned = await found(notePin(tx, { id }), "note", id);
      await store.record(tx, userOf(request), pinned.pinned ? "pinned" : "unpinned", id);
      return pinned;
    });
    return { row };
  });

  app.post("/notes/:id/tags", { schema: { ...byId, body: TagBody } }, async (request) => {
    const { id } = request.params;
    const add = textOf(request.body.add);
    const remove = textOf(request.body.remove);
    if (Boolean(add) === Boolean(remove)) throw invalid("give a tag to add or a tag to remove");
    const row = await store.db.transaction(async (tx) => {
      const tag = { id, tag: add || remove };
      const changed = await found(add ? tagAdd(tx, tag) : tagRemove(tx, tag), "note", id);
      // The tags are part of what a note is about, so its vector changes too.
      const now = await found(noteText(tx, { id }), "note", id);
      await noteEmbedding(tx, { id, embedding: noteVector(now.title, now.body, now.tags) });
      await store.record(tx, userOf(request), add ? `tagged ${add}` : `untagged ${remove}`, id);
      return changed;
    });
    return { row };
  });

  app.post("/notes/:id/checklist", { schema: { ...byId, body: ChecklistBody } }, async (request) => {
    const { id } = request.params;
    const add = textOf(request.body.add);
    const toggle = request.body.toggle;
    const toggles = toggle !== undefined && toggle !== null;
    if (Boolean(add) === toggles) throw invalid("give an item to add or the place of one to toggle");
    const row = await store.db.transaction(async (tx) => {
      const changed = await found(
        add ? checklistAdd(tx, { id, text: add }) : checklistToggle(tx, { id, place: whole(toggle, 0, 1, 10000) }),
        "note",
        id,
      );
      await store.record(tx, userOf(request), add ? "added an item" : "ticked an item", id);
      return changed;
    });
    return { row };
  });

  app.get("/notes/:id/graph", { schema: byId }, async (request) => {
    const { id } = request.params;
    await noteRow(store, id);
    const depth = whole(queryValue(request.query, "depth"), 3, 1, 10);
    return { rows: await noteGraph(store.db, { id, depth }) };
  });
};
