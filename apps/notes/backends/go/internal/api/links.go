package api

import (
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/ids"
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
		_, err := api.store.RunOn(ctx, tx, "link_insert", owl.Params{
			"id": id, "source": request.Source, "target": request.Target, "kind": kind,
		})
		if err != nil {
			return err
		}
		return api.record(ctx, tx, user, "linked to "+string(request.Target), string(request.Source))
	})
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusCreated, gin.H{"row": gin.H{"id": id}})
	return nil
}

func (api *API) deleteLink(c *gin.Context) error {
	return api.deleteByID(c, "link_delete", "link")
}
