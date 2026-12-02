package api

import (
	"regexp"
	"strconv"
	"strings"

	"github.com/gin-gonic/gin"
)

// queryText gives a query-string value. When a name is given twice the
// last one counts, as in the other backends.
func queryText(c *gin.Context, name string) string {
	values := c.QueryArray(name)
	if len(values) == 0 {
		return ""
	}
	return values[len(values)-1]
}

// queryOptional gives a query-string value, or nil when it is absent or
// empty. A nil reaches Owl as null, which the queries read as "any".
func queryOptional(c *gin.Context, name string) *string {
	if value := queryText(c, name); value != "" {
		return &value
	}
	return nil
}

var wholeNumber = regexp.MustCompile(`^\s*[+-]?\d+\s*$`)

// queryWhole reads a whole number kept between least and most. A value
// that is absent or is not a whole number is the fallback: a page that
// asks for limit=abc gets the usual page, not an error.
func queryWhole(c *gin.Context, name string, fallback, least, most int) int {
	value := queryText(c, name)
	if !wholeNumber.MatchString(value) {
		return fallback
	}
	value = strings.TrimSpace(value)
	number, err := strconv.Atoi(value)
	if err != nil {
		// Too large to hold: it is beyond one end or the other.
		if strings.HasPrefix(value, "-") {
			return least
		}
		return most
	}
	return max(least, min(most, number))
}
