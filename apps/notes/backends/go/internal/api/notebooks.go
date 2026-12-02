package api

import (
	"encoding/json"
	"errors"
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

func (api *API) users(c *gin.Context) error {
	rows, err := notesdb.UsersAs[json.RawMessage](c.Request.Context(), api.store.DB)
	return sendAll(c, rows, err)
}

func (api *API) notebooks(c *gin.Context) error {
	rows, err := notesdb.NotebooksAs[json.RawMessage](c.Request.Context(), api.store.DB)
	return sendAll(c, rows, err)
}

func (api *API) createNotebook(c *gin.Context) error {
	var request createNotebookRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	row, err := notesdb.NotebookInsertAs[json.RawMessage](c.Request.Context(), api.store.DB, notesdb.NotebookInsertParams{
		ID: ids.New("nb"), Name: string(request.Name), Owner: currentUser(c), Parent: request.Parent,
	})
	if errors.Is(err, owl.ErrNoRow) {
		return apierror.Internal()
	}
	if err != nil {
		return err
	}
	sendRow(c, http.StatusCreated, row)
	return nil
}

// deleteNotebook leaves it to the schema to refuse a notebook that still
// holds notes or notebooks. Owl's refusal is passed on as it is.
func (api *API) deleteNotebook(c *gin.Context) error {
	id := c.Param("id")
	_, err := notesdb.NotebookDelete(c.Request.Context(), api.store.DB, notesdb.NotebookDeleteParams{ID: id})
	return sendDeletedOr(c, err, "notebook", id)
}

// sendDeletedOr answers for a delete query, which gives the row it
// removed. No row is an id that nothing has. what is "notebook" or "link".
func sendDeletedOr(c *gin.Context, err error, what, id string) error {
	if errors.Is(err, owl.ErrNoRow) {
		return apierror.NoSuch(what, id)
	}
	if err != nil {
		return err
	}
	sendDeleted(c, id)
	return nil
}
