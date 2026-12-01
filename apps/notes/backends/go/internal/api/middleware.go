package api

import (
	"bytes"
	"encoding/json"
	"io"
	"log"
	"net/http"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/gin-gonic/gin"
)

// cors lets a page served from anywhere call this backend, which is how
// the page switches between the four backends.
func cors() gin.HandlerFunc {
	return func(c *gin.Context) {
		header := c.Writer.Header()
		header.Set("Access-Control-Allow-Origin", "*")
		header.Set("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, OPTIONS")
		header.Set("Access-Control-Allow-Headers", "Content-Type, X-User")
		if c.Request.Method == http.MethodOptions {
			c.AbortWithStatus(http.StatusNoContent)
			return
		}
		c.Next()
	}
}

// recovered turns a panic in a handler into the 500 every other failure of
// the backend is.
func recovered() gin.HandlerFunc {
	return gin.CustomRecoveryWithWriter(io.Discard, func(c *gin.Context, panicked any) {
		log.Printf("panic on %s %s: %v", c.Request.Method, c.Request.URL.Path, panicked)
		apierror.Write(c, apierror.Internal())
	})
}

// jsonObjectBody holds every API request to one rule before its handler
// runs: the body is empty or it is a JSON object. An empty body is read as
// an empty object, so that a handler can bind it without a special case.
func jsonObjectBody() gin.HandlerFunc {
	return func(c *gin.Context) {
		raw, err := io.ReadAll(c.Request.Body)
		if err != nil {
			apierror.Write(c, apierror.NotABody())
			return
		}
		if len(raw) == 0 {
			raw = []byte("{}")
		} else if !isJSONObject(raw) {
			apierror.Write(c, apierror.NotABody())
			return
		}
		c.Request.Body = io.NopCloser(bytes.NewReader(raw))
		c.Next()
	}
}

func isJSONObject(raw []byte) bool {
	var object map[string]json.RawMessage
	return json.Unmarshal(raw, &object) == nil && object != nil
}

// currentUser is who is acting: the X-User header, or ada.
func currentUser(c *gin.Context) string {
	if user := c.GetHeader("X-User"); user != "" {
		return user
	}
	return "ada"
}
