// Package owl is a client for owl-server.
//
// A Client is safe for use by many goroutines and holds no connection
// state of its own: every call is one HTTP request.
//
//	db := owl.New("http://127.0.0.1:7878", owl.WithToken(token))
//
//	var orders []Order
//	err := db.QueryInto(ctx, &orders,
//		`orders.where { .customer == $who && .total >= $least }`,
//		owl.Params{"who": "c1", "least": 100})
//
// Values belong in parameters. A parameter is never read as OQL, whatever
// it contains.
//
// Rows come back from Query as maps, which is convenient and loses the
// order of a row's fields. QueryRaw gives each row as the JSON the server
// wrote, with its fields in the order the statement asked for them.
//
// A statement run on the client is its own commit and is atomic by itself:
// `update { stock: .stock - 1 }` from two callers takes two off. To make
// several statements one step, use Transaction, which runs a function and
// commits what it did, running it again if another commit got there first.
//
// A statement or insert outside a transaction, and a commit, is sent with
// a key that names it, and the server makes a write with a key once
// however many times it arrives. So when such a request gets no answer the
// client sends it again: see WithWriteRetries. A query marked ReadOnly is
// sent once, with no key.
//
// Every answer outside a transaction, and a commit's, carries the number
// of the database's last commit. The client keeps the highest it has seen,
// LastLSN, and MinLSN asks another server, a replica, to answer only once
// it has reached that commit.
//
// A database kept in an object store has one writer, and a standby takes
// its place when it stops. Given the other servers with WithServers, the
// client asks who the writer is now when its own server refuses a request
// for no longer being the writer, or cannot be reached, and goes there:
// see FindWriter.
package owl

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// Params are the values of a query's $name parameters.
type Params map[string]any

// Row is one result row: field names to values. A whole number is an
// int64, any other number a float64, a timestamp RFC 3339 text, and a
// reference the id of the document it points at.
type Row map[string]any

// Unreachable is the Code of an Error for a server that did not answer.
const Unreachable = "owl_unreachable"

// Error is a failure reported by the server, or the server not answering
// at all.
type Error struct {
	// Status is the HTTP status of the response. It is 0 when the server
	// could not be reached.
	Status int
	// Code says what kind of failure it is: "conflict", "rejected",
	// "parse_error", "invalid_request", "read_only", "over_budget",
	// "no_such_transaction", "stale_replica", "lease_lapsed",
	// "unauthorized", "not_found" or "internal" from the server, or
	// Unreachable.
	Code string
	// Message is the server's account of it.
	Message string
	// Problem is the server's "problem" for a statement it refused: the
	// same failure as data, with where it is and which names do exist. It
	// is the JSON as the server sent it, and nil when there was none.
	Problem json.RawMessage

	cause error
}

func (e *Error) Error() string {
	return fmt.Sprintf("owl: %s (%s)", e.Message, e.Code)
}

// Unwrap gives the network error behind a server that did not answer.
func (e *Error) Unwrap() error { return e.cause }

// IsConflict reports whether err is a commit refused because another
// commit changed a document the transaction wrote. Nothing was applied,
// and running the transaction again from the start is the remedy.
func IsConflict(err error) bool {
	var failure *Error
	return errors.As(err, &failure) && failure.Code == "conflict"
}

// IsStale reports whether err is a server refusing a query sent with
// MinLSN because it has not reached that commit yet. Nothing was run. The
// client does not send it again by itself: ask again a little later, or
// ask the server that took the write.
func IsStale(err error) bool {
	var failure *Error
	return errors.As(err, &failure) && failure.Code == "stale_replica"
}

// IsUnreachable reports whether err is the server not answering: nothing
// listening at the address, a connection dropped, a timeout. Whether the
// request was applied is then not known. A statement or insert outside a
// transaction, and a commit, has by then been sent again as
// WithWriteRetries allows; a query marked ReadOnly has not.
func IsUnreachable(err error) bool {
	var failure *Error
	return errors.As(err, &failure) && failure.Code == Unreachable
}

// place is one server: its address, without a slash at its end.
type place struct {
	url string
}

// Client talks to one owl-server.
type Client struct {
	// place is the server the client talks to now. moving is held while
	// the client asks who the writer is and goes there.
	place  atomic.Pointer[place]
	moving sync.Mutex
	// database is "/v1/db/{name}" for a client of a named database, and
	// empty otherwise.
	database string
	// servers are the other servers that can say who the writer is.
	servers  []string
	follow   bool
	token    string
	http     *http.Client
	attempts int
	retries  int
	// lsn is the highest commit number seen in an answer.
	lsn atomic.Uint64
}

// Option adjusts a Client.
type Option func(*Client)

// WithToken sends token as the bearer token on every request.
func WithToken(token string) Option {
	return func(c *Client) { c.token = token }
}

// WithHTTPClient uses client for requests, for its timeouts, transport or
// connection pool.
func WithHTTPClient(client *http.Client) Option {
	return func(c *Client) { c.http = client }
}

// WithTransactionAttempts sets how many times Transaction runs its
// function before giving up on a conflict. The default is 16.
func WithTransactionAttempts(attempts int) Option {
	return func(c *Client) {
		if attempts > 0 {
			c.attempts = attempts
		}
	}
}

// WithWriteRetries sets how many more times a request that got no answer
// is sent: one whose connection was refused, reset or closed early, or
// that ran into the HTTP client's timeout. The default is 2, after pauses
// of about 50 and 200 milliseconds, and 0 turns it off.
//
// It covers a statement or insert outside a transaction, and a commit. A
// query marked ReadOnly is left out: it is sent once, with no key, since
// the server does not keep the answer to a read and sending one again
// would only run it again. A query not so marked may write for all the
// client can tell, so it is covered. Each request covered is sent with an Idempotency-Key header that is new for the call and
// the same on every try, and the server makes a write with a key once and
// gives the first answer again, so a write whose answer was lost is not
// made twice. An answer from the server, whatever its status, is never
// sent again, and neither is anything once the caller's context is done.
func WithWriteRetries(retries int) Option {
	return func(c *Client) { c.retries = max(retries, 0) }
}

// WithDatabase names one database of a server that holds many: every
// request then goes to /v1/db/{name}/... Without it, or with an empty
// name, the client talks to the server's own database.
func WithDatabase(name string) Option {
	return func(c *Client) {
		c.database = ""
		if name != "" {
			c.database = "/v1/db/" + url.PathEscape(name)
		}
	}
}

// WithServers gives the addresses of the other servers of a database kept
// in an object store: its standby and its readers. When the server the
// client was made for stops being the writer, the client asks them who the
// writer is now and goes there: see FindWriter.
func WithServers(addresses ...string) Option {
	return func(c *Client) {
		c.servers = make([]string, len(addresses))
		for index, address := range addresses {
			c.servers[index] = strings.TrimRight(address, "/")
		}
	}
}

// WithFollowWriter says whether the client goes to the new writer by
// itself when its server refuses a request for no longer being the
// writer, or cannot be reached. The default is true. FindWriter works
// either way.
func WithFollowWriter(follow bool) Option {
	return func(c *Client) { c.follow = follow }
}

// New returns a client for the server at address, such as
// "http://127.0.0.1:7878".
func New(address string, options ...Option) *Client {
	client := &Client{
		follow:   true,
		http:     http.DefaultClient,
		attempts: 16,
		retries:  2,
	}
	client.place.Store(&place{url: strings.TrimRight(address, "/")})
	for _, option := range options {
		option(client)
	}
	return client
}

// Address is the address of the server the client talks to now. It is the
// one the client was made with until the client follows the writer to
// another.
func (c *Client) Address() string { return c.place.Load().url }

// Ping reports whether the server is reachable and answering.
func (c *Client) Ping(ctx context.Context) error {
	return c.call(ctx, http.MethodGet, "/v1/health", nil, nil, how{})
}

// Health is what the server says of itself.
type Health struct {
	Status  string `json:"status"`
	Version string `json:"version"`
}

// Health asks the server whether it is up and which version it is. It
// needs no token.
func (c *Client) Health(ctx context.Context) (Health, error) {
	var health Health
	err := c.call(ctx, http.MethodGet, "/v1/health", nil, &health, how{})
	return health, err
}

// QueryOption limits what one query may do.
type QueryOption func(map[string]any)

// ReadOnly has the server refuse the statement if it would write. Outside
// a transaction such a query is sent once and never again: see
// WithWriteRetries.
func ReadOnly() QueryOption {
	return func(fields map[string]any) { fields["read_only"] = true }
}

// MaxMs stops the statement if it runs for longer than this many
// milliseconds.
func MaxMs(milliseconds int) QueryOption {
	return func(fields map[string]any) { fields["max_ms"] = milliseconds }
}

// MaxRows stops the statement if it handles more than this many rows.
func MaxRows(rows int) QueryOption {
	return func(fields map[string]any) { fields["max_rows"] = rows }
}

// MinLSN has the server answer only if it has reached commit number lsn,
// and refuse otherwise with an error for which IsStale holds. Give it the
// LastLSN of the client that wrote, to read from a replica an answer that
// holds the write.
func MinLSN(lsn uint64) QueryOption {
	return func(fields map[string]any) { fields["min_lsn"] = lsn }
}

// LastLSN is the highest commit number the client has seen in an answer:
// that of the database's last commit when a statement or insert outside a
// transaction, or a commit, was answered. A write's own commit is that one
// or an earlier one. It is 0 before any such answer.
func (c *Client) LastLSN() uint64 { return c.lsn.Load() }

// saw keeps lsn if it is the highest seen.
func (c *Client) saw(lsn uint64) {
	for {
		highest := c.lsn.Load()
		if lsn <= highest || c.lsn.CompareAndSwap(highest, lsn) {
			return
		}
	}
}

// Query runs one OQL statement and returns its rows.
func (c *Client) Query(ctx context.Context, query string, params Params, options ...QueryOption) ([]Row, error) {
	return c.query(ctx, 0, query, params, options)
}

// QueryRaw runs one OQL statement and returns each row as the JSON the
// server wrote, with its fields in the order the statement asked for them.
// Use it to pass rows on unchanged, or to decode a row yourself.
func (c *Client) QueryRaw(ctx context.Context, query string, params Params, options ...QueryOption) ([]json.RawMessage, error) {
	return c.queryRaw(ctx, 0, query, params, options)
}

// QueryInto runs one OQL statement and decodes its rows into dest, which
// must point to a slice. Fields are matched to struct fields by their
// `json` tags.
func (c *Client) QueryInto(ctx context.Context, dest any, query string, params Params, options ...QueryOption) error {
	return c.queryInto(ctx, 0, dest, query, params, options)
}

// Insert adds documents to a collection in one commit: all of them or, if
// any is refused, none. documents is a slice of structs or maps, encoded
// as JSON. A reference is given as the id it points at and a timestamp as
// RFC 3339 text or a time.Time. It returns the ids of the documents
// inserted.
func (c *Client) Insert(ctx context.Context, collection string, documents any) ([]string, error) {
	return c.insert(ctx, 0, collection, documents)
}

// Script runs an OQL script: schema declarations, functions and
// statements, in order. It is how a schema is created or changed.
func (c *Client) Script(ctx context.Context, source string) error {
	return c.call(ctx, http.MethodPost, "/v1/script", map[string]any{"source": source}, nil, how{})
}

// Checked is the server's answer to Check.
type Checked struct {
	// OK is whether the statement would be accepted.
	OK bool `json:"ok"`
	// Collection, Writes and Parameters say what an accepted statement
	// would do: the collection it starts from, whether it writes, and the
	// $name parameters it needs.
	Collection string   `json:"collection"`
	Writes     bool     `json:"writes"`
	Parameters []string `json:"parameters"`
	// Takes is each parameter with the type the statement uses it as, and
	// Gives the fields of each row it gives, in order. Gives is nil where
	// the server cannot tell them, as for a grouping. One is whether it
	// gives one row at most. A type is written as a schema writes it, and
	// is "Any" where it is not known.
	Takes []Typed `json:"takes"`
	Gives []Typed `json:"gives"`
	One   bool    `json:"one"`
	// Problem is why a statement was not accepted, as the server sent it.
	Problem json.RawMessage `json:"problem"`
	// Raw is the whole answer as the server sent it.
	Raw json.RawMessage `json:"-"`
}

// Check asks whether a statement would be accepted, without running it. A
// statement that would not is an answer and not an error: OK is false and
// Problem says why.
func (c *Client) Check(ctx context.Context, query string) (*Checked, error) {
	var raw json.RawMessage
	if err := c.call(ctx, http.MethodPost, "/v1/check", map[string]any{"query": query}, &raw, how{again: true}); err != nil {
		return nil, err
	}
	checked := &Checked{}
	if err := json.Unmarshal(raw, checked); err != nil {
		return nil, fmt.Errorf("owl: decode response: %w", err)
	}
	checked.Raw = raw
	return checked, nil
}

// Catalogue says what is in the database: collections, fields,
// relationships, indexes and functions, and under "text" the same as a
// schema. It is the JSON as the server sent it.
func (c *Client) Catalogue(ctx context.Context) (json.RawMessage, error) {
	var raw json.RawMessage
	err := c.call(ctx, http.MethodGet, "/v1/catalogue", nil, &raw, how{again: true})
	return raw, err
}

// BackupInfo describes a backup the server took.
type BackupInfo struct {
	// Name is the backup's directory inside the server's backup directory.
	Name string `json:"name"`
	// CommittedLSN is the last commit the backup holds.
	CommittedLSN uint64 `json:"committed_lsn"`
	Files        int    `json:"files"`
	Bytes        uint64 `json:"bytes"`
}

// Backup takes a backup into the server's backup directory while the
// server goes on answering. A server started without a backup directory
// refuses with the code "backups_disabled".
func (c *Client) Backup(ctx context.Context) (*BackupInfo, error) {
	info := &BackupInfo{}
	if err := c.call(ctx, http.MethodPost, "/v1/backups", struct{}{}, info, how{}); err != nil {
		return nil, err
	}
	return info, nil
}

// Database is one database of a server that holds many.
type Database struct {
	Name string `json:"name"`
	// Open is whether the server has it open now.
	Open bool `json:"open"`
}

// Databases lists the databases of a server that holds many, in order of
// name. It asks the server, whatever database the client was made with.
func (c *Client) Databases(ctx context.Context) ([]Database, error) {
	var answer struct {
		Databases []Database `json:"databases"`
	}
	if err := c.call(ctx, http.MethodGet, "/v1/db", nil, &answer, how{server: true}); err != nil {
		return nil, err
	}
	return answer.Databases, nil
}

// CreateDatabase makes the database name on a server that holds many, if
// it is not there, and reports whether it was made now. A client made
// with WithDatabase(name) then talks to it.
func (c *Client) CreateDatabase(ctx context.Context, name string) (bool, error) {
	var answer struct {
		Created bool `json:"created"`
	}
	err := c.call(ctx, http.MethodPut, "/v1/db/"+url.PathEscape(name), nil, &answer, how{server: true})
	return answer.Created, err
}

// DeleteDatabase removes the database name and everything in it. The
// server refuses, with the code "in_use", while a request or an open
// transaction is using it.
func (c *Client) DeleteDatabase(ctx context.Context, name string) error {
	return c.call(ctx, http.MethodDelete, "/v1/db/"+url.PathEscape(name), nil, nil, how{server: true})
}

// FindWriter asks who the writer is now, and goes there. It reports
// whether the client moved to another server.
//
// A database kept in an object store has one writer, and a standby takes
// its place when it stops. The server the client talks to is asked first,
// then each of WithServers, and the first that names a writer with an
// address is believed. The client calls this by itself when its server
// refuses a request because it is no longer the writer, or cannot be
// reached; the request is then sent to the new writer if it can be sent
// again safely. A read can, and so can a write with a key: the key is
// kept in the same commit as the write, so the new writer has it if it has
// the write, and makes the write once either way. A script or a statement
// in a transaction has no key: its failure goes to the caller, and the
// next request goes to the new writer.
func (c *Client) FindWriter(ctx context.Context) bool {
	return c.findWriter(ctx, c.place.Load(), true)
}

// findWriter moves the client from at to the writer, if a server names
// another. It reports whether the client is now somewhere else than at.
// askIt is whether at itself is asked, ahead of the other servers.
func (c *Client) findWriter(ctx context.Context, at *place, askIt bool) bool {
	c.moving.Lock()
	defer c.moving.Unlock()
	if c.place.Load() != at {
		// Another goroutine has moved the client already.
		return true
	}
	var asked []string
	if askIt {
		asked = append(asked, at.url)
	}
	for _, server := range c.servers {
		if server != at.url {
			asked = append(asked, server)
		}
	}
	for _, server := range asked {
		if address := c.writerNamedBy(ctx, server); address != "" && address != at.url {
			c.place.Store(&place{url: address})
			return true
		}
	}
	return false
}

// writerNamedBy gives the address server gives for the writer, or "" if
// it cannot be asked or names none.
func (c *Client) writerNamedBy(ctx context.Context, server string) string {
	path := "/v1/writer"
	if c.database != "" {
		path = c.database + "/writer"
	}
	var answer struct {
		Address string `json:"address"`
	}
	if _, err := c.once(ctx, &place{url: server}, http.MethodGet, path, nil, &answer, ""); err != nil {
		return ""
	}
	named, err := url.Parse(answer.Address)
	if err != nil || (named.Scheme != "http" && named.Scheme != "https") || named.Hostname() == "" {
		return ""
	}
	return strings.TrimRight(answer.Address, "/")
}

// Tx is an open transaction. What it writes is seen by nobody else until
// it commits. It is not safe for use by several goroutines at once.
type Tx struct {
	client *Client
	id     uint64
	done   bool
	// resent is whether the commit got no answer and was sent again.
	resent bool
}

// Begin opens a transaction. Prefer Transaction, which commits, rolls back
// and retries for you. A transaction left untouched for longer than the
// server's idle time is rolled back by the server.
func (c *Client) Begin(ctx context.Context) (*Tx, error) {
	var opened struct {
		Transaction uint64 `json:"transaction"`
	}
	// Opening one writes nothing: if this server cannot be reached and
	// another is the writer, it is opened there. One the lost server did
	// open is rolled back by it when left idle.
	if err := c.call(ctx, http.MethodPost, "/v1/transactions", struct{}{}, &opened, how{again: true}); err != nil {
		return nil, err
	}
	return &Tx{client: c, id: opened.Transaction}, nil
}

// Query runs one statement inside the transaction.
func (t *Tx) Query(ctx context.Context, query string, params Params, options ...QueryOption) ([]Row, error) {
	return t.client.query(ctx, t.id, query, params, options)
}

// QueryRaw runs one statement inside the transaction and returns each row
// as the JSON the server wrote.
func (t *Tx) QueryRaw(ctx context.Context, query string, params Params, options ...QueryOption) ([]json.RawMessage, error) {
	return t.client.queryRaw(ctx, t.id, query, params, options)
}

// QueryInto runs one statement inside the transaction and decodes its rows
// into dest.
func (t *Tx) QueryInto(ctx context.Context, dest any, query string, params Params, options ...QueryOption) error {
	return t.client.queryInto(ctx, t.id, dest, query, params, options)
}

// Insert adds documents inside the transaction.
func (t *Tx) Insert(ctx context.Context, collection string, documents any) ([]string, error) {
	return t.client.insert(ctx, t.id, collection, documents)
}

// Commit applies everything the transaction wrote, or nothing. Either way
// the transaction is over. If IsConflict holds for the error, run the work
// again in a new transaction.
//
// A commit that got no answer is sent again, as WithWriteRetries allows,
// and the server then says whether it was made. If it was, Commit returns
// nil. If it was not, Commit returns the server's error, with the code
// "no_such_transaction": nothing was applied, and the remedy is again to
// run the work in a new transaction.
func (t *Tx) Commit(ctx context.Context) error {
	if t.done {
		return errors.New("owl: the transaction is already over")
	}
	t.done = true
	key, err := newKey()
	if err != nil {
		return err
	}
	var answer struct {
		LSN uint64 `json:"lsn"`
	}
	t.resent, err = t.client.send(ctx, http.MethodPost, fmt.Sprintf("/v1/transactions/%d/commit", t.id), struct{}{}, &answer, how{key: key, stays: true})
	t.client.saw(answer.LSN)
	return err
}

// notMade reports whether err is the server saying, of a commit sent again
// after it got no answer, that the commit was never made.
func (t *Tx) notMade(err error) bool {
	var failure *Error
	return t.resent && errors.As(err, &failure) && failure.Code == "no_such_transaction"
}

// Rollback abandons the transaction. Calling it after Commit or a second
// time does nothing, so it can be deferred.
func (t *Tx) Rollback(ctx context.Context) error {
	if t.done {
		return nil
	}
	t.done = true
	return t.client.call(ctx, http.MethodPost, fmt.Sprintf("/v1/transactions/%d/rollback", t.id), struct{}{}, nil, how{stays: true})
}

// Transaction runs work in a transaction and commits it.
//
// If work returns an error the transaction is rolled back and the error
// returned. If the commit is refused because another commit changed a
// document this one wrote, work is run again in a new transaction, so it
// must read what it needs afresh each time and must not do anything
// outside the database that cannot be repeated. The same is done when a
// commit got no answer, was sent again, and the server says it was never
// made. After the configured number of attempts the last such error is
// returned.
func (c *Client) Transaction(ctx context.Context, work func(tx *Tx) error) error {
	var conflict error
	for attempt := 0; attempt < c.attempts; attempt++ {
		tx, err := c.Begin(ctx)
		if err != nil {
			return err
		}
		if err := work(tx); err != nil {
			// The work's error is the one worth reporting.
			_ = tx.Rollback(context.WithoutCancel(ctx))
			return err
		}
		err = tx.Commit(ctx)
		if err == nil {
			return nil
		}
		if !IsConflict(err) && !tx.notMade(err) {
			return err
		}
		conflict = err
		if ctx.Err() != nil {
			return ctx.Err()
		}
	}
	return conflict
}

func (c *Client) request(transaction uint64, fields map[string]any) map[string]any {
	if transaction != 0 {
		fields["transaction"] = transaction
	}
	return fields
}

func (c *Client) queryRaw(ctx context.Context, transaction uint64, query string, params Params, options []QueryOption) ([]json.RawMessage, error) {
	var rows []json.RawMessage
	if err := c.runQuery(ctx, transaction, query, params, options, &rows); err != nil {
		return nil, err
	}
	if rows == nil {
		rows = []json.RawMessage{}
	}
	return rows, nil
}

func (c *Client) query(ctx context.Context, transaction uint64, query string, params Params, options []QueryOption) ([]Row, error) {
	raws, err := c.queryRaw(ctx, transaction, query, params, options)
	if err != nil {
		return nil, err
	}
	rows := make([]Row, len(raws))
	for index, raw := range raws {
		decoder := json.NewDecoder(bytes.NewReader(raw))
		decoder.UseNumber()
		var fields map[string]any
		if err := decoder.Decode(&fields); err != nil {
			return nil, fmt.Errorf("owl: decode row: %w", err)
		}
		rows[index] = Row(plain(fields).(map[string]any))
	}
	return rows, nil
}

func (c *Client) queryInto(ctx context.Context, transaction uint64, dest any, query string, params Params, options []QueryOption) error {
	var rows json.RawMessage
	if err := c.runQuery(ctx, transaction, query, params, options, &rows); err != nil {
		return err
	}
	if err := json.Unmarshal(rows, dest); err != nil {
		return fmt.Errorf("owl: decode rows: %w", err)
	}
	return nil
}

// runQuery sends a statement and decodes the answer's rows into rows, a
// pointer.
func (c *Client) runQuery(ctx context.Context, transaction uint64, query string, params Params, options []QueryOption, rows any) error {
	fields := map[string]any{"query": query}
	if len(params) > 0 {
		fields["params"] = params
	}
	for _, option := range options {
		option(fields)
	}
	reads := fields[readsMark] == true
	delete(fields, readsMark)
	answer := struct {
		Rows any    `json:"rows"`
		LSN  uint64 `json:"lsn"`
	}{Rows: rows}
	var err error
	if (reads || fields["read_only"] == true) && transaction == 0 {
		// A read: the server keeps no answer to give again, so it is
		// sent once and without a key. It writes nothing, so it may be
		// asked of another server.
		err = c.call(ctx, http.MethodPost, "/v1/query", fields, &answer, how{again: true})
	} else {
		err = c.write(ctx, "/v1/query", transaction, fields, &answer)
	}
	c.saw(answer.LSN)
	return err
}

func (c *Client) insert(ctx context.Context, transaction uint64, collection string, documents any) ([]string, error) {
	var answer struct {
		IDs []string `json:"ids"`
		LSN uint64   `json:"lsn"`
	}
	fields := map[string]any{"collection": collection, "documents": documents}
	err := c.write(ctx, "/v1/insert", transaction, fields, &answer)
	c.saw(answer.LSN)
	if err != nil {
		return nil, err
	}
	return answer.IDs, nil
}

// write sends a statement or an insert. Outside a transaction it goes with
// a key, so that it can be sent again if it gets no answer. Inside one it
// goes without: the server takes the key with the commit. A query marked
// read-only does not come here.
func (c *Client) write(ctx context.Context, path string, transaction uint64, fields map[string]any, answer any) error {
	if transaction != 0 {
		// A transaction lives on the server that opened it.
		return c.call(ctx, http.MethodPost, path, c.request(transaction, fields), answer, how{stays: true})
	}
	key, err := newKey()
	if err != nil {
		return err
	}
	_, err = c.send(ctx, http.MethodPost, path, fields, answer, how{key: key})
	return err
}

// newKey makes the Idempotency-Key of one call: 128 random bits as hex.
func newKey() (string, error) {
	var random [16]byte
	if _, err := rand.Read(random[:]); err != nil {
		return "", fmt.Errorf("owl: make an idempotency key: %w", err)
	}
	return hex.EncodeToString(random[:]), nil
}

// plain turns decoded numbers into int64 where they are whole and fit, and
// float64 otherwise, at any depth.
func plain(value any) any {
	switch value := value.(type) {
	case json.Number:
		if integer, err := value.Int64(); err == nil {
			return integer
		}
		float, _ := value.Float64()
		return float
	case map[string]any:
		for name, field := range value {
			value[name] = plain(field)
		}
		return value
	case []any:
		for index, item := range value {
			value[index] = plain(item)
		}
		return value
	default:
		return value
	}
}

// how says how a request is sent. With a key, it is sent again when it
// gets no answer, to this server and then to the new writer if another
// server names one. again says it writes nothing, so it may be sent to
// another server when this one cannot be reached. stays says it may not be
// sent to another server when this one refuses it for not being the
// writer: nothing was done, so any request may, except one in a
// transaction, which lives on the server that opened it. server says it
// is a request about the server's databases, not of one.
type how struct {
	key    string
	again  bool
	stays  bool
	server bool
}

// call sends a request without a key.
func (c *Client) call(ctx context.Context, method, path string, body, answer any, way how) error {
	_, err := c.send(ctx, method, path, body, answer, way)
	return err
}

// send sends a request to the server the client talks to, and to the new
// writer when that server is no longer the writer and the request may go
// there. resent says whether the request got no answer and was sent again
// with the same key.
func (c *Client) send(ctx context.Context, method, path string, body, answer any, way how) (resent bool, err error) {
	var encoded []byte
	if body != nil {
		encoded, err = json.Marshal(body)
		if err != nil {
			return false, fmt.Errorf("owl: encode request: %w", err)
		}
	}
	if c.database != "" && !way.server {
		path = c.database + strings.TrimPrefix(path, "/v1")
	}
	at := c.place.Load()
	resent, err = c.exchange(ctx, at, method, path, encoded, answer, way.key)
	if IsUnreachable(err) && c.follow {
		// Another server may know of a new writer. A request that is
		// safe to send again goes there now: one that writes nothing, or
		// a write with a key. Any other goes to the caller.
		if c.findWriter(ctx, at, false) && (way.again || way.key != "") {
			_, err = c.exchange(ctx, c.place.Load(), method, path, encoded, answer, way.key)
			// Sent more than once: a commit the new writer does not know
			// of was not made, as after any commit sent again.
			resent = true
		}
	}
	var failure *Error
	if errors.As(err, &failure) && failure.Code == "lease_lapsed" && !way.stays && c.follow {
		// Refused before anything was done, by a server that was the
		// writer and no longer is.
		if c.findWriter(ctx, at, true) {
			resent, err = c.exchange(ctx, c.place.Load(), method, path, encoded, answer, way.key)
		}
	}
	return resent, err
}

// exchange sends a request to one server. With a key, a request that got
// no answer is sent again with the same key, up to the client's number of
// retries, and resent says whether that happened.
func (c *Client) exchange(ctx context.Context, at *place, method, path string, encoded []byte, answer any, key string) (resent bool, err error) {
	pause := 50 * time.Millisecond
	for try := 0; ; try++ {
		var answered bool
		answered, err = c.once(ctx, at, method, path, encoded, answer, key)
		if answered || key == "" || try >= c.retries || ctx.Err() != nil {
			return try > 0, err
		}
		select {
		case <-ctx.Done():
			return try > 0, err
		case <-time.After(pause):
		}
		pause = min(pause*4, 2*time.Second)
	}
}

// once sends a request one time. answered is whether the server's answer
// arrived whole, whatever it said.
func (c *Client) once(ctx context.Context, at *place, method, path string, encoded []byte, answer any, key string) (answered bool, err error) {
	var payload io.Reader
	if encoded != nil {
		payload = bytes.NewReader(encoded)
	}
	request, err := http.NewRequestWithContext(ctx, method, at.url+path, payload)
	if err != nil {
		return true, fmt.Errorf("owl: %w", err)
	}
	if encoded != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	if c.token != "" {
		request.Header.Set("Authorization", "Bearer "+c.token)
	}
	if key != "" {
		request.Header.Set("Idempotency-Key", key)
	}
	response, err := c.http.Do(request)
	if err != nil {
		return false, c.unanswered(ctx, at, err)
	}
	defer response.Body.Close()
	content, err := io.ReadAll(response.Body)
	if err != nil {
		return false, c.unanswered(ctx, at, err)
	}
	return true, c.read(response, content, answer)
}

// read turns an answer from the server into the caller's answer or an
// Error.
func (c *Client) read(response *http.Response, content []byte, answer any) error {
	if response.StatusCode >= 300 {
		var failure struct {
			Error struct {
				Code    string          `json:"code"`
				Message string          `json:"message"`
				Problem json.RawMessage `json:"problem"`
			} `json:"error"`
		}
		if json.Unmarshal(content, &failure) != nil || failure.Error.Code == "" {
			// Not one of the server's own failures: a proxy, or a request
			// the server could not read.
			failure.Error.Code = "invalid_request"
			if response.StatusCode >= 500 {
				failure.Error.Code = "internal"
			}
			failure.Error.Message = strings.TrimSpace(string(content))
			if failure.Error.Message == "" {
				failure.Error.Message = response.Status
			}
		}
		problem := failure.Error.Problem
		if string(problem) == "null" {
			problem = nil
		}
		return &Error{Status: response.StatusCode, Code: failure.Error.Code, Message: failure.Error.Message, Problem: problem}
	}
	if answer == nil {
		return nil
	}
	if err := json.Unmarshal(content, answer); err != nil {
		return fmt.Errorf("owl: decode response: %w", err)
	}
	return nil
}

// unanswered is the error for a request that got no answer. A caller that
// gave up, through its context, is told so and not that the server is
// down.
func (c *Client) unanswered(ctx context.Context, at *place, cause error) error {
	if ctx.Err() != nil {
		return fmt.Errorf("owl: %w", cause)
	}
	return &Error{
		Code:    Unreachable,
		Message: fmt.Sprintf("the Owl server at %s did not answer: %v", at.url, cause),
		cause:   cause,
	}
}
