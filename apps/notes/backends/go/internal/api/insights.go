package api

import (
	"net/http"

	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

func (api *API) tags(c *gin.Context) error {
	return api.sendNamed(c, "tags", nil)
}

// statNames are the insights, each the query stats_<name>, in the order
// the answer gives them.
var statNames = []string{"notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"}

func (api *API) stats(c *gin.Context) error {
	all := make(rowLists, 0, len(statNames))
	for _, name := range statNames {
		rows, err := api.store.Run(c.Request.Context(), "stats_"+name, nil)
		if err != nil {
			return err
		}
		all = append(all, namedRows{name, rows})
	}
	c.PureJSON(http.StatusOK, all)
	return nil
}

func (api *API) activity(c *gin.Context) error {
	return api.sendNamed(c, "activity_feed", owl.Params{"limit": queryWhole(c, "limit", 20, 1, 200)})
}
