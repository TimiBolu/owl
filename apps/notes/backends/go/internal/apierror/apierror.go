// Package apierror is the one shape every refusal leaves the backend in:
//
//	{"error": {"code": "...", "message": "...", "problem": {...}}}
package apierror

import (
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net/http"

	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// Error is a refusal on its way to the client.
type Error struct {
	Status  int
	Code    string
	Message string
	// Problem is Owl's account of a refused statement as data, passed on
	// as Owl wrote it.
	Problem json.RawMessage
}

func (e *Error) Error() string { return e.Message }

// Invalid is a request the backend itself will not take.
func Invalid(message string) *Error {
	return &Error{Status: http.StatusBadRequest, Code: "invalid_request", Message: message}
}

// NotABody is a request whose body is not a JSON object.
func NotABody() *Error {
	return Invalid("the body is not a JSON object")
}

// NoSuch is an id that nothing has. what is "note", "notebook" or "link".
func NoSuch(what, id string) *Error {
	return &Error{Status: http.StatusNotFound, Code: "not_found", Message: fmt.Sprintf("no %s has the id %s", what, id)}
}

// NothingAt is a route or file that does not exist.
func NothingAt(where string) *Error {
	return &Error{Status: http.StatusNotFound, Code: "not_found", Message: "there is nothing at " + where}
}

// From gives the refusal for any error a handler ends with. Owl's refusals
// keep Owl's status, code, message and problem. An Owl server that did not
// answer is a 502. Anything else is the backend's own fault, and its
// details go to the log and not to the client.
func From(err error) *Error {
	var refusal *Error
	if errors.As(err, &refusal) {
		return refusal
	}
	var failure *owl.Error
	if errors.As(err, &failure) {
		if owl.IsUnreachable(err) {
			return &Error{Status: http.StatusBadGateway, Code: failure.Code, Message: failure.Message}
		}
		return &Error{Status: failure.Status, Code: failure.Code, Message: failure.Message, Problem: failure.Problem}
	}
	log.Printf("internal error: %v", err)
	return Internal()
}

// Internal is a failure of the backend itself.
func Internal() *Error {
	return &Error{Status: http.StatusInternalServerError, Code: "internal", Message: "the backend failed on this request"}
}

type detail struct {
	Code    string          `json:"code"`
	Message string          `json:"message"`
	Problem json.RawMessage `json:"problem,omitempty"`
}

// Write ends the request with the refusal for err.
func Write(c *gin.Context, err error) {
	refusal := From(err)
	c.Abort()
	c.PureJSON(refusal.Status, struct {
		Error detail `json:"error"`
	}{detail{Code: refusal.Code, Message: refusal.Message, Problem: refusal.Problem}})
}
