package owl

import (
	"context"
	"encoding/json"
	"errors"
	"strings"
)

// Typed is a name and its type, written as a schema declares one:
// "String", "Optional(Ref(people))", "List(String)".
type Typed struct {
	Name string `json:"name"`
	Type string `json:"type"`
}

// Querier is what runs a statement: a *Client, or a *Tx to run it inside
// a transaction. The functions owlgen writes take one, so each can be
// used either way.
type Querier interface {
	QueryInto(ctx context.Context, dest any, query string, params Params, options ...QueryOption) error
}

// ErrNoRow is returned by One when the statement gave no row.
var ErrNoRow = errors.New("owl: the statement gave no row")

// readsMark is a field an option sets for the client alone. It is taken
// out before the request is sent.
const readsMark = "\x00reads"

// Reads says the statement is known not to write, so it is sent without a
// key and is not sent again: see WithWriteRetries. Unlike ReadOnly it asks
// nothing of the server. The functions owlgen writes use it for the
// statements the server said do not write.
func Reads() QueryOption {
	return func(fields map[string]any) { fields[readsMark] = true }
}

// Many runs a statement and decodes its rows as T.
func Many[T any](ctx context.Context, db Querier, query string, params Params, options ...QueryOption) ([]T, error) {
	rows := []T{}
	if err := db.QueryInto(ctx, &rows, query, params, options...); err != nil {
		return nil, err
	}
	return rows, nil
}

// One runs a statement that gives one row at most and decodes it as T.
// With no row it returns ErrNoRow.
func One[T any](ctx context.Context, db Querier, query string, params Params, options ...QueryOption) (T, error) {
	var none T
	rows, err := Many[T](ctx, db, query, params, options...)
	if err != nil {
		return none, err
	}
	if len(rows) == 0 {
		return none, ErrNoRow
	}
	return rows[0], nil
}

// ProblemCode gives the code of the server's problem for a statement it
// refused: "not_unique", "still_referenced", "missing_reference",
// "check_failed", "type_mismatch", "unknown_name" and the rest. It is
// empty when err is not such a refusal.
func ProblemCode(err error) string {
	var failure *Error
	if !errors.As(err, &failure) || len(failure.Problem) == 0 {
		return ""
	}
	var problem struct {
		Code string `json:"code"`
	}
	if json.Unmarshal(failure.Problem, &problem) != nil {
		return ""
	}
	return problem.Code
}

// IsNotUnique reports whether err is a write refused because a value that
// must be unique is already there.
func IsNotUnique(err error) bool { return ProblemCode(err) == "not_unique" }

// IsStillReferenced reports whether err is a delete refused because other
// rows still refer to the row.
func IsStillReferenced(err error) bool { return ProblemCode(err) == "still_referenced" }

// IsMissingReference reports whether err is a write refused because it
// refers to a row that is not there.
func IsMissingReference(err error) bool { return ProblemCode(err) == "missing_reference" }

// IsCheckFailed reports whether err is a write refused by a schema's check.
func IsCheckFailed(err error) bool { return ProblemCode(err) == "check_failed" }

// Reason is why the server did not accept a checked statement, in its own
// words. It is empty for one it accepted.
func (c *Checked) Reason() string {
	var problem struct {
		Message string `json:"message"`
	}
	if len(c.Problem) == 0 || json.Unmarshal(c.Problem, &problem) != nil {
		return ""
	}
	return problem.Message
}

// Signature writes what a checked statement takes and gives on one line.
// Two statements with the same signature are used the same way by code:
// owlgen keeps each query's signature beside the function it wrote, and
// the Verify it writes compares it with what the server says now.
func Signature(checked *Checked) string {
	list := func(fields []Typed) string {
		parts := make([]string, len(fields))
		for index, field := range fields {
			parts[index] = field.Name + ":" + field.Type
		}
		return strings.Join(parts, ", ")
	}
	var line strings.Builder
	line.WriteString("takes(" + list(checked.Takes) + ")")
	switch {
	case checked.Gives == nil:
		line.WriteString(" gives rows")
	default:
		line.WriteString(" gives(" + list(checked.Gives) + ")")
	}
	if checked.One {
		line.WriteString(" one")
	}
	if checked.Writes {
		line.WriteString(" writes")
	}
	return line.String()
}
