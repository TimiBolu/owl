// Package store is the backend's one way to Owl: the driver's client, which
// the functions of internal/notesdb run their queries on. It also holds
// queries.oql as text, for the one route that shows the page what the app
// asks.
package store

import (
	"net/http"
	"path/filepath"
	"time"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	owl "github.com/TimiBolu/owl/drivers/go"
)

// transactionAttempts is how many times a change is tried when another
// change to the same rows commits first. After that the client is told 409.
const transactionAttempts = 3

// Store is the Owl client and the text of queries.oql. Queries is read
// only by GET /api/queries; no query is run from it.
type Store struct {
	DB      *owl.Client
	Queries *owl.Queries
}

// Open makes the client and reads queries.oql. It does not need the Owl
// server to be up.
func Open(config config.Config) (*Store, error) {
	queries, err := owl.LoadQueries(filepath.Join(config.App, "queries.oql"))
	if err != nil {
		return nil, err
	}
	transport := http.DefaultTransport.(*http.Transport).Clone()
	// Go keeps two idle connections to a host unless told otherwise, and
	// every request here goes to the one Owl server.
	transport.MaxIdleConnsPerHost = 32
	db := owl.New(config.OwlURL,
		owl.WithToken(config.OwlToken),
		owl.WithTransactionAttempts(transactionAttempts),
		owl.WithHTTPClient(&http.Client{Transport: transport, Timeout: 30 * time.Second}))
	return &Store{DB: db, Queries: queries}, nil
}
