package owl_test

import (
	"context"
	"errors"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// serve runs an owl-server with these options besides its address and the
// token, and gives a client for it once it answers. If the server stops
// before it answers, serve gives nil and what the server said.
func serve(t *testing.T, options ...string) (*owl.Client, string) {
	t.Helper()
	address := freeAddress(t)
	said, err := os.CreateTemp(t.TempDir(), "server-*.log")
	if err != nil {
		t.Fatal(err)
	}
	defer said.Close()
	server := exec.Command(serverBinary(t), append([]string{"--listen", address, "--token", token}, options...)...)
	server.Stdout, server.Stderr = said, said
	if err := server.Start(); err != nil {
		t.Fatal(err)
	}
	stopped := make(chan struct{})
	go func() {
		_ = server.Wait()
		close(stopped)
	}()
	t.Cleanup(func() {
		_ = server.Process.Kill()
		<-stopped
	})
	log := func() string {
		text, _ := os.ReadFile(said.Name())
		return string(text)
	}

	client := owl.New("http://"+address, owl.WithToken(token))
	for deadline := time.Now().Add(30 * time.Second); client.Ping(context.Background()) != nil; {
		select {
		case <-stopped:
			return nil, log()
		case <-time.After(20 * time.Millisecond):
		}
		if time.Now().After(deadline) {
			t.Fatalf("owl-server did not come up:\n%s", log())
		}
	}
	return client, ""
}

// A writer and a reader of one database in an object store, here a
// directory. What a client wrote through the writer it reads from the
// reader by asking for the commit its write was given: the reader answers
// with the write in it, or says it is not there yet and is asked again.
func TestAReaderGivesAClientItsOwnWrite(t *testing.T) {
	ctx := context.Background()
	objects := t.TempDir()
	shared := []string{"--objects-dir", objects, "--replicate-wal", "--max-gib", "1"}

	writer, said := serve(t, append([]string{"--data", filepath.Join(t.TempDir(), "db.owl"), "--checkpoint-seconds", "1"}, shared...)...)
	if writer == nil {
		t.Fatalf("the writer did not start:\n%s", said)
	}
	if err := writer.Script(ctx, `schema customers { id: String, name: String, email: String unique }`); err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Insert(ctx, "customers", []map[string]any{{"id": "c1", "name": "Ada", "email": "ada@x.org"}}); err != nil {
		t.Fatal(err)
	}

	// A reader starts from a publication, and the writer makes its first
	// at its first checkpoint, a second or so from now. Until then a
	// reader stops as soon as it is started, so it is started again.
	var reader *owl.Client
	starts := 0
	for deadline := time.Now().Add(30 * time.Second); reader == nil; time.Sleep(200 * time.Millisecond) {
		starts++
		reader, said = serve(t, append([]string{"--data", filepath.Join(t.TempDir(), "db.owl"), "--read-only", "--refresh-seconds", "1"}, shared...)...)
		if reader == nil && time.Now().After(deadline) {
			t.Fatalf("no reader started within 30 seconds of the writer's first write. The last one said:\n%s", said)
		}
	}

	t.Logf("the reader started at try %d", starts)

	// Several writes, each read back from the reader at once. The reader
	// is asked for the commit the write was given, and asked again for
	// as long as it says it has not reached it.
	for _, customer := range []map[string]any{
		{"id": "c2", "name": "Bo", "email": "bo@x.org"},
		{"id": "c3", "name": "Cy", "email": "cy@x.org"},
		{"id": "c4", "name": "Di", "email": "di@x.org"},
	} {
		before := writer.LastLSN()
		if _, err := writer.Insert(ctx, "customers", []map[string]any{customer}); err != nil {
			t.Fatal(err)
		}
		wrote := writer.LastLSN()
		if wrote <= before {
			t.Fatalf("the write was given commit %d, after %d", wrote, before)
		}

		var rows []owl.Row
		asked := 0
		for deadline := time.Now().Add(20 * time.Second); ; time.Sleep(50 * time.Millisecond) {
			var err error
			asked++
			rows, err = reader.Query(ctx, `customers.where { .id == $id }.select { id, name }`, owl.Params{"id": customer["id"]},
				owl.ReadOnly(), owl.MinLSN(wrote))
			if err == nil {
				break
			}
			if !owl.IsStale(err) {
				t.Fatalf("the reader, asked for commit %d: %v", wrote, err)
			}
			if time.Now().After(deadline) {
				t.Fatalf("the reader had not reached commit %d after 20 seconds and %d askings: %v", wrote, asked, err)
			}
		}
		// An answer given at that commit holds the write: no asking
		// again because the row was not there yet.
		if len(rows) != 1 || rows[0]["id"] != customer["id"] || rows[0]["name"] != customer["name"] {
			t.Fatalf("%v read from the reader at commit %d, asked %d times: %v", customer["id"], wrote, asked, rows)
		}
		t.Logf("%v, commit %d: the reader had it at asking %d", customer["id"], wrote, asked)
	}

	// A reader takes no writes: not a statement, and not an insert.
	var failure *owl.Error
	_, err := reader.Query(ctx, `customers.where { .id == "c1" }.update { name: "Eve" }`, nil)
	if !errors.As(err, &failure) || failure.Code != "read_only" || failure.Status != http.StatusForbidden {
		t.Fatalf("a statement that writes, sent to the reader: %v", err)
	}
	_, err = reader.Insert(ctx, "customers", []map[string]any{{"id": "c9", "name": "Zed", "email": "zed@x.org"}})
	if !errors.As(err, &failure) || failure.Code != "read_only" || failure.Status != http.StatusForbidden {
		t.Fatalf("an insert sent to the reader: %v", err)
	}
	// And nothing of them is in the database, asked of the writer.
	rows, err := writer.Query(ctx, `customers.sort { .id }.select { id, name }`, nil)
	if err != nil || len(rows) != 4 || rows[0]["name"] != "Ada" {
		t.Fatalf("the customers after the refused writes: %v %v", rows, err)
	}
}
