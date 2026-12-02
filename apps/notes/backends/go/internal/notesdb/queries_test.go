package notesdb

import (
	"context"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// root is the repository, six directories up from this package.
func root(t testing.TB, parts ...string) string {
	t.Helper()
	path, err := filepath.Abs(filepath.Join(append([]string{"..", "..", "..", "..", "..", ".."}, parts...)...))
	if err != nil {
		t.Fatal(err)
	}
	return path
}

// start runs a real Owl server on a new database that holds `schema`.
func start(t testing.TB, schema string) *owl.Client {
	t.Helper()
	binary := os.Getenv("OWL_SERVER_BIN")
	if binary == "" {
		binary = root(t, "target", "debug", "owl-server")
	}
	if _, err := os.Stat(binary); err != nil {
		t.Skip("no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN")
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := listener.Addr().String()
	listener.Close()
	// The token is given here, so that one in the environment is not used.
	const token = "notesdb-test-token"
	server := exec.Command(binary, "--data", filepath.Join(t.TempDir(), "db.owl"), "--listen", address, "--token", token)
	server.Stderr = os.Stderr
	if err := server.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = server.Process.Kill()
		_, _ = server.Process.Wait()
	})
	db := owl.New("http://"+address, owl.WithToken(token))
	ctx := context.Background()
	for deadline := time.Now().Add(15 * time.Second); db.Ping(ctx) != nil; time.Sleep(20 * time.Millisecond) {
		if time.Now().After(deadline) {
			t.Fatal("the server did not start")
		}
	}
	if err := db.Script(ctx, schema); err != nil {
		t.Fatal(err)
	}
	return db
}

func schema(t testing.TB) string {
	t.Helper()
	text, err := os.ReadFile(root(t, "apps", "notes", "schema.oql"))
	if err != nil {
		t.Fatal(err)
	}
	return string(text)
}

func TestTheQueriesAsTypedFunctions(t *testing.T) {
	ctx := context.Background()
	db := start(t, schema(t))

	// The file was made for this schema.
	if err := Verify(ctx, db); err != nil {
		t.Fatal(err)
	}

	// Writes, with what each takes spelt out by the compiler.
	ada, err := UserUpsert(ctx, db, UserUpsertParams{ID: "ada", Name: "Ada Obi", Email: "ada@notes.test"})
	if err != nil {
		t.Fatal(err)
	}
	if ada.Name != "Ada Obi" || ada.Joined.IsZero() {
		t.Fatalf("the user as upserted: %+v", ada)
	}
	if _, err := NotebookInsert(ctx, db, NotebookInsertParams{ID: "work", Name: "Work", Owner: "ada"}); err != nil {
		t.Fatal(err)
	}
	parent := "work"
	if _, err := NotebookInsert(ctx, db, NotebookInsertParams{ID: "owl", Name: "Owl", Owner: "ada", Parent: &parent}); err != nil {
		t.Fatal(err)
	}
	note := NoteInsertParams{
		ID: "n1", Notebook: "owl", Author: "ada", Title: "Vector index design",
		Body: "Lists around centres.", Tags: []string{"database", "vectors"}, Words: 3,
	}
	note.Checklist = append(note.Checklist, struct {
		Text string `json:"text"`
		Done bool   `json:"done"`
	}{Text: "measure recall", Done: true})
	if _, err := NoteInsert(ctx, db, note); err != nil {
		t.Fatal(err)
	}

	// A read: rows with fields of their own types. Filters left out are nil.
	notes, err := NotesList(ctx, db, NotesListParams{Limit: 10})
	if err != nil {
		t.Fatal(err)
	}
	if len(notes) != 1 {
		t.Fatalf("notes listed: %d", len(notes))
	}
	first := notes[0]
	if first.Title != "Vector index design" || first.AuthorName != "Ada Obi" || first.NotebookName != "Owl" ||
		len(first.Tags) != 2 || first.Done != 1 || first.Todo != 1 || first.Links != 0 || first.Updated.IsZero() {
		t.Fatalf("the note as listed: %+v", first)
	}
	// The notebook filter takes in the notebooks below the one named.
	if below, err := NotesList(ctx, db, NotesListParams{Limit: 10, Notebook: &parent}); err != nil || len(below) != 1 {
		t.Fatalf("notes below work: %d, %v", len(below), err)
	}
	tag := "cooking"
	if none, err := NotesList(ctx, db, NotesListParams{Limit: 10, Tag: &tag}); err != nil || len(none) != 0 {
		t.Fatalf("notes tagged cooking: %d, %v", len(none), err)
	}

	// One row, or the error that says there is none.
	text, err := NoteText(ctx, db, NoteTextParams{ID: "n1"})
	if err != nil || text.Body != "Lists around centres." {
		t.Fatalf("the note's text: %+v, %v", text, err)
	}
	if _, err := NoteText(ctx, db, NoteTextParams{ID: "nowhere"}); !errors.Is(err, owl.ErrNoRow) {
		t.Fatalf("a note that is not there: %v", err)
	}

	// The same function inside a transaction.
	err = db.Transaction(ctx, func(tx *owl.Tx) error {
		pinned, err := NotePin(ctx, tx, NotePinParams{ID: "n1"})
		if err == nil && !pinned.Pinned {
			t.Errorf("the note as pinned: %+v", pinned)
		}
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	if again, _ := NotesList(ctx, db, NotesListParams{Limit: 10}); len(again) != 1 || !again[0].Pinned {
		t.Fatalf("the note after the transaction: %+v", again)
	}

	// A select inside a select is a slice of structs in the row, and a
	// grouping has typed rows as any query has.
	if _, err := LinkInsert(ctx, db, LinkInsertParams{ID: "l1", Kind: "see", Source: "n1", Target: "n1"}); err != nil {
		t.Fatal(err)
	}
	whole, err := NoteGet(ctx, db, NoteGetParams{ID: "n1"})
	if err != nil {
		t.Fatal(err)
	}
	if len(whole.Path) != 1 || whole.Path[0].ID != "work" || whole.Path[0].Name != "Work" ||
		len(whole.Links) != 1 || whole.Links[0].Kind != "see" || whole.Links[0].Title != "Vector index design" ||
		len(whole.Checklist) != 1 || !whole.Checklist[0].Done {
		t.Fatalf("the whole note: %+v", whole)
	}
	tags, err := Tags(ctx, db)
	if err != nil || len(tags) != 2 || tags[0].N != 1 || tags[0].Tag == "" {
		t.Fatalf("the tags: %+v, %v", tags, err)
	}

	// What Owl refuses, by kind.
	_, err = UserUpsert(ctx, db, UserUpsertParams{ID: "eve", Name: "Eve", Email: "ada@notes.test"})
	if !owl.IsNotUnique(err) {
		t.Fatalf("a second user with the same email: %v", err)
	}
	_, err = NotebookInsert(ctx, db, NotebookInsertParams{ID: "lost", Name: "Lost", Owner: "nobody"})
	if !owl.IsMissingReference(err) {
		t.Fatalf("a notebook owned by no one: %v", err)
	}
	_, err = NotebookDelete(ctx, db, NotebookDeleteParams{ID: "owl"})
	if !owl.IsStillReferenced(err) {
		t.Fatalf("deleting a notebook that holds a note: %v", err)
	}
}

func TestVerifySaysWhenTheSchemaHasMovedOn(t *testing.T) {
	ctx := context.Background()
	moved := strings.Replace(schema(t), "  name: String,\n  email: String unique,", "  full_name: String,\n  email: String unique,", 1)
	if moved == schema(t) {
		t.Fatal("the schema was not changed for the test")
	}
	err := Verify(ctx, start(t, moved))
	if err == nil {
		t.Fatal("a renamed field passed Verify")
	}
	for _, name := range []string{"users", "user_upsert", "run owlgen again"} {
		if !strings.Contains(err.Error(), name) {
			t.Errorf("Verify does not mention %q:\n%v", name, err)
		}
	}
	t.Logf("what Verify says:\n%v", err)
}

// The file gives its queries as queries.oql has them, with no file read.
func TestTheQueriesAreThoseOfTheFile(t *testing.T) {
	file, err := owl.LoadQueries(root(t, "apps", "notes", "queries.oql"))
	if err != nil {
		t.Fatal(err)
	}
	queries := Queries()
	if len(queries) != len(file.Names()) || len(queries) == 0 {
		t.Fatalf("%d queries here, %d in queries.oql: run go generate again", len(queries), len(file.Names()))
	}
	for index, name := range file.Names() {
		text, _ := file.Get(name)
		if queries[index].Name != name || queries[index].Text != text {
			t.Errorf("query %d is %s here and %s in queries.oql, or its text has changed: run go generate again", index, queries[index].Name, name)
		}
	}
	// The slice is the caller's: changing it changes nothing here.
	queries[0].Text = ""
	if Queries()[0].Text == "" {
		t.Error("a change to the slice given reached the file's own table")
	}
}
