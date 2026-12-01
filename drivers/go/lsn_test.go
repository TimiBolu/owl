package owl_test

import (
	"errors"
	"net/http"
	"testing"

	owl "github.com/TimiBolu/owl/drivers/go"
)

func TestTheClientRemembersTheLastCommit(t *testing.T) {
	shopDB, ctx := shop(t)
	db := owl.New(clientAddress(shopDB), owl.WithToken(token))
	if db.LastLSN() != 0 {
		t.Fatalf("before any answer: %d", db.LastLSN())
	}

	// A statement that writes.
	if _, err := db.Query(ctx, `orders.where { .id == "o1" }.update { stock: 9 }`, nil); err != nil {
		t.Fatal(err)
	}
	afterWrite := db.LastLSN()
	if afterWrite == 0 {
		t.Fatal("no commit number after a write")
	}
	// A read is told the same commit.
	if _, err := db.Query(ctx, `orders.count()`, nil, owl.ReadOnly()); err != nil {
		t.Fatal(err)
	}
	if db.LastLSN() != afterWrite {
		t.Fatalf("after a read: %d, was %d", db.LastLSN(), afterWrite)
	}

	// An insert.
	if _, err := db.Insert(ctx, "customers", []map[string]any{{"id": "c3", "name": "Cy", "email": "cy@x.org"}}); err != nil {
		t.Fatal(err)
	}
	afterInsert := db.LastLSN()
	if afterInsert <= afterWrite {
		t.Fatalf("after an insert: %d, was %d", afterInsert, afterWrite)
	}

	// A statement inside a transaction leaves it alone, and the commit
	// raises it.
	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Query(ctx, `orders.where { .id == "o1" }.update { stock: 8 }`, nil); err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Insert(ctx, "customers", []map[string]any{{"id": "c4", "name": "Di", "email": "di@x.org"}}); err != nil {
		t.Fatal(err)
	}
	if db.LastLSN() != afterInsert {
		t.Fatalf("inside a transaction: %d, was %d", db.LastLSN(), afterInsert)
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	if db.LastLSN() <= afterInsert {
		t.Fatalf("after a commit: %d, was %d", db.LastLSN(), afterInsert)
	}
}

func TestMinLSN(t *testing.T) {
	db, ctx := shop(t)
	if _, err := db.Query(ctx, `orders.where { .id == "o1" }.update { stock: 9 }`, nil); err != nil {
		t.Fatal(err)
	}
	last := db.LastLSN()

	// Another client of the same server, as a reader would be.
	w := &wire{}
	reader := over(db, w)
	rows, err := reader.Query(ctx, `orders.where { .id == "o1" }.select { stock }`, nil, owl.ReadOnly(), owl.MinLSN(last))
	if err != nil || len(rows) != 1 || rows[0]["stock"] != int64(9) {
		t.Fatalf("at the last commit: %v %v", rows, err)
	}

	// A commit the server has not reached: refused, and asked once.
	for _, options := range [][]owl.QueryOption{
		{owl.MinLSN(last + 1)},
		{owl.ReadOnly(), owl.MinLSN(last + 1)},
	} {
		before := len(w.to("/v1/query"))
		_, err = reader.Query(ctx, `orders.count()`, nil, options...)
		var failure *owl.Error
		if !owl.IsStale(err) || !errors.As(err, &failure) || failure.Status != http.StatusServiceUnavailable || failure.Code != "stale_replica" {
			t.Fatalf("past the last commit: %v", err)
		}
		if sent := len(w.to("/v1/query")) - before; sent != 1 {
			t.Fatalf("sent %d times", sent)
		}
	}
	if owl.IsStale(nil) || owl.IsConflict(err) {
		t.Fatal("IsStale holds for the wrong errors")
	}
}
