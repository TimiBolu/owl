package api

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"net/http"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/embedding"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// noteText is the part of a note its vector is made from.
type noteText struct {
	Title string   `json:"title"`
	Body  string   `json:"body"`
	Tags  []string `json:"tags"`
}

// readRow picks out of a row the fields a handler needs to look at. The
// row itself is passed on to the client untouched.
func readRow[T any](row json.RawMessage) (T, error) {
	var fields T
	err := json.Unmarshal(row, &fields)
	return fields, err
}

// noSuchNote turns "the query gave no row" into the 404 for a note that is
// not there. Any other error, and none, is passed through.
func noSuchNote(err error, id string) error {
	if errors.Is(err, owl.ErrNoRow) {
		return apierror.NoSuch("note", id)
	}
	return err
}

// written is for a change whose row is not looked at: whether it gave one
// does not matter, only whether Owl refused it.
func written(err error) error {
	if errors.Is(err, owl.ErrNoRow) {
		return nil
	}
	return err
}

// vector is a note's vector as the queries take it. No vector stays nil,
// which reaches Owl as null.
func vector(of []float64) []float32 {
	if of == nil {
		return nil
	}
	out := make([]float32, len(of))
	for index, value := range of {
		out[index] = float32(value)
	}
	return out
}

func countWords(text string) int {
	return len(strings.Fields(text))
}

// record writes what was done into the activity feed, inside the same
// transaction as the change, so the two are kept or dropped together.
// note is the note's id, or nil for a note that is gone.
func record(ctx context.Context, tx *owl.Tx, who, what string, note *string) error {
	_, err := notesdb.ActivityInsert(ctx, tx, notesdb.ActivityInsertParams{
		ID: ids.New("a"), Note: note, Who: who, What: what,
	})
	return written(err)
}

// noteRow gives a note with everything around it, in one query.
func (api *API) noteRow(ctx context.Context, id string) (json.RawMessage, error) {
	row, err := notesdb.NoteGetAs[json.RawMessage](ctx, api.store.DB, notesdb.NoteGetParams{ID: id})
	if err != nil {
		return nil, noSuchNote(err, id)
	}
	return row, nil
}

// noteFilters are the filters of the note list. One that is absent is
// null, which the queries read as "any".
func noteFilters(c *gin.Context) notesdb.NotesCountParams {
	var pinned *bool
	if value := queryText(c, "pinned"); value != "" {
		is := value == "true"
		pinned = &is
	}
	return notesdb.NotesCountParams{
		Notebook: queryOptional(c, "notebook"),
		Tag:      queryOptional(c, "tag"),
		Author:   queryOptional(c, "author"),
		Pinned:   pinned,
	}
}

func (api *API) listNotes(c *gin.Context) error {
	ctx := c.Request.Context()
	offset := queryWhole(c, "offset", 0, 0, 100000)
	limit := queryWhole(c, "limit", 20, 1, 100)

	filters := noteFilters(c)
	rows, err := notesdb.NotesListAs[json.RawMessage](ctx, api.store.DB, notesdb.NotesListParams{
		Notebook: filters.Notebook, Tag: filters.Tag, Author: filters.Author, Pinned: filters.Pinned,
		Offset: int64(offset), Limit: int64(limit),
	})
	if err != nil {
		return err
	}
	total, err := notesdb.NotesCount(ctx, api.store.DB, filters)
	if errors.Is(err, owl.ErrNoRow) {
		return apierror.Internal()
	}
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, struct {
		Rows   []json.RawMessage `json:"rows"`
		Total  int64             `json:"total"`
		Offset int               `json:"offset"`
		Limit  int               `json:"limit"`
	}{rows, total.Count, offset, limit})
	return nil
}

func (api *API) createNote(c *gin.Context) error {
	var request createNoteRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	title, body := string(request.Title), string(request.Body)
	tags := texts(request.Tags)
	// An empty checklist is sent as an empty list, not as null.
	note := notesdb.NoteInsertParams{Checklist: []struct {
		Text string `json:"text"`
		Done bool   `json:"done"`
	}{}}
	for _, text := range texts(request.Checklist) {
		note.Checklist = append(note.Checklist, struct {
			Text string `json:"text"`
			Done bool   `json:"done"`
		}{Text: text})
	}

	ctx, user, id := c.Request.Context(), currentUser(c), ids.New("n")
	note.ID, note.Title, note.Body, note.Notebook, note.Author = id, title, body, string(request.Notebook), user
	note.Tags, note.Words = tags, int64(countWords(body))
	note.Embedding = vector(embedding.OfNote(title, body, tags))
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		_, err := notesdb.NoteInsert(ctx, tx, note)
		if err := written(err); err != nil {
			return err
		}
		return record(ctx, tx, user, "created", &id)
	})
	if err != nil {
		return err
	}
	row, err := api.noteRow(ctx, id)
	if err != nil {
		return err
	}
	sendRow(c, http.StatusCreated, row)
	return nil
}

func (api *API) getNote(c *gin.Context) error {
	ctx, id := c.Request.Context(), c.Param("id")
	row, err := api.noteRow(ctx, id)
	if err != nil {
		return err
	}
	note, err := readRow[struct {
		HasVector bool `json:"has_vector"`
	}](row)
	if err != nil {
		return err
	}
	similar := json.RawMessage("[]")
	// A note with no words to speak of has no vector, and nothing is like
	// it. Owl refuses a search for the nearest to nothing, so none is made.
	if note.HasVector {
		// The notes like it are sent on as Owl wrote them, so they are
		// not read into the row's own type.
		found, err := notesdb.NoteSimilarAs[struct {
			Similar json.RawMessage `json:"similar"`
		}](ctx, api.store.DB, notesdb.NoteSimilarParams{ID: id, K: 4})
		if err != nil && !errors.Is(err, owl.ErrNoRow) {
			return err
		}
		if found.Similar != nil {
			similar = found.Similar
		}
	}
	c.PureJSON(http.StatusOK, struct {
		Row     json.RawMessage `json:"row"`
		Similar json.RawMessage `json:"similar"`
	}{row, similar})
	return nil
}

func (api *API) updateNote(c *gin.Context) error {
	var request updateNoteRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	// No notebook given leaves the note where it is.
	var notebook *string
	if request.Notebook != nil && *request.Notebook != "" {
		notebook = request.Notebook
	}

	ctx, user, id := c.Request.Context(), currentUser(c), c.Param("id")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		now, err := textOf(ctx, tx, id)
		if err != nil {
			return err
		}
		title, body := now.Title, now.Body
		if request.Title != nil {
			title = string(*request.Title)
		}
		if request.Body != nil {
			body = string(*request.Body)
		}
		words := int64(countWords(body))
		_, err = notesdb.NoteUpdate(ctx, tx, notesdb.NoteUpdateParams{
			ID: id, Title: &title, Body: &body, Notebook: notebook,
			Words: &words, Embedding: vector(embedding.OfNote(title, body, now.Tags)),
		})
		if err := written(err); err != nil {
			return err
		}
		return record(ctx, tx, user, "edited", &id)
	})
	if err != nil {
		return err
	}
	row, err := api.noteRow(ctx, id)
	if err != nil {
		return err
	}
	sendRow(c, http.StatusOK, row)
	return nil
}

// textOf reads, inside the transaction, the text a note's vector is made
// from.
func textOf(ctx context.Context, tx *owl.Tx, id string) (notesdb.NoteTextRow, error) {
	text, err := notesdb.NoteText(ctx, tx, notesdb.NoteTextParams{ID: id})
	return text, noSuchNote(err, id)
}

func (api *API) deleteNote(c *gin.Context) error {
	ctx, user, id := c.Request.Context(), currentUser(c), c.Param("id")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		gone, err := notesdb.NoteDelete(ctx, tx, notesdb.NoteDeleteParams{ID: id})
		if err != nil {
			return noSuchNote(err, id)
		}
		// The note is gone, so the feed keeps its title and no reference.
		return record(ctx, tx, user, "deleted "+gone.Title, nil)
	})
	if err != nil {
		return err
	}
	sendDeleted(c, id)
	return nil
}

// change runs one change to a note and its line in the activity feed as a
// single transaction, and answers with the row the change gave. The
// driver runs the whole of it again if another change to the same note
// commits first.
func (api *API) change(c *gin.Context, work func(ctx context.Context, tx *owl.Tx, id string) (row json.RawMessage, what string, err error)) error {
	ctx, user, id := c.Request.Context(), currentUser(c), c.Param("id")
	var changed json.RawMessage
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		row, what, err := work(ctx, tx, id)
		if err != nil {
			return err
		}
		changed = row
		return record(ctx, tx, user, what, &id)
	})
	if err != nil {
		return err
	}
	sendRow(c, http.StatusOK, changed)
	return nil
}

func (api *API) pinNote(c *gin.Context) error {
	return api.change(c, func(ctx context.Context, tx *owl.Tx, id string) (json.RawMessage, string, error) {
		row, err := notesdb.NotePinAs[json.RawMessage](ctx, tx, notesdb.NotePinParams{ID: id})
		if err != nil {
			return nil, "", noSuchNote(err, id)
		}
		note, err := readRow[struct {
			Pinned bool `json:"pinned"`
		}](row)
		if err != nil {
			return nil, "", err
		}
		if note.Pinned {
			return row, "pinned", nil
		}
		return row, "unpinned", nil
	})
}

func (api *API) tagNote(c *gin.Context) error {
	var request tagRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	if (request.Add != "") == (request.Remove != "") {
		return apierror.Invalid("give a tag to add or a tag to remove")
	}
	return api.change(c, func(ctx context.Context, tx *owl.Tx, id string) (json.RawMessage, string, error) {
		var row json.RawMessage
		var err error
		what := "tagged " + string(request.Add)
		if request.Add != "" {
			row, err = notesdb.TagAddAs[json.RawMessage](ctx, tx, notesdb.TagAddParams{ID: id, Tag: string(request.Add)})
		} else {
			what = "untagged " + string(request.Remove)
			row, err = notesdb.TagRemoveAs[json.RawMessage](ctx, tx, notesdb.TagRemoveParams{ID: id, Tag: string(request.Remove)})
		}
		if err != nil {
			return nil, "", noSuchNote(err, id)
		}
		// The tags are part of what a note is about, so its vector is
		// made again from the note as it now is.
		now, err := textOf(ctx, tx, id)
		if err != nil {
			return nil, "", err
		}
		_, err = notesdb.NoteEmbedding(ctx, tx, notesdb.NoteEmbeddingParams{
			ID: id, Embedding: vector(embedding.OfNote(now.Title, now.Body, now.Tags)),
		})
		return row, what, written(err)
	})
}

func (api *API) changeChecklist(c *gin.Context) error {
	var request checklistRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	if (request.Add != "") == (request.Toggle != nil) {
		return apierror.Invalid("give an item to add or the place of one to toggle")
	}
	return api.change(c, func(ctx context.Context, tx *owl.Tx, id string) (json.RawMessage, string, error) {
		var row json.RawMessage
		var err error
		what := "added an item"
		if request.Add != "" {
			row, err = notesdb.ChecklistAddAs[json.RawMessage](ctx, tx, notesdb.ChecklistAddParams{ID: id, Text: string(request.Add)})
		} else {
			what = "ticked an item"
			place := int64(math.Max(1, math.Min(10000, math.Trunc(*request.Toggle))))
			row, err = notesdb.ChecklistToggleAs[json.RawMessage](ctx, tx, notesdb.ChecklistToggleParams{ID: id, Place: place})
		}
		return row, what, noSuchNote(err, id)
	})
}

// noteGraph walks the links out of a note to a depth.
func (api *API) noteGraph(c *gin.Context) error {
	ctx, id := c.Request.Context(), c.Param("id")
	if _, err := api.noteRow(ctx, id); err != nil {
		return err
	}
	rows, err := notesdb.NoteGraphAs[json.RawMessage](ctx, api.store.DB, notesdb.NoteGraphParams{
		ID: id, Depth: int64(queryWhole(c, "depth", 3, 1, 10)),
	})
	return sendAll(c, rows, err)
}
