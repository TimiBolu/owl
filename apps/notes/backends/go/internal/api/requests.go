package api

import (
	"encoding/json"
	"errors"
	"fmt"
	"reflect"
	"strings"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/apierror"
	"github.com/gin-gonic/gin"
	"github.com/go-playground/validator/v10"
)

// Text is a piece of text from a request body, with the space around it
// removed. A value that is not text reads as no text, as the other
// backends read it, so the same request gets the same answer from each.
type Text string

func (t *Text) UnmarshalJSON(raw []byte) error {
	var text string
	if json.Unmarshal(raw, &text) != nil {
		*t = ""
		return nil
	}
	*t = Text(strings.TrimSpace(text))
	return nil
}

// The request bodies. `binding` is the rule Gin checks, and `msg` is what
// the client is told when the rule is broken.

type createNotebookRequest struct {
	Name   Text    `json:"name" binding:"required" msg:"a notebook needs a name"`
	Parent *string `json:"parent"`
}

type createNoteRequest struct {
	Title     Text   `json:"title" binding:"required" msg:"a note needs a title"`
	Body      Text   `json:"body"`
	Notebook  Text   `json:"notebook" binding:"required" msg:"a note needs a notebook"`
	Tags      []Text `json:"tags"`
	Checklist []Text `json:"checklist"`
}

// updateNoteRequest changes the parts it gives and keeps the rest. A title
// may be left out, and may not be blank.
type updateNoteRequest struct {
	Title    *Text   `json:"title" binding:"omitempty,min=1" msg:"a note needs a title"`
	Body     *Text   `json:"body"`
	Notebook *string `json:"notebook"`
}

type tagRequest struct {
	Add    Text `json:"add"`
	Remove Text `json:"remove"`
}

type checklistRequest struct {
	Add Text `json:"add"`
	// Toggle is the place of the item to tick or untick, counted from one.
	Toggle *float64 `json:"toggle"`
}

type createLinkRequest struct {
	Source Text `json:"source" binding:"required" msg:"a link runs from one note to another"`
	Target Text `json:"target" binding:"required,nefield=Source" msg:"a link runs from one note to another"`
	Kind   Text `json:"kind"`
}

type consoleRequest struct {
	Query Text `json:"query" binding:"required" msg:"write a query"`
}

// bind reads the body into a request struct and checks its rules. What
// Gin, the JSON decoder or the validator objects to comes back as a 400
// in the backend's own words.
func bind(c *gin.Context, request any) error {
	err := c.ShouldBindJSON(request)
	if err == nil {
		return nil
	}
	var broken validator.ValidationErrors
	if errors.As(err, &broken) && len(broken) > 0 {
		return apierror.Invalid(ruleMessage(request, broken[0]))
	}
	var mistyped *json.UnmarshalTypeError
	if errors.As(err, &mistyped) && mistyped.Field != "" {
		return apierror.Invalid(fmt.Sprintf("%s is not the kind of value expected", mistyped.Field))
	}
	return apierror.NotABody()
}

// ruleMessage finds the `msg` of the field whose rule was broken.
func ruleMessage(request any, broken validator.FieldError) string {
	kind := reflect.TypeOf(request)
	for kind.Kind() == reflect.Pointer {
		kind = kind.Elem()
	}
	if field, found := kind.FieldByName(broken.StructField()); found {
		if message := field.Tag.Get("msg"); message != "" {
			return message
		}
		if name, _, _ := strings.Cut(field.Tag.Get("json"), ","); name != "" {
			return name + " is not valid"
		}
	}
	return broken.Field() + " is not valid"
}

// texts gives the pieces of text that are not empty, as plain strings.
func texts(list []Text) []string {
	kept := []string{}
	for _, text := range list {
		if text != "" {
			kept = append(kept, string(text))
		}
	}
	return kept
}
