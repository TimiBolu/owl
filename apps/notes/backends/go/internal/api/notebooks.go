package api

import (
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

func (api *API) users(c *gin.Context) error {
	return api.sendNamed(c, "users", nil)
}

func (api *API) notebooks(c *gin.Context) error {
	return api.sendNamed(c, "notebooks", nil)
}

func (api *API) createNotebook(c *gin.Context) error {
	var request createNotebookRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	rows, err := api.store.Run(c.Request.Context(), "notebook_insert", owl.Params{
		"id": ids.New("nb"), "name": request.Name, "owner": currentUser(c), "parent": request.Parent,
	})
	if err != nil {
		return err
	}
	if len(rows) == 0 {
		return apierror.Internal()
	}
	sendRow(c, http.StatusCreated, rows[0])
	return nil
}

// deleteNotebook leaves it to the schema to refuse a notebook that still
// holds notes or notebooks. Owl's refusal is passed on as it is.
func (api *API) deleteNotebook(c *gin.Context) error {
	return api.deleteByID(c, "notebook_delete", "notebook")
}

// deleteByID runs a delete query that gives the rows it removed.
func (api *API) deleteByID(c *gin.Context, query, what string) error {
	id := c.Param("id")
	rows, err := api.store.Run(c.Request.Context(), query, owl.Params{"id": id})
	if err != nil {
		return err
	}
	if len(rows) == 0 {
		return apierror.NoSuch(what, id)
	}
	sendDeleted(c, id)
	return nil
}
