// The notes backend in Go, on Gin.
//
// It keeps nothing itself: every request becomes one or more of the named
// queries in ../../queries.oql, each run as the Go function internal/notesdb
// has for it, on an Owl server through the Owl driver in drivers/go. See
// README.md here
// for how to run it and ../../README.md for the routes, which are the same
// in every backend.
package main

import (
	"context"
	"log"
	"net/http"
	"os"
	"time"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/api"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/notesdb"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/store"
	"github.com/gin-gonic/gin"
)

func main() {
	settings, err := config.Load()
	if err != nil {
		log.Fatal(err)
	}
	owl, err := store.Open(settings)
	if err != nil {
		log.Fatal(err)
	}
	// Ask Owl whether the queries still fit its schema, and say so now if
	// they do not: a field renamed in the schema is then read in this
	// log, and not found by whoever makes the first request that needs it.
	// The backend starts all the same, and without Owl there is no one to
	// ask.
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	if err := notesdb.Verify(ctx, owl.DB); err != nil {
		log.Printf("notes (%s): the queries were not checked against Owl's schema: %v", api.Backend, err)
	}
	cancel()
	// Gin's debug mode prints every route and request. Set GIN_MODE=debug
	// to see them.
	if os.Getenv(gin.EnvGinMode) == "" {
		gin.SetMode(gin.ReleaseMode)
	}
	server := &http.Server{
		Addr:              "127.0.0.1:" + settings.Port,
		Handler:           api.Router(settings, owl),
		ReadHeaderTimeout: 10 * time.Second,
	}
	log.Printf("notes (%s) on http://%s, asking Owl at %s", api.Backend, server.Addr, settings.OwlURL)
	log.Fatal(server.ListenAndServe())
}
