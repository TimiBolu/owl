package owl_test

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	owl "github.com/TimiBolu/owl/drivers/go"
)

// fieldNames gives the names of a JSON object's fields in the order they
// were written.
func fieldNames(t *testing.T, object json.RawMessage) []string {
	t.Helper()
	decoder := json.NewDecoder(bytes.NewReader(object))
	if _, err := decoder.Token(); err != nil {
		t.Fatal(err)
	}
	var names []string
	for decoder.More() {
		name, err := decoder.Token()
		if err != nil {
			t.Fatal(err)
		}
		names = append(names, name.(string))
		var value json.RawMessage
		if err := decoder.Decode(&value); err != nil {
			t.Fatal(err)
		}
	}
	return names
}

func TestRawRowsKeepTheOrderOfTheirFields(t *testing.T) {
	db, ctx := shop(t)
	rows, err := db.QueryRaw(ctx, `orders.sort { .id.asc }.select { total, id, who: .customer.name, stock }`, nil)
	if err != nil || len(rows) != 2 {
		t.Fatalf("%s %v", rows, err)
	}
	if got := fieldNames(t, rows[0]); !reflect.DeepEqual(got, []string{"total", "id", "who", "stock"}) {
		t.Fatalf("fields came back as %v", got)
	}

	// The same inside a transaction, and through QueryInto.
	err = db.Transaction(ctx, func(tx *owl.Tx) error {
		rows, err := tx.QueryRaw(ctx, `orders.where { .id == $id }.select { stock, id }`, owl.Params{"id": "o1"})
		if err != nil {
			return err
		}
		if got := fieldNames(t, rows[0]); !reflect.DeepEqual(got, []string{"stock", "id"}) {
			t.Errorf("in a transaction fields came back as %v", got)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	var into []json.RawMessage
	if err := db.QueryInto(ctx, &into, `customers.sort { .id.asc }.select { name, id }`, nil); err != nil {
		t.Fatal(err)
	}
	if got := fieldNames(t, into[0]); !reflect.DeepEqual(got, []string{"name", "id"}) {
		t.Fatalf("QueryInto fields came back as %v", got)
	}

	// No rows is an empty list, not nil, so that it is written as [].
	rows, err = db.QueryRaw(ctx, `orders.where { .id == "nobody" }`, nil)
	if err != nil || rows == nil || len(rows) != 0 {
		t.Fatalf("%#v %v", rows, err)
	}
}

func TestQueryOptions(t *testing.T) {
	db, ctx := shop(t)

	_, err := db.Query(ctx, `orders.where { .id == "o1" }.update { stock: 0 }`, nil, owl.ReadOnly())
	var failure *owl.Error
	if !errors.As(err, &failure) || failure.Code != "read_only" || failure.Status != 403 {
		t.Fatalf("a write under ReadOnly: %v", err)
	}
	rows, err := db.Query(ctx, `orders.where { .id == "o1" }.select { stock }`, nil)
	if err != nil || rows[0]["stock"] != int64(10) {
		t.Fatalf("the refused write was applied: %v %v", rows, err)
	}

	_, err = db.QueryRaw(ctx, `orders { a in customers  b in customers  select { id } }`, nil, owl.MaxRows(3))
	if !errors.As(err, &failure) || failure.Code != "over_budget" {
		t.Fatalf("more rows than MaxRows: %v", err)
	}

	rows, err = db.Query(ctx, `orders.count()`, nil, owl.ReadOnly(), owl.MaxMs(2000), owl.MaxRows(5000))
	if err != nil || rows[0]["count"] != int64(2) {
		t.Fatalf("a read within its limits: %v %v", rows, err)
	}
}

func TestAFailureCarriesTheServersProblem(t *testing.T) {
	db, ctx := shop(t)
	_, err := db.Query(ctx, `orders.where { .totl > 1 }`, nil)
	var failure *owl.Error
	if !errors.As(err, &failure) || failure.Problem == nil {
		t.Fatalf("want a failure with a problem, got %v", err)
	}
	var problem struct {
		Suggestion string `json:"suggestion"`
	}
	if err := json.Unmarshal(failure.Problem, &problem); err != nil || problem.Suggestion != "total" {
		t.Fatalf("problem %s: %v", failure.Problem, err)
	}

	// A failure that is not about a statement has none.
	err = owl.New(clientAddress(db), owl.WithToken("wrong")).Script(ctx, "schema x { id: String }")
	if !errors.As(err, &failure) || failure.Problem != nil {
		t.Fatalf("want a failure without a problem, got %v with %s", err, failure.Problem)
	}
}

func TestCheck(t *testing.T) {
	db, ctx := shop(t)
	checked, err := db.Check(ctx, `orders.where { .customer == $who }.update { stock: 0 }`)
	if err != nil {
		t.Fatal(err)
	}
	if !checked.OK || checked.Collection != "orders" || !checked.Writes ||
		!reflect.DeepEqual(checked.Parameters, []string{"who"}) || checked.Problem != nil {
		t.Fatalf("%+v", checked)
	}

	checked, err = db.Check(ctx, `orders.where { .totl > 1 }`)
	if err != nil {
		t.Fatal(err)
	}
	if checked.OK || !strings.Contains(string(checked.Problem), `"total"`) || !strings.Contains(string(checked.Raw), `"ok":false`) {
		t.Fatalf("%+v", checked)
	}
	// Nothing was run.
	rows, _ := db.Query(ctx, `orders.where { .stock == 0 }.count()`, nil)
	if rows[0]["count"] != int64(0) {
		t.Fatalf("%v", rows)
	}
}

func TestHealthCatalogueAndBackup(t *testing.T) {
	db, ctx := shop(t)

	health, err := db.Health(ctx)
	if err != nil || health.Status != "ok" || health.Version == "" {
		t.Fatalf("%+v %v", health, err)
	}

	raw, err := db.Catalogue(ctx)
	if err != nil {
		t.Fatal(err)
	}
	var catalogue struct {
		Text string `json:"text"`
	}
	if err := json.Unmarshal(raw, &catalogue); err != nil || !strings.Contains(catalogue.Text, "schema orders") {
		t.Fatalf("%s %v", raw, err)
	}

	backup, err := db.Backup(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(backup.Name, "backup-") || backup.Files == 0 || backup.Bytes == 0 {
		t.Fatalf("%+v", backup)
	}
}

func TestAServerThatDoesNotAnswer(t *testing.T) {
	// A port nothing listens on.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	address := "http://" + listener.Addr().String()
	listener.Close()

	db := owl.New(address)
	_, err = db.Query(context.Background(), `orders.count()`, nil)
	var failure *owl.Error
	if !owl.IsUnreachable(err) || !errors.As(err, &failure) || failure.Status != 0 ||
		failure.Code != owl.Unreachable || !strings.Contains(failure.Message, address) {
		t.Fatalf("got %v", err)
	}
	if owl.IsConflict(err) {
		t.Fatal("reported as a conflict")
	}
	if err := db.Transaction(context.Background(), func(tx *owl.Tx) error { return nil }); !owl.IsUnreachable(err) {
		t.Fatalf("a transaction: got %v", err)
	}

	// A caller that gave up is not told the server is down.
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	err = db.Ping(ctx)
	if owl.IsUnreachable(err) || !errors.Is(err, context.Canceled) {
		t.Fatalf("after cancelling: got %v", err)
	}

	// A failure the server reports is not unreachable either.
	live, liveCtx := shop(t)
	if _, err := live.Query(liveCtx, `orders.where {`, nil); err == nil || owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
}

const queriesFile = `-- Queries for the shop. This line is dropped.

-- name: open_orders
-- Orders of one customer, largest first.
orders.where { .customer == $who }
  .sort { .total.desc }

  .select { id, total }

-- name:   order_count
orders.count()
-- name: last
-- only a comment
`

func TestNamedQueries(t *testing.T) {
	path := filepath.Join(t.TempDir(), "queries.oql")
	if err := os.WriteFile(path, []byte(queriesFile), 0o644); err != nil {
		t.Fatal(err)
	}
	queries, err := owl.LoadQueries(path)
	if err != nil {
		t.Fatal(err)
	}
	if got := queries.Names(); !reflect.DeepEqual(got, []string{"open_orders", "order_count", "last"}) {
		t.Fatalf("names %v", got)
	}
	text, err := queries.Get("open_orders")
	want := "orders.where { .customer == $who }\n  .sort { .total.desc }\n\n  .select { id, total }"
	if err != nil || text != want {
		t.Fatalf("%q %v", text, err)
	}
	if text, err := queries.Get("last"); err != nil || text != "" {
		t.Fatalf("%q %v", text, err)
	}
	if _, err := queries.Get("nope"); err == nil || !strings.Contains(err.Error(), "nope") {
		t.Fatalf("an unknown name: %v", err)
	}
	// The names handed out are a copy.
	queries.Names()[0] = "changed"
	if queries.Names()[0] != "open_orders" {
		t.Fatal("the names were changed from outside")
	}

	// Windows line endings read the same.
	windows := owl.ParseQueries(strings.ReplaceAll(queriesFile, "\n", "\r\n"))
	if text, _ := windows.Get("order_count"); text != "orders.count()" {
		t.Fatalf("%q", text)
	}

	if _, err := owl.LoadQueries(filepath.Join(t.TempDir(), "missing.oql")); err == nil {
		t.Fatal("a missing file was read")
	}

	// A loaded query runs.
	db, ctx := shop(t)
	text, _ = queries.Get("open_orders")
	rows, err := db.QueryRaw(ctx, text, owl.Params{"who": "c1"})
	if err != nil || len(rows) != 1 || !reflect.DeepEqual(fieldNames(t, rows[0]), []string{"id", "total"}) {
		t.Fatalf("%s %v", rows, err)
	}
}
