package api

import (
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

func (api *API) createLink(c *gin.Context) error {
	var request createLinkRequest
	if err := bind(c, &request); err != nil {
		return err
	}
	kind := string(request.Kind)
	if kind == "" {
		kind = "see also"
	}
	ctx, user, id := c.Request.Context(), currentUser(c), ids.New("l")
	err := api.store.DB.Transaction(ctx, func(tx *owl.Tx) error {
		_, err := notesdb.LinkInsert(ctx, tx, notesdb.LinkInsertParams{
			ID: id, Source: string(request.Source), Target: string(request.Target), Kind: kind,
		})
		if err := written(err); err != nil {
			return err
		}
		source := string(request.Source)
		return record(ctx, tx, user, "linked to "+string(request.Target), &source)
	})
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusCreated, gin.H{"row": gin.H{"id": id}})
	return nil
}

func (api *API) deleteLink(c *gin.Context) error {
	id := c.Param("id")
	_, err := notesdb.LinkDelete(c.Request.Context(), api.store.DB, notesdb.LinkDeleteParams{ID: id})
	return sendDeletedOr(c, err, "link", id)
}
