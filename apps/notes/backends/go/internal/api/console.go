package api

import (
	"net/http"
	"strings"

	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// The console is the one place a query does not come from queries.oql: it
// sends what a person typed. Owl is told to refuse a statement that would
// write and to stop one that costs too much, so nothing is guarded here.
const (
	consoleMaxMs   = 2000
	consoleMaxRows = 5000
)

func consoleQuery(c *gin.Context) (string, error) {
	var request consoleRequest
	if err := bind(c, &request); err != nil {
		return "", err
	}
	return string(request.Query), nil
}

// consoleCheck asks Owl whether the statement would be accepted. A
// statement that would not is still an answer, with what was meant.
func (api *API) consoleCheck(c *gin.Context) error {
	query, err := consoleQuery(c)
	if err != nil {
		return err
	}
	checked, err := api.store.DB.Check(c.Request.Context(), query)
	if err != nil {
		return err
	}
	c.PureJSON(http.StatusOK, checked.Raw)
	return nil
}

func (api *API) consoleRun(c *gin.Context) error {
	query, err := consoleQuery(c)
	if err != nil {
		return err
	}
	return api.runTyped(c, query)
}

func (api *API) consoleExplain(c *gin.Context) error {
	query, err := consoleQuery(c)
	if err != nil {
		return err
	}
	return api.runTyped(c, strings.TrimRight(strings.TrimSpace(query), ";")+"\n.explain()")
}

func (api *API) runTyped(c *gin.Context, query string) error {
	rows, err := api.store.DB.QueryRaw(c.Request.Context(), query, nil,
		owl.ReadOnly(), owl.MaxMs(consoleMaxMs), owl.MaxRows(consoleMaxRows))
	if err != nil {
		return err
	}
	sendRows(c, rows)
	return nil
}
