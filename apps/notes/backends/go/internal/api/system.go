package api

import (
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/embedding"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// health says which backend this is and passes on Owl's own health.
func (api *API) health(c *gin.Context) error {
	health, err := api.store.DB.Health(c.Request.Context())
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, struct {
		Backend  string     `json:"backend"`
		Language string     `json:"language"`
		Owl      owl.Health `json:"owl"`
	}{Backend, "Go " + strings.TrimPrefix(runtime.Version(), "go"), health})
	return nil
}

func (api *API) catalogue(c *gin.Context) error {
	catalogue, err := api.store.DB.Catalogue(c.Request.Context())
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, catalogue)
	return nil
}

func (api *API) backup(c *gin.Context) error {
	backup, err := api.store.DB.Backup(c.Request.Context())
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, backup)
	return nil
}

// queries gives the app's own queries by name, so the page can show what
// it asked. They are the ones notesdb was written from and runs, which it
// gives in the order of queries.oql; the page is sent them by name. The
// file itself is not read.
func (api *API) queries(c *gin.Context) error {
	type namedQuery struct {
		Name  string `json:"name"`
		Query string `json:"query"`
	}
	queries := notesdb.Queries()
	sort.Slice(queries, func(i, j int) bool { return queries[i].Name < queries[j].Name })
	rows := make([]namedQuery, 0, len(queries))
	for _, query := range queries {
		rows = append(rows, namedQuery{query.Name, query.Text})
	}
	c.PureJSON(http.StatusOK, gin.H{"rows": rows})
	return nil
}

// embed shows the vector this backend makes of a text, which is how the
// conformance run holds the four backends to one embedding.
func (api *API) embed(c *gin.Context) error {
	vector := embedding.Embed(strings.TrimSpace(queryText(c, "text")))
	c.PureJSON(http.StatusOK, gin.H{"vector": vector})
	return nil
}

// seedCollections are inserted in this order: a row is inserted after the
// rows it refers to.
var seedCollections = []string{"users", "notebooks", "notes", "links"}

// seed fills an empty database from seed.json. A database that has users
// is left alone.
func (api *API) seed(c *gin.Context) error {
	ctx := c.Request.Context()
	counted, err := notesdb.Seeded(ctx, api.store.DB)
	if err != nil && !errors.Is(err, owl.ErrNoRow) {
		return err
	}
	if counted.Count > 0 {
		c.PureJSON(http.StatusOK, gin.H{"seeded": false})
		return nil
	}

	source, err := os.ReadFile(filepath.Join(api.config.App, "seed.json"))
	if err != nil {
		return err
	}
	var seed map[string][]json.RawMessage
	if err := json.Unmarshal(source, &seed); err != nil {
		return err
	}
	// The file holds what a person wrote. The word count and the vector
	// are worked out here, as they are for a note made through the API.
	for index, note := range seed["notes"] {
		completed, err := completeSeedNote(note)
		if err != nil {
			return err
		}
		seed["notes"][index] = completed
	}

	inserted := make(rowCounts, 0, len(seedCollections))
	for _, collection := range seedCollections {
		ids, err := api.store.DB.Insert(ctx, collection, seed[collection])
		if err != nil {
			return err
		}
		inserted = append(inserted, rowCount{collection, len(ids)})
	}
	c.PureJSON(http.StatusOK, struct {
		Seeded   bool      `json:"seeded"`
		Inserted rowCounts `json:"inserted"`
	}{true, inserted})
	return nil
}

func completeSeedNote(note json.RawMessage) (json.RawMessage, error) {
	text, err := readRow[noteText](note)
	if err != nil {
		return nil, err
	}
	var fields map[string]any
	if err := json.Unmarshal(note, &fields); err != nil {
		return nil, err
	}
	fields["words"] = countWords(text.Body)
	fields["embedding"] = embedding.OfNote(text.Title, text.Body, text.Tags)
	return json.Marshal(fields)
}
