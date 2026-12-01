package api

import (
	"context"
	"encoding/json"
	"math"
	"net/http"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/embedding"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/store"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// noteText is the part of a note its vector is made from.
type noteText struct {
	Title string   `json:"title"`
	Body  string   `json:"body"`
	Tags  []string `json:"tags"`
}

type checklistItem struct {
	Text string `json:"text"`
	Done bool   `json:"done"`
}

func readRow[T any](row json.RawMessage) (T, error) {
	return store.Read[T](row)
}

func countWords(text string) int {
	return len(strings.Fields(text))
}

// record writes what was done into the activity feed, inside the same
// transaction as the change, so the two are kept or dropped together.
// note is the note's id, or nil for a note that is gone.
func (api *API) record(ctx context.Context, tx *owl.Tx, who, what string, note any) error {
	_, err := api.store.RunOn(ctx, tx, "activity_insert", owl.Params{
		"id": ids.New("a"), "note": note, "who": who, "what": what,
	})
	return err
}

// noteRow gives a note with everything around it, in one query.
func (api *API) noteRow(ctx context.Context, id string) (json.RawMessage, error) {
	rows, err := api.store.Run(ctx, "note_get", owl.Params{"id": id})
	if err != nil {
		return nil, err
	}
	if len(rows) == 0 {
		return nil, apierror.NoSuch("note", id)
	}
	return rows[0], nil
}

// noteFilters are the filters of the note list. One that is absent is
// null, which the queries read as "any".
func noteFilters(c *gin.Context) owl.Params {
	var pinned any
	if value := queryText(c, "pinned"); value != "" {
		pinned = value == "true"
	}
	return owl.Params{
		"notebook": queryOptional(c, "notebook"),
		"tag":      queryOptional(c, "tag"),
		"author":   queryOptional(c, "author"),
		"pinned":   pinned,
	}
}

func (api *API) listNotes(c *gin.Context) error {
	ctx := c.Request.Context()
	offset := queryWhole(c, "offset", 0, 0, 100000)
	limit := queryWhole(c, "limit", 20, 1, 100)

	page := noteFilters(c)
	page["offset"], page["limit"] = offset, limit
	rows, err := api.store.Run(ctx, "notes_list", page)
	if err != nil {
		return err
	}
	counted, err := api.store.Run(ctx, "notes_count", noteFilters(c))
	if err != nil {
		return err
	}
	if len(counted) == 0 {
		return apierror.Internal()
	}
	total, err := readRow[struct {
		Count int64 `json:"count"`
	}](counted[0])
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
	checklist := []checklistItem{}
	for _, text := range texts(request.Checklist) {
		checklist = append(checklist, checklistItem{Text: text})
	}

	ctx, user, id := c.Request.Context(), currentUser(c), ids.New("n")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		_, err := api.store.RunOn(ctx, tx, "note_insert", owl.Params{
			"id": id, "title": title, "body": body, "notebook": request.Notebook, "author": user,
			"tags": tags, "words": countWords(body), "checklist": checklist,
			"embedding": embedding.OfNote(title, body, tags),
		})
		if err != nil {
			return err
		}
		return api.record(ctx, tx, user, "created", id)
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
		rows, err := api.store.Run(ctx, "note_similar", owl.Params{"id": id, "k": 4})
		if err != nil {
			return err
		}
		if len(rows) > 0 {
			found, err := readRow[struct {
				Similar json.RawMessage `json:"similar"`
			}](rows[0])
			if err != nil {
				return err
			}
			if found.Similar != nil {
				similar = found.Similar
			}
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
	var notebook any
	if request.Notebook != nil && *request.Notebook != "" {
		notebook = *request.Notebook
	}

	ctx, user, id := c.Request.Context(), currentUser(c), c.Param("id")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		now, err := api.textOf(ctx, tx, id)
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
		_, err = api.store.RunOn(ctx, tx, "note_update", owl.Params{
			"id": id, "title": title, "body": body, "notebook": notebook,
			"words": countWords(body), "embedding": embedding.OfNote(title, body, now.Tags),
		})
		if err != nil {
			return err
		}
		return api.record(ctx, tx, user, "edited", id)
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
func (api *API) textOf(ctx context.Context, tx *owl.Tx, id string) (noteText, error) {
	rows, err := api.store.RunOn(ctx, tx, "note_text", owl.Params{"id": id})
	if err != nil {
		return noteText{}, err
	}
	if len(rows) == 0 {
		return noteText{}, apierror.NoSuch("note", id)
	}
	return readRow[noteText](rows[0])
}

func (api *API) deleteNote(c *gin.Context) error {
	ctx, user, id := c.Request.Context(), currentUser(c), c.Param("id")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		rows, err := api.store.RunOn(ctx, tx, "note_delete", owl.Params{"id": id})
		if err != nil {
			return err
		}
		if len(rows) == 0 {
			return apierror.NoSuch("note", id)
		}
		gone, err := readRow[noteText](rows[0])
		if err != nil {
			return err
		}
		// The note is gone, so the feed keeps its title and no reference.
		return api.record(ctx, tx, user, "deleted "+gone.Title, nil)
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
		return api.record(ctx, tx, user, what, id)
	})
	if err != nil {
		return err
	}
	sendRow(c, http.StatusOK, changed)
	return nil
}

// first gives the one row a change to a note by id gave, or the 404 for a
// note that is not there.
func first(rows []json.RawMessage, id string) (json.RawMessage, error) {
	if len(rows) == 0 {
		return nil, apierror.NoSuch("note", id)
	}
	return rows[0], nil
}

func (api *API) pinNote(c *gin.Context) error {
	return api.change(c, func(ctx context.Context, tx *owl.Tx, id string) (json.RawMessage, string, error) {
		rows, err := api.store.RunOn(ctx, tx, "note_pin", owl.Params{"id": id})
		if err != nil {
			return nil, "", err
		}
		row, err := first(rows, id)
		if err != nil {
			return nil, "", err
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
	query, tag, what := "tag_add", string(request.Add), "tagged "+string(request.Add)
	if request.Add == "" {
		query, tag, what = "tag_remove", string(request.Remove), "untagged "+string(request.Remove)
	}
	return api.change(c, func(ctx context.Context, tx *owl.Tx, id string) (json.RawMessage, string, error) {
		rows, err := api.store.RunOn(ctx, tx, query, owl.Params{"id": id, "tag": tag})
		if err != nil {
			return nil, "", err
		}
		row, err := first(rows, id)
		if err != nil {
			return nil, "", err
		}
		// The tags are part of what a note is about, so its vector is
		// made again from the note as it now is.
		now, err := api.textOf(ctx, tx, id)
		if err != nil {
			return nil, "", err
		}
		_, err = api.store.RunOn(ctx, tx, "note_embedding", owl.Params{
			"id": id, "embedding": embedding.OfNote(now.Title, now.Body, now.Tags),
		})
		return row, what, err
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
		var rows []json.RawMessage
		var err error
		what := "added an item"
		if request.Add != "" {
			rows, err = api.store.RunOn(ctx, tx, "checklist_add", owl.Params{"id": id, "text": request.Add})
		} else {
			what = "ticked an item"
			place := int(math.Max(1, math.Min(10000, math.Trunc(*request.Toggle))))
			rows, err = api.store.RunOn(ctx, tx, "checklist_toggle", owl.Params{"id": id, "place": place})
		}
		if err != nil {
			return nil, "", err
		}
		row, err := first(rows, id)
		return row, what, err
	})
}

// noteGraph walks the links out of a note to a depth.
func (api *API) noteGraph(c *gin.Context) error {
	id := c.Param("id")
	if _, err := api.noteRow(c.Request.Context(), id); err != nil {
		return err
	}
	return api.sendNamed(c, "note_graph", owl.Params{"id": id, "depth": queryWhole(c, "depth", 3, 1, 10)})
}
