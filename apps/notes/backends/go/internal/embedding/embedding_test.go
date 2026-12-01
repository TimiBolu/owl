package embedding

import (
	"math"
	"testing"
)

func TestEmbed(t *testing.T) {
	if Embed("") != nil || Embed("of the and") != nil || Embed("a b c !") != nil {
		t.Fatal("text with no words that count made a vector")
	}
	vector := Embed("Jollof rice with fried plantain")
	if len(vector) != Places {
		t.Fatalf("%d places", len(vector))
	}
	sum := 0.0
	for _, x := range vector {
		sum += x * x
	}
	if math.Abs(sum-1) > 1e-5 {
		t.Fatalf("length squared is %v", sum)
	}
	// Case of the 26 letters does not matter, and stop words add nothing.
	same := Embed("JOLLOF the RICE, with fried... plantain")
	for i := range vector {
		if vector[i] != same[i] {
			t.Fatalf("place %d: %v and %v", i, vector[i], same[i])
		}
	}
	// One word is one place, at plus or minus one.
	hash := fnv1a([]byte("database"))
	want := 1.0
	if hash&0x80000000 != 0 {
		want = -1
	}
	for i, x := range Embed("database") {
		if i == int(hash%Places) && x != want || i != int(hash%Places) && x != 0 {
			t.Fatalf("place %d is %v", i, x)
		}
	}
}

func TestFNV1a(t *testing.T) {
	// Published test values for 32-bit FNV-1a.
	for word, want := range map[string]uint32{"": 0x811c9dc5, "a": 0xe40c292c, "foobar": 0xbf9cf968} {
		if got := fnv1a([]byte(word)); got != want {
			t.Errorf("%q: %#x, want %#x", word, got, want)
		}
	}
}
