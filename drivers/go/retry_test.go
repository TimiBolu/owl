package owl_test

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// sent is one request as the transport saw it.
type sent struct {
	path string
	key  string
}

// wire is a transport that can lose things on the way. before runs ahead
// of a request and, by returning an error, keeps it from the server. lose
// says whether to drop the answer to a request the server has handled.
// hold says whether to keep such an answer back until the client has
// stopped waiting for it. try counts the requests to the same path, from 1.
type wire struct {
	next   http.RoundTripper
	before func(request *http.Request, try int) error
	lose   func(request *http.Request, try int) bool
	hold   func(request *http.Request, try int) bool

	mu   sync.Mutex
	seen []sent
}

var errLost = errors.New("the connection was lost")

func (w *wire) RoundTrip(request *http.Request) (*http.Response, error) {
	w.mu.Lock()
	try := 1
	for _, earlier := range w.seen {
		if earlier.path == request.URL.Path {
			try++
		}
	}
	w.seen = append(w.seen, sent{request.URL.Path, request.Header.Get("Idempotency-Key")})
	w.mu.Unlock()

	if w.before != nil {
		if err := w.before(request, try); err != nil {
			return nil, err
		}
	}
	response, err := w.next.RoundTrip(request)
	if err == nil && w.hold != nil && w.hold(request, try) {
		// The server has answered. The answer is kept here until the
		// request is called off, which the HTTP client's timeout does.
		<-request.Context().Done()
		response.Body.Close()
		return nil, context.Cause(request.Context())
	}
	if err == nil && w.lose != nil && w.lose(request, try) {
		response.Body.Close()
		return nil, errLost
	}
	return response, err
}

// to gives the requests sent to paths ending in suffix, in order.
func (w *wire) to(suffix string) []sent {
	w.mu.Lock()
	defer w.mu.Unlock()
	var matching []sent
	for _, request := range w.seen {
		if strings.HasSuffix(request.path, suffix) {
			matching = append(matching, request)
		}
	}
	return matching
}

// over gives a client for the same server as db whose requests go through
// a wire.
func over(db *owl.Client, w *wire, options ...owl.Option) *owl.Client {
	w.next = http.DefaultTransport
	options = append([]owl.Option{owl.WithToken(token), owl.WithHTTPClient(&http.Client{Transport: w})}, options...)
	return owl.New(clientAddress(db), options...)
}

// firstAnswerTo loses the answer to the first request to paths ending in
// suffix.
func firstAnswerTo(suffix string) func(*http.Request, int) bool {
	return func(request *http.Request, try int) bool {
		return try == 1 && strings.HasSuffix(request.URL.Path, suffix)
	}
}

func customerCount(t *testing.T, db *owl.Client) int64 {
	t.Helper()
	rows, err := db.Query(context.Background(), `customers.count()`, nil)
	if err != nil {
		t.Fatal(err)
	}
	return rows[0]["count"].(int64)
}

func TestAWriteWhoseAnswerIsLostIsMadeOnce(t *testing.T) {
	db, ctx := shop(t)

	// An insert: sent twice with one key, made once, and the ids of the
	// first answer come back.
	w := &wire{lose: firstAnswerTo("/v1/insert")}
	ids, err := over(db, w).Insert(ctx, "customers", []map[string]any{{"id": "c3", "name": "Cy", "email": "cy@x.org"}})
	if err != nil || len(ids) != 1 || ids[0] != "c3" {
		t.Fatalf("insert: %v %v", ids, err)
	}
	tries := w.to("/v1/insert")
	if len(tries) != 2 || tries[0].key == "" || tries[0].key != tries[1].key {
		t.Fatalf("insert tries: %v", tries)
	}
	if count := customerCount(t, db); count != 3 {
		t.Fatalf("%d customers", count)
	}

	// A statement that would add up if it ran twice.
	w = &wire{lose: firstAnswerTo("/v1/query")}
	lossy := over(db, w)
	rows, err := lossy.Query(ctx, `orders.where { .id == "o1" }.update { stock: .stock + 1 }`, nil)
	if err != nil || len(rows) != 1 {
		t.Fatalf("update: %v %v", rows, err)
	}
	tries = w.to("/v1/query")
	if len(tries) != 2 || tries[0].key == "" || tries[0].key != tries[1].key {
		t.Fatalf("update tries: %v", tries)
	}
	rows, err = db.Query(ctx, `orders.where { .id == "o1" }.select { stock }`, nil)
	if err != nil || rows[0]["stock"] != int64(11) {
		t.Fatalf("stock: %v %v", rows, err)
	}

	// The next call has a key of its own.
	if _, err := lossy.Query(ctx, `orders.count()`, nil); err != nil {
		t.Fatal(err)
	}
	tries = w.to("/v1/query")
	if len(tries) != 3 || tries[2].key == "" || tries[2].key == tries[0].key {
		t.Fatalf("keys: %v", tries)
	}
}

// The answer to a write is slower than the HTTP client's timeout: the
// server has made the write, and the client is told only that it waited
// too long. The write is sent again under the same key and is made once.
func TestAWriteThatTimedOutIsSentAgainAndMadeOnce(t *testing.T) {
	db, ctx := shop(t)
	const patience = time.Second

	var timedOut atomic.Int32
	w := &wire{next: http.DefaultTransport, hold: firstAnswerTo("/v1/query")}
	// The round trip as the HTTP client's caller sees it end.
	seen := roundTrip(func(request *http.Request) (*http.Response, error) {
		response, err := w.RoundTrip(request)
		if err != nil && errors.Is(request.Context().Err(), context.DeadlineExceeded) {
			timedOut.Add(1)
		}
		return response, err
	})
	slow := owl.New(clientAddress(db), owl.WithToken(token), owl.WithHTTPClient(&http.Client{Transport: seen, Timeout: patience}))

	began := time.Now()
	rows, err := slow.Query(ctx, `orders.where { .id == "o1" }.update { stock: .stock + 1 }`, nil)
	if err != nil || len(rows) != 1 {
		t.Fatalf("update: %v %v", rows, err)
	}
	// The first try ended because the timeout fired, and for no other
	// reason; the caller's own context was never done.
	if waited := time.Since(began); waited < patience {
		t.Fatalf("answered after %v, before the timeout of %v", waited, patience)
	}
	if timedOut.Load() == 0 || ctx.Err() != nil {
		t.Fatalf("%d tries timed out; the caller's context: %v", timedOut.Load(), ctx.Err())
	}
	// Sent again, and every try under the one key. A second try that
	// timed out as well on a loaded machine is another try, not a failure.
	tries := w.to("/v1/query")
	if len(tries) != int(timedOut.Load())+1 || len(tries) < 2 {
		t.Fatalf("%d tries, %d of them timed out: %v", len(tries), timedOut.Load(), tries)
	}
	for _, try := range tries {
		if try.key == "" || try.key != tries[0].key {
			t.Fatalf("keys: %v", tries)
		}
	}
	// Made once: the first answer is the one given, and the stock went
	// up by one.
	if rows[0]["stock"] != int64(11) {
		t.Fatalf("the answer given: %v", rows)
	}
	rows, err = db.Query(ctx, `orders.where { .id == "o1" }.select { stock }`, nil)
	if err != nil || rows[0]["stock"] != int64(11) {
		t.Fatalf("stock: %v %v", rows, err)
	}

	// With retries off the caller is told of the timeout, and the write,
	// which the server made, is not sent again.
	w = &wire{next: http.DefaultTransport, hold: firstAnswerTo("/v1/query")}
	once := owl.New(clientAddress(db), owl.WithToken(token), owl.WithWriteRetries(0),
		owl.WithHTTPClient(&http.Client{Transport: w, Timeout: 200 * time.Millisecond}))
	_, err = once.Query(ctx, `orders.where { .id == "o1" }.update { stock: .stock + 1 }`, nil)
	var timeout interface{ Timeout() bool }
	if !owl.IsUnreachable(err) || !errors.As(err, &timeout) || !timeout.Timeout() {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 1 {
		t.Fatalf("tries: %v", tries)
	}
	rows, err = db.Query(ctx, `orders.where { .id == "o1" }.select { stock }`, nil)
	if err != nil || rows[0]["stock"] != int64(12) {
		t.Fatalf("stock: %v %v", rows, err)
	}
}

// roundTrip is a function as a transport.
type roundTrip func(*http.Request) (*http.Response, error)

func (f roundTrip) RoundTrip(request *http.Request) (*http.Response, error) { return f(request) }

func TestWithRetriesOffALostAnswerIsAnError(t *testing.T) {
	db, ctx := shop(t)
	w := &wire{lose: firstAnswerTo("/v1/insert")}
	_, err := over(db, w, owl.WithWriteRetries(0)).Insert(ctx, "customers", []map[string]any{{"id": "c3", "name": "Cy", "email": "cy@x.org"}})
	if !owl.IsUnreachable(err) || !errors.Is(err, errLost) {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/insert"); len(tries) != 1 {
		t.Fatalf("tries: %v", tries)
	}

	// With nothing listening every try fails, and the last failure is
	// what the caller gets.
	w = &wire{before: func(*http.Request, int) error { return errLost }}
	_, err = over(db, w, owl.WithWriteRetries(1)).Query(ctx, `orders.count()`, nil)
	if !owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 2 || tries[0].key != tries[1].key {
		t.Fatalf("tries: %v", tries)
	}
}

func TestAnAnswerIsNeverSentAgain(t *testing.T) {
	// A failure the server reports.
	db, ctx := shop(t)
	w := &wire{}
	_, err := over(db, w).Query(ctx, `orders.where {`, nil)
	var failure *owl.Error
	if !errors.As(err, &failure) || failure.Code != "parse_error" {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 1 {
		t.Fatalf("tries: %v", tries)
	}

	// And one from something in between that might well pass if tried
	// again.
	var requests int
	busy := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		requests++
		http.Error(writer, "try later", http.StatusServiceUnavailable)
	}))
	defer busy.Close()
	_, err = owl.New(busy.URL).Insert(ctx, "customers", []map[string]any{{"id": "c3"}})
	if !errors.As(err, &failure) || failure.Status != http.StatusServiceUnavailable || requests != 1 {
		t.Fatalf("got %v after %d requests", err, requests)
	}
}

func TestACallerThatGaveUpIsNotRetried(t *testing.T) {
	db, _ := shop(t)
	ctx, cancel := context.WithCancel(context.Background())
	w := &wire{before: func(*http.Request, int) error {
		cancel()
		return errLost
	}}
	_, err := over(db, w).Query(ctx, `orders.count()`, nil)
	if owl.IsUnreachable(err) || !errors.Is(err, errLost) {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 1 {
		t.Fatalf("tries: %v", tries)
	}
}

// rollBack ends the transaction a commit request is for, behind the
// client's back, as the server does to one left idle.
func rollBack(t *testing.T, commit *http.Request) {
	t.Helper()
	address := strings.TrimSuffix(commit.URL.String(), "/commit") + "/rollback"
	request, err := http.NewRequest(http.MethodPost, address, strings.NewReader("{}"))
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Content-Type", "application/json")
	request.Header.Set("Authorization", "Bearer "+token)
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatal(err)
	}
	response.Body.Close()
	if response.StatusCode != http.StatusOK {
		t.Fatalf("rollback: %s", response.Status)
	}
}

func TestACommitThatGotNoAnswer(t *testing.T) {
	db, ctx := shop(t)
	add := func(id string) func(tx *owl.Tx) error {
		return func(tx *owl.Tx) error {
			_, err := tx.Insert(ctx, "customers", []map[string]any{{"id": id, "name": id, "email": id + "@x.org"}})
			return err
		}
	}

	// The commit was made and its answer lost: the second try is told so,
	// and the work is not run again.
	w := &wire{lose: firstAnswerTo("/commit")}
	runs := 0
	err := over(db, w).Transaction(ctx, func(tx *owl.Tx) error {
		runs++
		return add("c3")(tx)
	})
	commits := w.to("/commit")
	if err != nil || runs != 1 || len(commits) != 2 || commits[0].key == "" || commits[0].key != commits[1].key {
		t.Fatalf("err %v, %d runs, commits %v", err, runs, commits)
	}
	if count := customerCount(t, db); count != 3 {
		t.Fatalf("%d customers", count)
	}

	// The commit never arrived and the transaction is gone by the second
	// try: the server says it was not made, and Transaction runs the work
	// again.
	// Only the first commit sent over a wire is lost this way.
	neverArrives := func() func(*http.Request, int) error {
		lost := false
		return func(request *http.Request, try int) error {
			if !lost && strings.HasSuffix(request.URL.Path, "/commit") {
				lost = true
				rollBack(t, request)
				return errLost
			}
			return nil
		}
	}
	w = &wire{before: neverArrives()}
	runs = 0
	err = over(db, w).Transaction(ctx, func(tx *owl.Tx) error {
		runs++
		return add("c4")(tx)
	})
	if commits := w.to("/commit"); err != nil || runs != 2 || len(commits) != 3 {
		t.Fatalf("err %v, %d runs, commits %v", err, runs, commits)
	}
	if count := customerCount(t, db); count != 4 {
		t.Fatalf("%d customers", count)
	}

	// It counts as an attempt: with one allowed, the caller gets the
	// server's error.
	w = &wire{before: neverArrives()}
	err = over(db, w, owl.WithTransactionAttempts(1)).Transaction(ctx, add("c5"))
	var failure *owl.Error
	if !errors.As(err, &failure) || failure.Code != "no_such_transaction" {
		t.Fatalf("got %v", err)
	}

	// Commit by hand gives the server's error as it is.
	w = &wire{before: neverArrives()}
	tx, err := over(db, w).Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := add("c5")(tx); err != nil {
		t.Fatal(err)
	}
	err = tx.Commit(ctx)
	if !errors.As(err, &failure) || failure.Status != http.StatusNotFound || failure.Code != "no_such_transaction" || owl.IsConflict(err) {
		t.Fatalf("got %v", err)
	}
	if count := customerCount(t, db); count != 4 {
		t.Fatalf("%d customers", count)
	}

	// A transaction that was gone at the first try is not a commit that
	// got no answer, and the work is not run again.
	w = &wire{before: func(request *http.Request, try int) error {
		if strings.HasSuffix(request.URL.Path, "/commit") {
			rollBack(t, request)
		}
		return nil
	}}
	runs = 0
	err = over(db, w).Transaction(ctx, func(tx *owl.Tx) error {
		runs++
		return add("c5")(tx)
	})
	if !errors.As(err, &failure) || failure.Code != "no_such_transaction" || runs != 1 || len(w.to("/commit")) != 1 {
		t.Fatalf("err %v, %d runs", err, runs)
	}
}

func TestOnlyWritesThatCanBeRepeatedCarryAKey(t *testing.T) {
	db, ctx := shop(t)
	w := &wire{}
	watched := over(db, w)

	if err := watched.Script(ctx, `schema notes { id: String }`); err != nil {
		t.Fatal(err)
	}
	if _, err := watched.Insert(ctx, "notes", []map[string]any{{"id": "n1"}}); err != nil {
		t.Fatal(err)
	}
	if _, err := watched.Query(ctx, `notes.count()`, nil); err != nil {
		t.Fatal(err)
	}
	err := watched.Transaction(ctx, func(tx *owl.Tx) error {
		if _, err := tx.Insert(ctx, "notes", []map[string]any{{"id": "n2"}}); err != nil {
			return err
		}
		_, err := tx.Query(ctx, `notes.where { .id == "n2" }.delete`, nil)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	tx, err := watched.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if err := tx.Rollback(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := watched.Check(ctx, `notes.count()`); err != nil {
		t.Fatal(err)
	}

	// In the order sent: script, insert, query, begin, the two inside,
	// commit, begin, rollback, check.
	keyed := []bool{false, true, true, false, false, false, true, false, false, false}
	all := w.to("")
	if len(all) != len(keyed) {
		t.Fatalf("requests: %v", all)
	}
	keys := map[string]bool{}
	for index, request := range all {
		if (request.key != "") != keyed[index] {
			t.Errorf("%s: key %q", request.path, request.key)
		}
		if request.key != "" {
			if len(request.key) != 32 || keys[request.key] {
				t.Errorf("%s: key %q", request.path, request.key)
			}
			keys[request.key] = true
		}
	}
}

// The failures below need no server, so they run even where the server
// binary is missing.
func TestRetriesAgainstNothing(t *testing.T) {
	w := &wire{next: http.DefaultTransport, before: func(*http.Request, int) error { return errLost }}
	db := owl.New("http://127.0.0.1:1", owl.WithHTTPClient(&http.Client{Transport: w}))
	ctx := context.Background()

	if _, err := db.Query(ctx, `orders.count()`, nil); !owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 3 || tries[0].key != tries[1].key || tries[1].key != tries[2].key {
		t.Fatalf("tries: %v", tries)
	}
	// A script and the opening of a transaction are sent once.
	if err := db.Script(ctx, `schema x { id: String }`); !owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
	if _, err := db.Begin(ctx); !owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
	if len(w.to("/v1/script")) != 1 || len(w.to("/v1/transactions")) != 1 {
		t.Fatalf("requests: %v", w.to(""))
	}
}

func TestAReadOnlyQueryIsSentOnce(t *testing.T) {
	db, ctx := shop(t)

	// Its answer lost, it is not sent again and carries no key.
	w := &wire{lose: firstAnswerTo("/v1/query")}
	lossy := over(db, w)
	_, err := lossy.Query(ctx, `orders.count()`, nil, owl.ReadOnly())
	if !owl.IsUnreachable(err) || !errors.Is(err, errLost) {
		t.Fatalf("got %v", err)
	}
	if tries := w.to("/v1/query"); len(tries) != 1 || tries[0].key != "" {
		t.Fatalf("tries: %v", tries)
	}

	// One that arrives is answered as any other, by each way of asking.
	if rows, err := lossy.Query(ctx, `orders.count()`, nil, owl.ReadOnly()); err != nil || len(rows) != 1 {
		t.Fatalf("read only: %v %v", rows, err)
	}
	if rows, err := lossy.QueryRaw(ctx, `orders.count()`, nil, owl.ReadOnly()); err != nil || len(rows) != 1 {
		t.Fatalf("read only: %v %v", rows, err)
	}
	var counts []map[string]any
	if err := lossy.QueryInto(ctx, &counts, `orders.count()`, nil, owl.ReadOnly()); err != nil || len(counts) != 1 {
		t.Fatalf("read only: %v %v", counts, err)
	}
	// The same query without the mark carries a key.
	if _, err := lossy.Query(ctx, `orders.count()`, nil); err != nil {
		t.Fatal(err)
	}
	tries := w.to("/v1/query")
	if len(tries) != 5 || tries[1].key != "" || tries[2].key != "" || tries[3].key != "" || tries[4].key == "" {
		t.Fatalf("tries: %v", tries)
	}
}
