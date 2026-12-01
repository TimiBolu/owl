package owl_test

import (
	"context"
	"errors"
	"testing"

	owl "github.com/TimiBolu/owl/drivers/go"
)

func TestOneAndManyDecodeRowsAsTheirType(t *testing.T) {
	db, ctx := shop(t)
	type customer struct {
		ID   string `json:"id"`
		Name string `json:"name"`
	}
	all, err := owl.Many[customer](ctx, db, `customers.sort { .id }.select { id, name }`, nil, owl.Reads())
	if err != nil || len(all) != 2 || all[0] != (customer{"c1", "Ada"}) {
		t.Fatalf("many: %v %v", all, err)
	}
	ada, err := owl.One[customer](ctx, db, `customers.where { .id == $id }.select { id, name }`, owl.Params{"id": "c1"})
	if err != nil || ada.Name != "Ada" {
		t.Fatalf("one: %v %v", ada, err)
	}
	if _, err := owl.One[customer](ctx, db, `customers.where { .id == $id }`, owl.Params{"id": "nobody"}); !errors.Is(err, owl.ErrNoRow) {
		t.Fatalf("no row: %v", err)
	}
	// None is an empty list and not nil, so that it is written as [].
	if none, err := owl.Many[customer](ctx, db, `customers.where { .id == "nobody" }`, nil); err != nil || none == nil || len(none) != 0 {
		t.Fatalf("none: %#v %v", none, err)
	}
	// Inside a transaction, the same.
	err = db.Transaction(ctx, func(tx *owl.Tx) error {
		_, err := owl.One[customer](ctx, tx, `customers.where { .id == "c2" }.update { name: "Bola" }.select { id, name }`, nil)
		return err
	})
	if err != nil {
		t.Fatal(err)
	}
	if bo, _ := owl.One[customer](ctx, db, `customers.where { .id == "c2" }.select { id, name }`, nil); bo.Name != "Bola" {
		t.Fatalf("after the transaction: %v", bo)
	}
}

func TestAStatementKnownToReadCarriesNoKeyAndIsSentOnce(t *testing.T) {
	db, ctx := shop(t)
	w := &wire{lose: firstAnswerTo("/v1/query")}
	lossy := over(db, w)
	_, err := lossy.Query(ctx, `orders.count()`, nil, owl.Reads())
	if !owl.IsUnreachable(err) {
		t.Fatalf("got %v", err)
	}
	if _, err := lossy.Query(ctx, `orders.count()`, nil, owl.Reads()); err != nil {
		t.Fatal(err)
	}
	tries := w.to("/v1/query")
	if len(tries) != 2 || tries[0].key != "" || tries[1].key != "" {
		t.Fatalf("tries: %v", tries)
	}
}

func TestWhatOwlRefusesIsToldByKind(t *testing.T) {
	db, ctx := shop(t)
	_, err := db.Query(ctx, `customers.insert { id: "c3", name: "Cy", email: "ada@x.org" }`, nil)
	if !owl.IsNotUnique(err) || owl.ProblemCode(err) != "not_unique" {
		t.Fatalf("a second customer with the email: %v (%q)", err, owl.ProblemCode(err))
	}
	_, err = db.Query(ctx, `orders.insert { id: "o9", customer: "nobody", total: 1.0, placed: "2026-01-01", items: [] }`, nil)
	if !owl.IsMissingReference(err) {
		t.Fatalf("an order for no one: %v (%q)", err, owl.ProblemCode(err))
	}
	_, err = db.Query(ctx, `customers.where { .id == "c1" }.delete()`, nil)
	if !owl.IsStillReferenced(err) {
		t.Fatalf("deleting a customer with orders: %v (%q)", err, owl.ProblemCode(err))
	}
	// A failure that is not a refusal of a statement has no kind.
	if code := owl.ProblemCode(context.Canceled); code != "" {
		t.Fatalf("code of an unrelated error: %q", code)
	}
}

func TestCheckSaysWhatAStatementTakesAndGives(t *testing.T) {
	db, ctx := shop(t)
	checked, err := db.Check(ctx, `orders.where { .customer == $who && .total > $least }.select { id, total, name: .customer.name, note }`)
	if err != nil || !checked.OK {
		t.Fatalf("check: %+v %v", checked, err)
	}
	want := "takes(least:Float, who:Ref(customers)) gives(id:String, total:Float, name:String, note:Optional(String))"
	if got := owl.Signature(checked); got != want {
		t.Fatalf("signature:\n got %s\nwant %s", got, want)
	}
	refused, err := db.Check(ctx, `orders.where { .totl > 1 }`)
	if err != nil || refused.OK || refused.Reason() == "" {
		t.Fatalf("a misspelt field: %+v %v", refused, err)
	}
}
