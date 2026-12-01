// Package store is the backend's one way to Owl: the driver's client and
// the named queries of queries.oql. The backend holds no query text; a
// handler names a query and gives its values as parameters.
package store

import (
	"context"
	"encoding/json"
	"net/http"
	"path/filepath"
	"time"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	owl "github.com/TimiBolu/owl/drivers/go"
)

// transactionAttempts is how many times a change is tried when another
// change to the same rows commits first. After that the client is told 409.
const transactionAttempts = 3

// Store is the Owl client and the queries it may send.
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

// Runner is what a query runs on: the client, or an open transaction.
type Runner interface {
	QueryRaw(ctx context.Context, query string, params owl.Params, options ...owl.QueryOption) ([]json.RawMessage, error)
}

// Run sends the named query on its own. Each row is the JSON Owl wrote,
// with its fields in the order the query asked for them.
func (s *Store) Run(ctx context.Context, name string, params owl.Params) ([]json.RawMessage, error) {
	return s.RunOn(ctx, s.DB, name, params)
}

// RunOn sends the named query on the client or inside a transaction.
func (s *Store) RunOn(ctx context.Context, on Runner, name string, params owl.Params) ([]json.RawMessage, error) {
	query, err := s.Queries.Get(name)
	if err != nil {
		return nil, err
	}
	return on.QueryRaw(ctx, query, params)
}

// Read picks out of a row the fields a handler needs to look at. The row
// itself is passed on to the client untouched.
func Read[T any](row json.RawMessage) (T, error) {
	var fields T
	err := json.Unmarshal(row, &fields)
	return fields, err
}
