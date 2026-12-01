package api

import (
	"net/http"
	"os"
	"path"
	"path/filepath"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/gin-gonic/gin"
)

// noRoute answers everything that is not an API route: the built page for
// a GET outside /api, and a 404 in the backend's shape for the rest.
func (api *API) noRoute(c *gin.Context) {
	where := c.Request.URL.Path
	if strings.HasPrefix(where, "/api/") {
		apierror.Write(c, apierror.NothingAt(c.Request.Method+" "+where))
		return
	}
	if c.Request.Method != http.MethodGet {
		apierror.Write(c, apierror.NothingAt(where))
		return
	}
	api.serveFile(c, where)
}

// serveFile serves one file of the built page, <NOTES_APP>/web/dist. The
// folder is looked at on each request, so the page can be built after the
// backend has started.
func (api *API) serveFile(c *gin.Context, where string) {
	dist := filepath.Join(api.config.App, "web", "dist")
	// Cleaning the path as a rooted one keeps it inside dist whatever
	// number of ".." it holds.
	name := strings.TrimPrefix(path.Clean("/"+where), "/")
	if name == "" {
		name = "index.html"
	}
	location := filepath.Join(dist, filepath.FromSlash(name))
	info, err := os.Stat(location)
	if err != nil || !info.Mode().IsRegular() {
		apierror.Write(c, apierror.NothingAt(where))
		return
	}
	file, err := os.Open(location)
	if err != nil {
		apierror.Write(c, apierror.NothingAt(where))
		return
	}
	defer file.Close()
	// The page is rebuilt while it is worked on, so no copy is kept.
	c.Header("Cache-Control", "no-store")
	http.ServeContent(c.Writer, c.Request, info.Name(), info.ModTime(), file)
}
