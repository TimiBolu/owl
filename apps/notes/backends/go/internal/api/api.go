// Package api is the HTTP side of the notes backend: the routes of
// apps/notes/README.md, the same in every backend.
package api

import (
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/store"
	"github.com/gin-gonic/gin"
)

// Backend is the name this backend gives itself at /api/health.
const Backend = "go"

// API holds what the handlers share.
type API struct {
	config config.Config
	store  *store.Store
}

// handler is a route's work. An error it returns becomes the response.
type handler func(c *gin.Context) error

func wrap(work handler) gin.HandlerFunc {
	return func(c *gin.Context) {
		if err := work(c); err != nil {
			apierror.Write(c, err)
		}
	}
}

// Router builds the Gin engine with every route.
func Router(config config.Config, store *store.Store) *gin.Engine {
	api := &API{config: config, store: store}

	engine := gin.New()
	// Gin would answer /api/notes/ with a redirect to /api/notes. A path
	// is either a route or the 404 below.
	engine.RedirectTrailingSlash = false
	engine.Use(recovered(), cors())
	engine.NoRoute(api.noRoute)

	routes := engine.Group("/api", jsonObjectBody())

	routes.GET("/health", wrap(api.health))
	routes.GET("/catalogue", wrap(api.catalogue))
	routes.POST("/backup", wrap(api.backup))
	routes.POST("/seed", wrap(api.seed))
	routes.GET("/queries", wrap(api.queries))
	routes.GET("/embed", wrap(api.embed))

	routes.GET("/users", wrap(api.users))

	routes.GET("/notebooks", wrap(api.notebooks))
	routes.POST("/notebooks", wrap(api.createNotebook))
	routes.DELETE("/notebooks/:id", wrap(api.deleteNotebook))

	routes.GET("/notes", wrap(api.listNotes))
	routes.POST("/notes", wrap(api.createNote))
	routes.GET("/notes/:id", wrap(api.getNote))
	routes.PUT("/notes/:id", wrap(api.updateNote))
	routes.DELETE("/notes/:id", wrap(api.deleteNote))
	routes.POST("/notes/:id/pin", wrap(api.pinNote))
	routes.POST("/notes/:id/tags", wrap(api.tagNote))
	routes.POST("/notes/:id/checklist", wrap(api.changeChecklist))
	routes.GET("/notes/:id/graph", wrap(api.noteGraph))

	routes.POST("/links", wrap(api.createLink))
	routes.DELETE("/links/:id", wrap(api.deleteLink))

	routes.GET("/search", wrap(api.search))
	routes.GET("/tags", wrap(api.tags))
	routes.GET("/stats", wrap(api.stats))
	routes.GET("/activity", wrap(api.activity))

	routes.POST("/console/check", wrap(api.consoleCheck))
	routes.POST("/console/run", wrap(api.consoleRun))
	routes.POST("/console/explain", wrap(api.consoleExplain))

	return engine
}
