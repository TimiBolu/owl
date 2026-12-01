// Package embedding turns a note's text into a vector.
//
// Owl stores and searches vectors and does not make them. A real app would
// ask an embedding model. This stands in for one with a rule small enough
// to write identically in every backend, which the conformance run holds
// them to: each word adds one, signed, at a place chosen by its hash.
package embedding

import (
	"math"
	"strings"
)

// Places is how many numbers a vector has.
const Places = 64

var stopWords = func() map[string]bool {
	words := map[string]bool{}
	for _, word := range strings.Fields("the and of to in is it for on with a an that this are be as at by or so then into after how what does who") {
		words[word] = true
	}
	return words
}()

// Embed gives the text as a vector of length one, rounded to six places.
// Text with no words that count gives nil.
func Embed(text string) []float64 {
	vector := make([]float64, Places)
	var word []byte
	add := func() {
		if len(word) >= 2 && !stopWords[string(word)] {
			hash := fnv1a(word)
			if hash&0x80000000 == 0 {
				vector[hash%Places]++
			} else {
				vector[hash%Places]--
			}
		}
		word = word[:0]
	}
	// Bytes, not characters: a word is a run of ASCII letters and digits,
	// and any byte of anything else ends it.
	for i := 0; i < len(text); i++ {
		b := text[i]
		// Only the 26 letters are lowered, so that every language does the same.
		if b >= 'A' && b <= 'Z' {
			b += 'a' - 'A'
		}
		if (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') {
			word = append(word, b)
		} else {
			add()
		}
	}
	add()

	sum := 0.0
	for _, x := range vector {
		sum += x * x
	}
	if sum == 0 {
		return nil
	}
	length := math.Sqrt(sum)
	for i, x := range vector {
		vector[i] = math.Round(x/length*1e6) / 1e6
	}
	return vector
}

// OfNote gives the vector of a note: its title, body and tags together.
func OfNote(title, body string, tags []string) []float64 {
	return Embed(title + " " + body + " " + strings.Join(tags, " "))
}

// fnv1a is the 32-bit FNV-1a hash.
func fnv1a(word []byte) uint32 {
	hash := uint32(2166136261)
	for _, b := range word {
		hash = (hash ^ uint32(b)) * 16777619
	}
	return hash
}
