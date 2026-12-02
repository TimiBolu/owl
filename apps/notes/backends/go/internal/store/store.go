// Package store is the backend's one way to Owl: the driver's client, which
// the functions of internal/notesdb run their queries on.
package store

import (
	"net/http"
	"time"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	owl "github.com/TimiBolu/owl/drivers/go"
)

// transactionAttempts is how many times a change is tried when another
// change to the same rows commits first. After that the client is told 409.
const transactionAttempts = 3

// Store is the Owl client.
type Store struct {
	DB *owl.Client
}

// Open makes the client. It reads no file and does not need the Owl
// server to be up.
func Open(config config.Config) *Store {
	transport := http.DefaultTransport.(*http.Transport).Clone()
	// Go keeps two idle connections to a host unless told otherwise, and
	// every request here goes to the one Owl server.
	transport.MaxIdleConnsPerHost = 32
	db := owl.New(config.OwlURL,
		owl.WithToken(config.OwlToken),
		owl.WithTransactionAttempts(transactionAttempts),
		owl.WithHTTPClient(&http.Client{Transport: transport, Timeout: 30 * time.Second}))
	return &Store{DB: db}
}
