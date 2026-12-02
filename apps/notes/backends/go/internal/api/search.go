package api

import (
	"encoding/json"
	"net/http"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/embedding"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	"github.com/gin-gonic/gin"
)

// search looks for notes two ways: by meaning, nearest vector first, and
// by the words themselves.
func (api *API) search(c *gin.Context) error {
	ctx := c.Request.Context()
	q := strings.TrimSpace(queryText(c, "q"))
	if q == "" {
		return apierror.Invalid("say what to search for")
	}
	k := queryWhole(c, "k", 5, 1, 50)

	meaning := []json.RawMessage{}
	// Words that carry nothing make no vector, and Owl refuses a search
	// for the nearest to nothing.
	if vector := embedding.Embed(q); vector != nil {
		var err error
		if notebook := queryText(c, "notebook"); notebook != "" {
			meaning, err = notesdb.SearchInNotebookAs[json.RawMessage](ctx, api.store.DB, notesdb.SearchInNotebookParams{Q: vector, K: k, Notebook: notebook})
		} else {
			meaning, err = notesdb.SearchAllAs[json.RawMessage](ctx, api.store.DB, notesdb.SearchAllParams{Q: vector, K: k})
		}
		if err != nil {
			return err
		}
	}
	words, err := notesdb.SearchWordsAs[json.RawMessage](ctx, api.store.DB, notesdb.SearchWordsParams{Pattern: "%" + q + "%", K: int64(k)})
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, struct {
		Query   string            `json:"query"`
		Meaning []json.RawMessage `json:"meaning"`
		Words   []json.RawMessage `json:"words"`
	}{q, meaning, words})
	return nil
}
