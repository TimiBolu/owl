// Package ids makes the ids of new rows.
package ids

import (
	"math/rand"
	"strconv"
	"time"
)

const digits = "0123456789abcdefghijklmnopqrstuvwxyz"

// New gives a new id: the prefix, the time in milliseconds in base 36, and
// four random base 36 characters. Ids made later sort later, to the
// millisecond.
func New(prefix string) string {
	random := make([]byte, 4)
	for i := range random {
		random[i] = digits[rand.Intn(len(digits))]
	}
	return prefix + strconv.FormatInt(time.Now().UnixMilli(), 36) + string(random)
}
