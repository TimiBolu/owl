package owl_test

import (
	"context"
	"fmt"
	"net/http"
	"reflect"
	"sort"
	"testing"
	"time"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// Following the writer through a take-over, with real servers. A writer
// and a standby share a directory that stands for the object store. The
// writer is stopped, the standby takes the database over, and the client
// is expected to find it and lose nothing it was told was written.

const notesSchema = `schema notes { id: String, n: Integer }`

// numbered is one document of notes.
type numbered struct {
	ID string `json:"id"`
	N  int    `json:"n"`
}

// numberedNote is the note numbered n, with its id given: "n0", "n1", ...
func numberedNote(n int) []numbered {
	return []numbered{{ID: fmt.Sprintf("n%d", n), N: n}}
}

// pairClient is a client made for the writer of servers that knows of the
// standby, over a database that holds the notes schema.
func pairClient(t *testing.T, servers *pair, options ...owl.Option) *owl.Client {
	t.Helper()
	options = append([]owl.Option{
		owl.WithToken(token),
		owl.WithHTTPClient(&http.Client{Timeout: 3 * time.Second}),
		owl.WithServers(servers.standby),
	}, options...)
	db := owl.New(servers.writer, options...)
	if err := db.Script(context.Background(), notesSchema); err != nil {
		t.Fatal(err)
	}
	return db
}

// at fails the test unless the client talks to the server at address.
func at(t *testing.T, db *owl.Client, address string) {
	t.Helper()
	if db.Address() != address {
		t.Fatalf("the client talks to %s, not %s", db.Address(), address)
	}
}

// numbers gives n of every note, in order of n.
func numbers(t *testing.T, db *owl.Client) []int {
	t.Helper()
	var notes []numbered
	if err := db.QueryInto(context.Background(), &notes, `notes.sort{n}`, nil); err != nil {
		t.Fatal(err)
	}
	seen := make([]int, len(notes))
	for index, note := range notes {
		seen[index] = note.N
	}
	return seen
}

func TestWritesGoOnAfterTheWriterDies(t *testing.T) {
	ctx := context.Background()
	servers := startPair(t)
	db := pairClient(t, servers)
	var written []string
	insert := func(n int) error {
		ids, err := db.Insert(ctx, "notes", numberedNote(n))
		written = append(written, ids...)
		return err
	}
	for n := 0; n < 20; n++ {
		if err := insert(n); err != nil {
			t.Fatal(err)
		}
	}

	servers.stop()
	// Until the standby has taken over there is no writer to find, and
	// the client says so. After it, the same call lands on the new one.
	deadline := time.Now().Add(30 * time.Second)
	for {
		err := insert(20)
		if err == nil {
			break
		}
		if !owl.IsUnreachable(err) {
			t.Fatalf("the insert failed with %v, not for a server that did not answer", err)
		}
		if time.Now().After(deadline) {
			t.Fatal("no writer was found in 30 seconds")
		}
		time.Sleep(200 * time.Millisecond)
	}
	at(t, db, servers.standby)
	for n := 21; n < 40; n++ {
		if err := insert(n); err != nil {
			t.Fatal(err)
		}
	}

	var notes []numbered
	if err := db.QueryInto(ctx, &notes, `notes.sort{n}`, nil); err != nil {
		t.Fatal(err)
	}
	var seen []int
	var ids []string
	for _, note := range notes {
		seen = append(seen, note.N)
		ids = append(ids, note.ID)
	}
	want := make([]int, 40)
	for n := range want {
		want[n] = n
	}
	if !reflect.DeepEqual(seen, want) {
		t.Fatalf("the notes are numbered %v, not 0 to 39", seen)
	}
	sort.Strings(ids)
	sort.Strings(written)
	if !reflect.DeepEqual(ids, written) {
		t.Fatalf("the notes are %v, and the client was told of %v", ids, written)
	}
}

func TestAWriterReplacedWhileItWasHaltedSendsTheClientOn(t *testing.T) {
	ctx := context.Background()
	servers := startPair(t)
	db := pairClient(t, servers)
	if _, err := db.Insert(ctx, "notes", numberedNote(0)); err != nil {
		t.Fatal(err)
	}

	servers.halt()
	servers.takenOver()
	servers.resume()
	// The old writer is running again and is no longer the writer: it
	// refuses, or has gone. Either way the write is not the caller's to
	// send again.
	if _, err := db.Insert(ctx, "notes", numberedNote(1)); err != nil {
		t.Fatal(err)
	}
	at(t, db, servers.standby)
	if seen := numbers(t, db); !reflect.DeepEqual(seen, []int{0, 1}) {
		t.Fatalf("the notes are numbered %v, not 0 and 1", seen)
	}
}

func TestATransactionIsRunOnTheNewWriter(t *testing.T) {
	ctx := context.Background()
	servers := startPair(t)
	db := pairClient(t, servers)
	servers.halt()
	servers.takenOver()
	servers.resume()

	err := db.Transaction(ctx, func(tx *owl.Tx) error {
		_, err := tx.Insert(ctx, "notes", numberedNote(7))
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	at(t, db, servers.standby)
	if seen := numbers(t, db); !reflect.DeepEqual(seen, []int{7}) {
		t.Fatalf("the notes are numbered %v, not 7 alone", seen)
	}
}

func TestAClientToldNotToFollowStaysWhereItIs(t *testing.T) {
	ctx := context.Background()
	servers := startPair(t)
	db := pairClient(t, servers, owl.WithFollowWriter(false))
	servers.stop()
	servers.takenOver()

	if _, err := db.Insert(ctx, "notes", numberedNote(1)); !owl.IsUnreachable(err) {
		t.Fatalf("the insert gave %v, not the error for a server that did not answer", err)
	}
	at(t, db, servers.writer)
	if !db.FindWriter(ctx) {
		t.Fatal("FindWriter did not move the client")
	}
	at(t, db, servers.standby)
	if ids, err := db.Insert(ctx, "notes", numberedNote(1)); err != nil || len(ids) != 1 {
		t.Fatalf("the insert gave %v, %v", ids, err)
	}
}
