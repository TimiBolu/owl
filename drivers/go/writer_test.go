package owl_test

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"sync"
	"testing"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// Following the writer of a database kept in an object store. The servers
// here are stand-ins that answer as an owl-server does: one that was the
// writer and refuses, one that only knows who the writer is, and the
// writer itself.

// reply is one answer of a stand-in: a status and a JSON body.
type reply struct {
	status int
	body   any
}

// standIn answers each request with what answers holds for its method and
// path, such as "POST /v1/insert", and keeps the requests it saw.
type standIn struct {
	url string

	mu       sync.Mutex
	answers  map[string]reply
	requests []string
	keys     []string
}

func newStandIn(t *testing.T, answers map[string]reply) *standIn {
	t.Helper()
	if answers == nil {
		answers = map[string]reply{}
	}
	server := &standIn{answers: answers}
	listening := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		asked := r.Method + " " + r.URL.EscapedPath()
		server.mu.Lock()
		server.requests = append(server.requests, asked)
		server.keys = append(server.keys, r.Header.Get("Idempotency-Key"))
		answer, known := server.answers[asked]
		server.mu.Unlock()
		if !known {
			answer = reply{404, map[string]any{"error": map[string]any{"code": "not_found", "message": "nothing here"}}}
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(answer.status)
		_ = json.NewEncoder(w).Encode(answer.body)
	}))
	t.Cleanup(listening.Close)
	server.url = listening.URL
	return server
}

// answer sets what the stand-in says to one method and path.
func (s *standIn) answer(asked string, with reply) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.answers[asked] = with
}

// seen gives the requests the stand-in has had, in order.
func (s *standIn) seen() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]string(nil), s.requests...)
}

// lapsed is the refusal of a server that was the writer and no longer is.
var lapsed = reply{503, map[string]any{"error": map[string]any{"code": "lease_lapsed", "message": "this server is no longer the writer"}}}

// inserted is the writer's answer to an insert.
var inserted = reply{200, map[string]any{"ids": []string{"a"}, "lsn": 8}}

// names is a server's answer that the writer is at address.
func names(address string) reply {
	return reply{200, map[string]any{"writer": 2, "address": address, "lease_ms": 10000, "beat": 1, "publication": 3, "commit": 7}}
}

type note struct {
	ID string `json:"id"`
}

// refusedAsLapsed fails the test unless err is the lease_lapsed refusal.
func refusedAsLapsed(t *testing.T, err error) {
	t.Helper()
	var failure *owl.Error
	if !errors.As(err, &failure) || failure.Code != "lease_lapsed" || failure.Status != 503 {
		t.Fatalf("the error is %v, not the lease_lapsed refusal", err)
	}
}

func TestAWriteRefusedByTheOldWriterGoesToTheNewOne(t *testing.T) {
	ctx := context.Background()
	fresh := newStandIn(t, map[string]reply{"POST /v1/insert": inserted})
	old := newStandIn(t, map[string]reply{"POST /v1/insert": lapsed, "GET /v1/writer": names(fresh.url)})
	db := owl.New(old.url, owl.WithToken(token))

	ids, err := db.Insert(ctx, "notes", []note{{ID: "a"}})
	if err != nil || !reflect.DeepEqual(ids, []string{"a"}) {
		t.Fatalf("the insert gave %v, %v", ids, err)
	}
	if db.Address() != fresh.url {
		t.Fatalf("the client talks to %s, not the new writer at %s", db.Address(), fresh.url)
	}
	// The new writer was sent the request under the key the old one saw.
	if old.keys[0] == "" || fresh.keys[0] != old.keys[0] {
		t.Fatalf("the keys were %q and then %q", old.keys[0], fresh.keys[0])
	}
	if db.LastLSN() != 8 {
		t.Fatalf("the last commit seen is %d, not 8", db.LastLSN())
	}
	// From here on the old server is not asked at all.
	before := len(old.seen())
	if _, err := db.Insert(ctx, "notes", []note{{ID: "a"}}); err != nil {
		t.Fatal(err)
	}
	if len(old.seen()) != before {
		t.Fatalf("the old server was asked again: %v", old.seen()[before:])
	}
}

func TestTheRefusalIsReturnedWhenNobodyNamesAnotherWriter(t *testing.T) {
	old := newStandIn(t, map[string]reply{"POST /v1/insert": lapsed})
	old.answer("GET /v1/writer", names(old.url))
	db := owl.New(old.url, owl.WithToken(token))

	_, err := db.Insert(context.Background(), "notes", []note{{ID: "a"}})
	refusedAsLapsed(t, err)
	if db.Address() != old.url {
		t.Fatalf("the client moved to %s", db.Address())
	}
}

func TestFollowingCanBeTurnedOff(t *testing.T) {
	ctx := context.Background()
	fresh := newStandIn(t, map[string]reply{"POST /v1/insert": inserted})
	old := newStandIn(t, map[string]reply{"POST /v1/insert": lapsed, "GET /v1/writer": names(fresh.url)})
	db := owl.New(old.url, owl.WithToken(token), owl.WithFollowWriter(false))

	_, err := db.Insert(ctx, "notes", []note{{ID: "a"}})
	refusedAsLapsed(t, err)
	if len(fresh.seen()) != 0 {
		t.Fatalf("the new writer was asked: %v", fresh.seen())
	}
	// Asked to, the client still finds the writer and goes there.
	if !db.FindWriter(ctx) || db.Address() != fresh.url {
		t.Fatalf("FindWriter left the client at %s", db.Address())
	}
	if db.FindWriter(ctx) {
		t.Fatal("FindWriter says the client moved when the writer is where it was")
	}
}

func TestAStatementInATransactionDoesNotMove(t *testing.T) {
	ctx := context.Background()
	fresh := newStandIn(t, nil)
	old := newStandIn(t, map[string]reply{
		"POST /v1/transactions":          {200, map[string]any{"transaction": 4}},
		"POST /v1/query":                 lapsed,
		"POST /v1/transactions/4/commit": lapsed,
		"GET /v1/writer":                 names(fresh.url),
	})
	db := owl.New(old.url, owl.WithToken(token))

	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	_, err = tx.Query(ctx, "notes", nil)
	refusedAsLapsed(t, err)
	refusedAsLapsed(t, tx.Commit(ctx))
	if len(fresh.seen()) != 0 || db.Address() != old.url {
		t.Fatalf("the client went to the new writer: %v", fresh.seen())
	}
}

func TestWhenTheWriterIsGoneAnotherServerSaysWhoIs(t *testing.T) {
	ctx := context.Background()
	fresh := newStandIn(t, map[string]reply{
		"POST /v1/insert": inserted,
		"POST /v1/query":  {200, map[string]any{"rows": []note{{ID: "a"}}}},
	})
	reader := newStandIn(t, map[string]reply{"GET /v1/writer": names(fresh.url)})
	gone := "http://" + freeAddress(t)
	client := func() *owl.Client {
		return owl.New(gone, owl.WithToken(token), owl.WithServers(reader.url), owl.WithWriteRetries(0))
	}

	// A read writes nothing, so it is asked of the new writer at once.
	db := client()
	rows, err := db.Query(ctx, "notes", nil, owl.ReadOnly())
	if err != nil || len(rows) != 1 || rows[0]["id"] != "a" {
		t.Fatalf("the read gave %v, %v", rows, err)
	}
	if db.Address() != fresh.url {
		t.Fatalf("the client talks to %s, not the new writer at %s", db.Address(), fresh.url)
	}

	// A write with a key goes there too, under the same key: the key is
	// kept with the write, so the new writer makes it once whether or not
	// the old one did.
	db = client()
	ids, err := db.Insert(ctx, "notes", []note{{ID: "a"}})
	if err != nil || !reflect.DeepEqual(ids, []string{"a"}) {
		t.Fatalf("the insert gave %v, %v", ids, err)
	}
	if seen := fresh.seen(); !reflect.DeepEqual(seen, []string{"POST /v1/query", "POST /v1/insert"}) {
		t.Fatalf("the new writer was asked %v", seen)
	}
	if fresh.keys[1] == "" {
		t.Fatal("the insert reached the new writer without a key")
	}

	// A script has no key, and may have been run: it is not sent again.
	// The client has moved, so the next request is.
	db = client()
	if err := db.Script(ctx, "schema notes { id: String }"); !owl.IsUnreachable(err) {
		t.Fatalf("the error is %v, not the server being unreachable", err)
	}
	if db.Address() != fresh.url {
		t.Fatalf("the client talks to %s, not the new writer at %s", db.Address(), fresh.url)
	}
	if seen := fresh.seen(); len(seen) != 2 {
		t.Fatalf("the new writer was asked %v", seen)
	}
}

func TestANamedDatabaseIsAskedForUnderItsName(t *testing.T) {
	ctx := context.Background()
	fresh := newStandIn(t, map[string]reply{
		"POST /v1/db/shop%201/insert": inserted,
		"GET /v1/db":                  {200, map[string]any{"databases": []map[string]any{{"name": "shop 1", "open": true}}}},
		"PUT /v1/db/shop%202":         {200, map[string]any{"name": "shop 2", "created": true}},
		"DELETE /v1/db/shop%202":      {200, map[string]any{"name": "shop 2", "deleted": true}},
	})
	old := newStandIn(t, map[string]reply{
		"POST /v1/db/shop%201/insert": lapsed,
		"GET /v1/db/shop%201/writer":  names(fresh.url),
	})
	db := owl.New(old.url, owl.WithToken(token), owl.WithDatabase("shop 1"))

	ids, err := db.Insert(ctx, "notes", []note{{ID: "a"}})
	if err != nil || !reflect.DeepEqual(ids, []string{"a"}) {
		t.Fatalf("the insert gave %v, %v", ids, err)
	}
	if seen := fresh.seen(); !reflect.DeepEqual(seen, []string{"POST /v1/db/shop%201/insert"}) {
		t.Fatalf("the new writer was asked %v", seen)
	}

	// The server's databases are asked about under no database's name.
	databases, err := db.Databases(ctx)
	if err != nil || !reflect.DeepEqual(databases, []owl.Database{{Name: "shop 1", Open: true}}) {
		t.Fatalf("the databases are %v, %v", databases, err)
	}
	if created, err := db.CreateDatabase(ctx, "shop 2"); err != nil || !created {
		t.Fatalf("making a database gave %v, %v", created, err)
	}
	if err := db.DeleteDatabase(ctx, "shop 2"); err != nil {
		t.Fatal(err)
	}
}
