package ids

import (
	"regexp"
	"testing"
)

func TestNew(t *testing.T) {
	shape := regexp.MustCompile(`^nb[0-9a-z]{8,9}[0-9a-z]{4}$`)
	seen := map[string]bool{}
	for i := 0; i < 50; i++ {
		id := New("nb")
		if !shape.MatchString(id) {
			t.Fatalf("%q is not the shape of an id", id)
		}
		seen[id] = true
	}
	if len(seen) < 49 {
		t.Fatalf("only %d of 50 ids differ", len(seen))
	}
}
