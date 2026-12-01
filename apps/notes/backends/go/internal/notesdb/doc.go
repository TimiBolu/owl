// Package notesdb is the notes app's queries as Go functions: one for
// each named query in queries.oql, with what it takes and what it gives
// as Go types. queries.go is written by owlgen and is not edited by hand.
//
// To write it again after queries.oql or schema.oql has changed, start an
// Owl server that holds the schema, set OWL_URL and OWL_TOKEN to it, and
// run `go generate ./internal/notesdb` from the backend's directory.
package notesdb

//go:generate go run github.com/TimiBolu/owl/drivers/go/cmd/owlgen -queries ../../../../queries.oql -out queries.go
