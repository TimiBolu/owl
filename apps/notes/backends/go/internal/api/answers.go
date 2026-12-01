package api

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net/http"

	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// Rows go to the client as the JSON Owl wrote, so each row keeps its
// fields in the order its query asked for them. PureJSON is used
// throughout because Gin's JSON would rewrite <, > and & inside them.

type rowsAnswer struct {
	Rows []json.RawMessage `json:"rows"`
}

type rowAnswer struct {
	Row json.RawMessage `json:"row"`
}

type deletedAnswer struct {
	Deleted string `json:"deleted"`
}

func sendRows(c *gin.Context, rows []json.RawMessage) {
	c.PureJSON(http.StatusOK, rowsAnswer{Rows: rows})
}

func sendRow(c *gin.Context, status int, row json.RawMessage) {
	c.PureJSON(status, rowAnswer{Row: row})
}

func sendDeleted(c *gin.Context, id string) {
	c.PureJSON(http.StatusOK, deletedAnswer{Deleted: id})
}

// sendNamed runs a query that takes the given parameters and answers with
// its rows.
func (api *API) sendNamed(c *gin.Context, query string, params owl.Params) error {
	rows, err := api.store.Run(c.Request.Context(), query, params)
	if err != nil {
		return err
	}
	sendRows(c, rows)
	return nil
}

// namedRows is one list of rows under a name.
type namedRows struct {
	Name string
	Rows []json.RawMessage
}

// rowLists is a JSON object of lists of rows, written in the order given.
type rowLists []namedRows

func (lists rowLists) MarshalJSON() ([]byte, error) {
	var out bytes.Buffer
	out.WriteByte('{')
	for index, list := range lists {
		if index > 0 {
			out.WriteByte(',')
		}
		name, err := json.Marshal(list.Name)
		if err != nil {
			return nil, err
		}
		rows, err := json.Marshal(list.Rows)
		if err != nil {
			return nil, err
		}
		out.Write(name)
		out.WriteByte(':')
		out.Write(rows)
	}
	out.WriteByte('}')
	return out.Bytes(), nil
}

// rowCount is how many rows went into a collection.
type rowCount struct {
	Collection string
	Count      int
}

// rowCounts is a JSON object of counts by collection, in the order given.
type rowCounts []rowCount

func (counts rowCounts) MarshalJSON() ([]byte, error) {
	var out bytes.Buffer
	out.WriteByte('{')
	for index, count := range counts {
		if index > 0 {
			out.WriteByte(',')
		}
		name, err := json.Marshal(count.Collection)
		if err != nil {
			return nil, err
		}
		fmt.Fprintf(&out, "%s:%d", name, count.Count)
	}
	out.WriteByte('}')
	return out.Bytes(), nil
}
