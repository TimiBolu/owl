package api

import (
	"context"
	"encoding/json"
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

func (api *API) tags(c *gin.Context) error {
	rows, err := notesdb.TagsAs[json.RawMessage](c.Request.Context(), api.store.DB)
	return sendAll(c, rows, err)
}

// stats are the insights, each under its name with the query that gives
// it, in the order the answer gives them.
var stats = []struct {
	name string
	rows func(ctx context.Context, db owl.Querier) ([]json.RawMessage, error)
}{
	{"notebooks", notesdb.StatsNotebooksAs[json.RawMessage]},
	{"months", notesdb.StatsMonthsAs[json.RawMessage]},
	{"authors", notesdb.StatsAuthorsAs[json.RawMessage]},
	{"longest", notesdb.StatsLongestAs[json.RawMessage]},
	{"shared_tags", notesdb.StatsSharedTagsAs[json.RawMessage]},
	{"themes", notesdb.StatsThemesAs[json.RawMessage]},
	{"todos", notesdb.StatsTodosAs[json.RawMessage]},
	{"progress", notesdb.StatsProgressAs[json.RawMessage]},
	{"attention", notesdb.StatsAttentionAs[json.RawMessage]},
	{"sizes", notesdb.StatsSizesAs[json.RawMessage]},
	{"owners", notesdb.StatsOwnersAs[json.RawMessage]},
}

func (api *API) stats(c *gin.Context) error {
	all := make(rowLists, 0, len(stats))
	for _, stat := range stats {
		rows, err := stat.rows(c.Request.Context(), api.store.DB)
		if err != nil {
			return err
		}
		all = append(all, namedRows{stat.name, rows})
	}
	c.PureJSON(http.StatusOK, all)
	return nil
}

func (api *API) activity(c *gin.Context) error {
	rows, err := notesdb.ActivityFeedAs[json.RawMessage](c.Request.Context(), api.store.DB, notesdb.ActivityFeedParams{
		Limit: int64(queryWhole(c, "limit", 20, 1, 200)),
	})
	return sendAll(c, rows, err)
}
