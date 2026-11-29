// The notes backend in Go. Standard library only.
//
// It keeps nothing itself: every request becomes one or more of the named
// queries in ../../queries.oql, sent to an Owl server over HTTP with their
// values as parameters. See ../../README.md for the routes, which are the
// same in all four backends.
package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"math"
	"math/rand"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"time"
)

const backend = "go"

var (
	app     = env("NOTES_APP", filepath.Join("..", ".."))
	owlURL  = env("OWL_URL", "http://127.0.0.1:7979")
	token   = env("OWL_TOKEN", "notes-dev-token")
	port    = env("PORT", "8713")
	queries = loadQueries(filepath.Join(app, "queries.oql"))
)

func env(name, fallback string) string {
	if value := os.Getenv(name); value != "" {
		return value
	}
	return fallback
}

type object = map[string]any

// apiError is a refusal on its way to the client.
type apiError struct {
	status  int
	code    string
	message string
	problem any
}

func (e *apiError) Error() string { return e.message }

func (e *apiError) body() object {
	inner := object{"code": e.code, "message": e.message}
	if e.problem != nil {
		inner["problem"] = e.problem
	}
	return object{"error": inner}
}

func invalid(message string) error {
	return &apiError{status: 400, code: "invalid_request", message: message}
}

func missing(what, id string) error {
	return &apiError{status: 404, code: "not_found", message: fmt.Sprintf("no %s has the id %s", what, id)}
}

// loadQueries gives the queries by name: each runs from its `-- name:` line
// to the next.
func loadQueries(path string) map[string]string {
	text, err := os.ReadFile(path)
	if err != nil {
		log.Fatalf("the queries could not be read: %v", err)
	}
	found := map[string]string{}
	name := ""
	var lines []string
	keep := func() {
		if name != "" {
			found[name] = strings.TrimSpace(strings.Join(lines, "\n"))
		}
	}
	for _, line := range strings.Split(string(text), "\n") {
		if strings.HasPrefix(line, "-- name:") {
			keep()
			name = strings.TrimSpace(strings.TrimPrefix(line, "-- name:"))
			lines = nil
		} else if name != "" && !strings.HasPrefix(line, "--") {
			lines = append(lines, line)
		}
	}
	keep()
	return found
}

// ---------------------------------------------------------------- embedding

var stop = func() map[string]bool {
	words := map[string]bool{}
	for _, word := range strings.Fields("the and of to in is it for on with a an that this are be as at by or so then into after how what does who") {
		words[word] = true
	}
	return words
}()

// embed gives a note's text as a vector of 64 numbers, the same in every
// backend.
//
// Owl stores and searches vectors and does not make them. A real app would
// ask an embedding model; this stands in for one with nothing to install:
// each word adds one, signed, at a place chosen by its hash.
func embed(text string) []float64 {
	vector := make([]float64, 64)
	var word []byte
	add := func() {
		if len(word) >= 2 && !stop[string(word)] {
			h := uint32(2166136261)
			for _, b := range word {
				h = (h ^ uint32(b)) * 16777619
			}
			if h&0x80000000 == 0 {
				vector[h%64]++
			} else {
				vector[h%64]--
			}
		}
		word = word[:0]
	}
	for i := 0; i < len(text); i++ {
		b := text[i]
		// Only the 26 letters are lowered, so that every language does the same.
		if b >= 'A' && b <= 'Z' {
			b += 32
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

func noteVector(title, body string, tags []string) []float64 {
	return embed(title + " " + body + " " + strings.Join(tags, " "))
}

func countWords(text string) int { return len(strings.Fields(text)) }

func newID(prefix string) string {
	const digits = "0123456789abcdefghijklmnopqrstuvwxyz"
	random := make([]byte, 4)
	for i := range random {
		random[i] = digits[rand.Intn(36)]
	}
	return prefix + strconv.FormatInt(time.Now().UnixMilli(), 36) + string(random)
}

// ---------------------------------------------------------------------- owl

var client = &http.Client{Timeout: 30 * time.Second}

// decode reads JSON keeping numbers as they were written.
func decode(data []byte) (any, error) {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	err := decoder.Decode(&value)
	return value, err
}

// owl makes one request to Owl, and gives the status and the JSON it
// answered with.
func owl(method, path string, body any) (int, any, error) {
	var reader io.Reader
	if body != nil {
		data, err := json.Marshal(body)
		if err != nil {
			return 0, nil, err
		}
		reader = bytes.NewReader(data)
	}
	request, err := http.NewRequest(method, owlURL+path, reader)
	if err != nil {
		return 0, nil, err
	}
	request.Header.Set("Authorization", "Bearer "+token)
	if body != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	response, err := client.Do(request)
	if err != nil {
		return 0, nil, &apiError{status: 502, code: "owl_unreachable",
			message: fmt.Sprintf("the Owl server at %s did not answer: %v", owlURL, err)}
	}
	defer response.Body.Close()
	data, err := io.ReadAll(response.Body)
	if err != nil {
		return 0, nil, err
	}
	if len(data) == 0 {
		return response.StatusCode, nil, nil
	}
	answer, err := decode(data)
	if err != nil {
		answer = object{"error": object{"code": "owl_error", "message": string(data)}}
	}
	return response.StatusCode, answer, nil
}

func failure(status int, answer any) error {
	inner, _ := field(answer, "error").(object)
	refusal := &apiError{status: status, code: "owl_error", message: "Owl refused the request", problem: inner["problem"]}
	if code, ok := inner["code"].(string); ok && code != "" {
		refusal.code = code
	}
	if message, ok := inner["message"].(string); ok && message != "" {
		refusal.message = message
	}
	return refusal
}

func field(value any, name string) any {
	if inner, ok := value.(object); ok {
		return inner[name]
	}
	return nil
}

// run sends a named query with its parameters, and gives its rows.
func run(name string, params object, transaction any) ([]any, error) {
	body := object{"query": queries[name], "params": params}
	if transaction != nil {
		body["transaction"] = transaction
	}
	status, answer, err := owl("POST", "/v1/query", body)
	if err != nil {
		return nil, err
	}
	if status != 200 {
		return nil, failure(status, answer)
	}
	rows, _ := field(answer, "rows").([]any)
	return rows, nil
}

// transact does the work in one transaction. A commit refused because
// someone else changed the same row is the whole of the work done again, up
// to three times.
func transact(work func(tx any) (any, error)) (any, error) {
	for attempt := 0; attempt < 3; attempt++ {
		status, answer, err := owl("POST", "/v1/transactions", object{})
		if err != nil {
			return nil, err
		}
		if status != 200 {
			return nil, failure(status, answer)
		}
		tx := field(answer, "transaction")
		result, err := work(tx)
		if err != nil {
			owl("POST", fmt.Sprintf("/v1/transactions/%v/rollback", tx), object{})
			return nil, err
		}
		status, answer, err = owl("POST", fmt.Sprintf("/v1/transactions/%v/commit", tx), object{})
		if err != nil {
			return nil, err
		}
		if status == 200 {
			return result, nil
		}
		if status != 409 || attempt == 2 {
			return nil, failure(status, answer)
		}
	}
	return nil, &apiError{status: 409, code: "conflict", message: "the note kept changing under this request"}
}

func record(tx any, who, what string, note any) error {
	_, err := run("activity_insert", object{"id": newID("a"), "note": note, "who": who, "what": what}, tx)
	return err
}

// ------------------------------------------------------------------ request

type request struct {
	query url.Values
	user  string
	body  object
}

func textOf(value any) string {
	text, _ := value.(string)
	return strings.TrimSpace(text)
}

func texts(value any) []string {
	found := []string{}
	list, _ := value.([]any)
	for _, item := range list {
		if text := textOf(item); text != "" {
			found = append(found, text)
		}
	}
	return found
}

var wholeNumber = regexp.MustCompile(`^\s*[+-]?\d+\s*$`)

// whole reads a whole number from a query value or a JSON one, kept between
// the least and the most; anything else is the fallback.
func whole(value any, fallback, least, most int) int {
	var number int
	switch v := value.(type) {
	case json.Number:
		float, err := v.Float64()
		if err != nil {
			return fallback
		}
		number = int(math.Trunc(float))
	case string:
		if !wholeNumber.MatchString(v) {
			return fallback
		}
		parsed, err := strconv.Atoi(strings.TrimSpace(v))
		if err != nil {
			return fallback
		}
		number = parsed
	default:
		return fallback
	}
	return max(least, min(most, number))
}

func (r *request) text(name string) any {
	if value := r.query.Get(name); value != "" {
		return value
	}
	return nil
}

func (r *request) number(name string, fallback, least, most int) int {
	if !r.query.Has(name) {
		return fallback
	}
	return whole(r.query.Get(name), fallback, least, most)
}

func noteRow(id string) (object, error) {
	rows, err := run("note_get", object{"id": id}, nil)
	if err != nil {
		return nil, err
	}
	if len(rows) == 0 {
		return nil, missing("note", id)
	}
	row, _ := rows[0].(object)
	return row, nil
}

func rowsOf(name string, params object) (int, any, error) {
	rows, err := run(name, params, nil)
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"rows": rows}, nil
}

// ----------------------------------------------------------------- handlers

type handler func(r *request, ids []string) (int, any, error)

func getHealth(r *request, ids []string) (int, any, error) {
	_, answer, err := owl("GET", "/v1/health", nil)
	if err != nil {
		return 0, nil, err
	}
	language := "Go " + strings.TrimPrefix(runtime.Version(), "go")
	return 200, object{"backend": backend, "language": language, "owl": answer}, nil
}

func getUsers(r *request, ids []string) (int, any, error)     { return rowsOf("users", object{}) }
func getNotebooks(r *request, ids []string) (int, any, error) { return rowsOf("notebooks", object{}) }
func getTags(r *request, ids []string) (int, any, error)      { return rowsOf("tags", object{}) }

func postNotebook(r *request, ids []string) (int, any, error) {
	name := textOf(r.body["name"])
	if name == "" {
		return 0, nil, invalid("a notebook needs a name")
	}
	rows, err := run("notebook_insert", object{"id": newID("nb"), "name": name, "owner": r.user, "parent": r.body["parent"]}, nil)
	if err != nil {
		return 0, nil, err
	}
	return 201, object{"row": rows[0]}, nil
}

func deleteOne(query, what string) handler {
	return func(r *request, ids []string) (int, any, error) {
		rows, err := run(query, object{"id": ids[0]}, nil)
		if err != nil {
			return 0, nil, err
		}
		if len(rows) == 0 {
			return 0, nil, missing(what, ids[0])
		}
		return 200, object{"deleted": ids[0]}, nil
	}
}

func listFilters(r *request) object {
	var pinned any
	if value := r.query.Get("pinned"); value != "" {
		pinned = value == "true"
	}
	return object{"notebook": r.text("notebook"), "tag": r.text("tag"), "author": r.text("author"), "pinned": pinned}
}

func getNotes(r *request, ids []string) (int, any, error) {
	offset := r.number("offset", 0, 0, 100000)
	limit := r.number("limit", 20, 1, 100)
	page := listFilters(r)
	page["offset"], page["limit"] = offset, limit
	rows, err := run("notes_list", page, nil)
	if err != nil {
		return 0, nil, err
	}
	counted, err := run("notes_count", listFilters(r), nil)
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"rows": rows, "total": field(counted[0], "count"), "offset": offset, "limit": limit}, nil
}

func postNote(r *request, ids []string) (int, any, error) {
	title, body, notebook := textOf(r.body["title"]), textOf(r.body["body"]), textOf(r.body["notebook"])
	if title == "" {
		return 0, nil, invalid("a note needs a title")
	}
	if notebook == "" {
		return 0, nil, invalid("a note needs a notebook")
	}
	tags := texts(r.body["tags"])
	checklist := []object{}
	for _, text := range texts(r.body["checklist"]) {
		checklist = append(checklist, object{"text": text, "done": false})
	}
	id := newID("n")
	_, err := transact(func(tx any) (any, error) {
		_, err := run("note_insert", object{
			"id": id, "title": title, "body": body, "notebook": notebook, "author": r.user, "tags": tags,
			"words": countWords(body), "checklist": checklist, "embedding": noteVector(title, body, tags),
		}, tx)
		if err != nil {
			return nil, err
		}
		return nil, record(tx, r.user, "created", id)
	})
	if err != nil {
		return 0, nil, err
	}
	row, err := noteRow(id)
	if err != nil {
		return 0, nil, err
	}
	return 201, object{"row": row}, nil
}

func getNote(r *request, ids []string) (int, any, error) {
	row, err := noteRow(ids[0])
	if err != nil {
		return 0, nil, err
	}
	// A note with no words to speak of has no vector, and nothing is like it.
	var similar any = []any{}
	if has, _ := row["has_vector"].(bool); has {
		rows, err := run("note_similar", object{"id": ids[0], "k": 4}, nil)
		if err != nil {
			return 0, nil, err
		}
		if len(rows) > 0 {
			similar = field(rows[0], "similar")
		}
	}
	return 200, object{"row": row, "similar": similar}, nil
}

func putNote(r *request, ids []string) (int, any, error) {
	id := ids[0]
	title, body := r.body["title"], r.body["body"]
	if title != nil && textOf(title) == "" {
		return 0, nil, invalid("a note needs a title")
	}
	var notebook any
	if text, _ := r.body["notebook"].(string); text != "" {
		notebook = text
	}
	_, err := transact(func(tx any) (any, error) {
		rows, err := run("note_text", object{"id": id}, tx)
		if err != nil {
			return nil, err
		}
		if len(rows) == 0 {
			return nil, missing("note", id)
		}
		newTitle, newBody := textOf(field(rows[0], "title")), textOf(field(rows[0], "body"))
		if title != nil {
			newTitle = textOf(title)
		}
		if body != nil {
			newBody = textOf(body)
		}
		_, err = run("note_update", object{
			"id": id, "title": newTitle, "body": newBody, "notebook": notebook,
			"words": countWords(newBody), "embedding": noteVector(newTitle, newBody, texts(field(rows[0], "tags"))),
		}, tx)
		if err != nil {
			return nil, err
		}
		return nil, record(tx, r.user, "edited", id)
	})
	if err != nil {
		return 0, nil, err
	}
	row, err := noteRow(id)
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"row": row}, nil
}

func deleteNote(r *request, ids []string) (int, any, error) {
	id := ids[0]
	_, err := transact(func(tx any) (any, error) {
		rows, err := run("note_delete", object{"id": id}, tx)
		if err != nil {
			return nil, err
		}
		if len(rows) == 0 {
			return nil, missing("note", id)
		}
		return nil, record(tx, r.user, "deleted "+textOf(field(rows[0], "title")), nil)
	})
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"deleted": id}, nil
}

func postPin(r *request, ids []string) (int, any, error) {
	id := ids[0]
	row, err := transact(func(tx any) (any, error) {
		rows, err := run("note_pin", object{"id": id}, tx)
		if err != nil {
			return nil, err
		}
		if len(rows) == 0 {
			return nil, missing("note", id)
		}
		what := "unpinned"
		if pinned, _ := field(rows[0], "pinned").(bool); pinned {
			what = "pinned"
		}
		return rows[0], record(tx, r.user, what, id)
	})
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"row": row}, nil
}

func postTags(r *request, ids []string) (int, any, error) {
	id := ids[0]
	add, remove := textOf(r.body["add"]), textOf(r.body["remove"])
	if (add != "") == (remove != "") {
		return 0, nil, invalid("give a tag to add or a tag to remove")
	}
	query, tag, what := "tag_add", add, "tagged "+add
	if add == "" {
		query, tag, what = "tag_remove", remove, "untagged "+remove
	}
	row, err := transact(func(tx any) (any, error) {
		rows, err := run(query, object{"id": id, "tag": tag}, tx)
		if err != nil {
			return nil, err
		}
		if len(rows) == 0 {
			return nil, missing("note", id)
		}
		// The tags are part of what a note is about.
		now, err := run("note_text", object{"id": id}, tx)
		if err != nil {
			return nil, err
		}
		vector := noteVector(textOf(field(now[0], "title")), textOf(field(now[0], "body")), texts(field(now[0], "tags")))
		if _, err := run("note_embedding", object{"id": id, "embedding": vector}, tx); err != nil {
			return nil, err
		}
		return rows[0], record(tx, r.user, what, id)
	})
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"row": row}, nil
}

func postChecklist(r *request, ids []string) (int, any, error) {
	id := ids[0]
	add, toggle := textOf(r.body["add"]), r.body["toggle"]
	if (add != "") == (toggle != nil) {
		return 0, nil, invalid("give an item to add or the place of one to toggle")
	}
	row, err := transact(func(tx any) (any, error) {
		var rows []any
		var err error
		what := "added an item"
		if add != "" {
			rows, err = run("checklist_add", object{"id": id, "text": add}, tx)
		} else {
			what = "ticked an item"
			rows, err = run("checklist_toggle", object{"id": id, "place": whole(toggle, 0, 1, 10000)}, tx)
		}
		if err != nil {
			return nil, err
		}
		if len(rows) == 0 {
			return nil, missing("note", id)
		}
		return rows[0], record(tx, r.user, what, id)
	})
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"row": row}, nil
}

func getGraph(r *request, ids []string) (int, any, error) {
	if _, err := noteRow(ids[0]); err != nil {
		return 0, nil, err
	}
	return rowsOf("note_graph", object{"id": ids[0], "depth": r.number("depth", 3, 1, 10)})
}

func postLink(r *request, ids []string) (int, any, error) {
	source, target, kind := textOf(r.body["source"]), textOf(r.body["target"]), textOf(r.body["kind"])
	if kind == "" {
		kind = "see also"
	}
	if source == "" || target == "" || source == target {
		return 0, nil, invalid("a link runs from one note to another")
	}
	id := newID("l")
	_, err := transact(func(tx any) (any, error) {
		if _, err := run("link_insert", object{"id": id, "source": source, "target": target, "kind": kind}, tx); err != nil {
			return nil, err
		}
		return nil, record(tx, r.user, "linked to "+target, source)
	})
	if err != nil {
		return 0, nil, err
	}
	return 201, object{"row": object{"id": id}}, nil
}

func getSearch(r *request, ids []string) (int, any, error) {
	q := strings.TrimSpace(r.query.Get("q"))
	if q == "" {
		return 0, nil, invalid("say what to search for")
	}
	k := r.number("k", 5, 1, 50)
	meaning := []any{}
	if vector := embed(q); vector != nil {
		var err error
		if notebook := r.text("notebook"); notebook != nil {
			meaning, err = run("search_in_notebook", object{"q": vector, "k": k, "notebook": notebook}, nil)
		} else {
			meaning, err = run("search_all", object{"q": vector, "k": k}, nil)
		}
		if err != nil {
			return 0, nil, err
		}
	}
	words, err := run("search_words", object{"pattern": "%" + q + "%", "k": k}, nil)
	if err != nil {
		return 0, nil, err
	}
	return 200, object{"query": q, "meaning": meaning, "words": words}, nil
}

var stats = []string{"notebooks", "months", "authors", "longest", "shared_tags", "themes", "todos", "progress", "attention", "sizes", "owners"}

func getStats(r *request, ids []string) (int, any, error) {
	all := object{}
	for _, name := range stats {
		rows, err := run("stats_"+name, object{}, nil)
		if err != nil {
			return 0, nil, err
		}
		all[name] = rows
	}
	return 200, all, nil
}

func getActivity(r *request, ids []string) (int, any, error) {
	return rowsOf("activity_feed", object{"limit": r.number("limit", 20, 1, 200)})
}

func passOn(method, path string, body any) (int, any, error) {
	status, answer, err := owl(method, path, body)
	if err != nil {
		return 0, nil, err
	}
	if status != 200 {
		return 0, nil, failure(status, answer)
	}
	return 200, answer, nil
}

func getCatalogue(r *request, ids []string) (int, any, error) {
	return passOn("GET", "/v1/catalogue", nil)
}

func consoleText(r *request) (string, error) {
	query := textOf(r.body["query"])
	if query == "" {
		return "", invalid("write a query")
	}
	return query, nil
}

func postCheck(r *request, ids []string) (int, any, error) {
	query, err := consoleText(r)
	if err != nil {
		return 0, nil, err
	}
	return passOn("POST", "/v1/check", object{"query": query})
}

// What a person types is only ever read, and only for so long.
func consoleRun(query string) (int, any, error) {
	status, answer, err := owl("POST", "/v1/query", object{"query": query, "read_only": true, "max_ms": 2000, "max_rows": 5000})
	if err != nil {
		return 0, nil, err
	}
	if status != 200 {
		return 0, nil, failure(status, answer)
	}
	return 200, object{"rows": field(answer, "rows")}, nil
}

func postRun(r *request, ids []string) (int, any, error) {
	query, err := consoleText(r)
	if err != nil {
		return 0, nil, err
	}
	return consoleRun(query)
}

func postExplain(r *request, ids []string) (int, any, error) {
	query, err := consoleText(r)
	if err != nil {
		return 0, nil, err
	}
	return consoleRun(strings.TrimRight(strings.TrimSpace(query), ";") + "\n.explain()")
}

func postBackup(r *request, ids []string) (int, any, error) {
	return passOn("POST", "/v1/backups", object{})
}

func postSeed(r *request, ids []string) (int, any, error) {
	counted, err := run("seeded", object{}, nil)
	if err != nil {
		return 0, nil, err
	}
	if count, _ := field(counted[0], "count").(json.Number); count.String() != "0" {
		return 200, object{"seeded": false}, nil
	}
	text, err := os.ReadFile(filepath.Join(app, "seed.json"))
	if err != nil {
		return 0, nil, err
	}
	decoded, err := decode(text)
	if err != nil {
		return 0, nil, err
	}
	seed, _ := decoded.(object)
	notes, _ := seed["notes"].([]any)
	for _, item := range notes {
		note, _ := item.(object)
		body := textOf(note["body"])
		note["words"] = countWords(body)
		note["embedding"] = noteVector(textOf(note["title"]), body, texts(note["tags"]))
	}
	inserted := object{}
	for _, collection := range []string{"users", "notebooks", "notes", "links"} {
		status, answer, err := owl("POST", "/v1/insert", object{"collection": collection, "documents": seed[collection]})
		if err != nil {
			return 0, nil, err
		}
		if status != 200 {
			return 0, nil, failure(status, answer)
		}
		inserted[collection] = field(answer, "inserted")
	}
	return 200, object{"seeded": true, "inserted": inserted}, nil
}

// getQueries gives the app's own queries, so the page can show what it asked.
func getQueries(r *request, ids []string) (int, any, error) {
	names := make([]string, 0, len(queries))
	for name := range queries {
		names = append(names, name)
	}
	sort.Strings(names)
	rows := []object{}
	for _, name := range names {
		rows = append(rows, object{"name": name, "query": queries[name]})
	}
	return 200, object{"rows": rows}, nil
}

func getEmbed(r *request, ids []string) (int, any, error) {
	return 200, object{"vector": embed(strings.TrimSpace(r.query.Get("text")))}, nil
}

// A route is a method, the parts of its path, and what answers it. A part
// that begins with a colon stands for an id.
var routes = []struct {
	method, pattern string
	handler         handler
}{
	{"GET", "/api/health", getHealth},
	{"GET", "/api/users", getUsers},
	{"GET", "/api/notebooks", getNotebooks},
	{"POST", "/api/notebooks", postNotebook},
	{"DELETE", "/api/notebooks/:id", deleteOne("notebook_delete", "notebook")},
	{"GET", "/api/notes", getNotes},
	{"POST", "/api/notes", postNote},
	{"GET", "/api/notes/:id", getNote},
	{"PUT", "/api/notes/:id", putNote},
	{"DELETE", "/api/notes/:id", deleteNote},
	{"POST", "/api/notes/:id/pin", postPin},
	{"POST", "/api/notes/:id/tags", postTags},
	{"POST", "/api/notes/:id/checklist", postChecklist},
	{"GET", "/api/notes/:id/graph", getGraph},
	{"POST", "/api/links", postLink},
	{"DELETE", "/api/links/:id", deleteOne("link_delete", "link")},
	{"GET", "/api/search", getSearch},
	{"GET", "/api/tags", getTags},
	{"GET", "/api/stats", getStats},
	{"GET", "/api/activity", getActivity},
	{"GET", "/api/catalogue", getCatalogue},
	{"POST", "/api/console/check", postCheck},
	{"POST", "/api/console/run", postRun},
	{"POST", "/api/console/explain", postExplain},
	{"POST", "/api/backup", postBackup},
	{"POST", "/api/seed", postSeed},
	{"GET", "/api/queries", getQueries},
	{"GET", "/api/embed", getEmbed},
}

func findRoute(method, path string) (handler, []string) {
	parts := strings.Split(strings.Trim(path, "/"), "/")
	for _, route := range routes {
		wanted := strings.Split(strings.Trim(route.pattern, "/"), "/")
		if route.method != method || len(wanted) != len(parts) {
			continue
		}
		ids := []string{}
		matches := true
		for i, part := range wanted {
			if strings.HasPrefix(part, ":") {
				ids = append(ids, parts[i])
			} else if part != parts[i] {
				matches = false
				break
			}
		}
		if matches {
			return route.handler, ids
		}
	}
	return nil, nil
}

func allowAll(header http.Header) {
	header.Set("Access-Control-Allow-Origin", "*")
	header.Set("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, OPTIONS")
	header.Set("Access-Control-Allow-Headers", "Content-Type, X-User")
}

func sendJSON(w http.ResponseWriter, status int, body any) {
	var data bytes.Buffer
	encoder := json.NewEncoder(&data)
	encoder.SetEscapeHTML(false)
	if err := encoder.Encode(body); err != nil {
		status = 500
		data.Reset()
		data.WriteString(`{"error":{"code":"internal","message":"the answer could not be written"}}`)
	}
	allowAll(w.Header())
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	w.Write(data.Bytes())
}

func nothingAt(what string) object {
	return object{"error": object{"code": "not_found", "message": "there is nothing at " + what}}
}

var types = map[string]string{
	".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8", ".css": "text/css; charset=utf-8",
}

func serveFile(w http.ResponseWriter, path string) {
	web, _ := filepath.Abs(filepath.Join(app, "web"))
	name := strings.TrimLeft(path, "/")
	if name == "" {
		name = "index.html"
	}
	file := filepath.Join(web, filepath.FromSlash(name))
	info, err := os.Stat(file)
	if !strings.HasPrefix(file, web+string(filepath.Separator)) || err != nil || !info.Mode().IsRegular() {
		sendJSON(w, 404, nothingAt(path))
		return
	}
	data, err := os.ReadFile(file)
	if err != nil {
		sendJSON(w, 404, nothingAt(path))
		return
	}
	kind := types[filepath.Ext(file)]
	if kind == "" {
		kind = "application/octet-stream"
	}
	w.Header().Set("Content-Type", kind)
	w.Header().Set("Cache-Control", "no-store")
	w.Write(data)
}

func answer(w http.ResponseWriter, r *http.Request) {
	if r.Method == "OPTIONS" {
		allowAll(w.Header())
		w.WriteHeader(204)
		return
	}
	path := r.URL.Path
	if !strings.HasPrefix(path, "/api/") {
		if r.Method == "GET" {
			serveFile(w, path)
		} else {
			sendJSON(w, 404, nothingAt(path))
		}
		return
	}
	handle, ids := findRoute(r.Method, path)
	if handle == nil {
		sendJSON(w, 404, nothingAt(r.Method+" "+path))
		return
	}
	req := &request{query: r.URL.Query(), user: r.Header.Get("X-User"), body: object{}}
	if req.user == "" {
		req.user = "ada"
	}
	raw, _ := io.ReadAll(r.Body)
	if len(raw) > 0 {
		decoded, err := decode(raw)
		body, isObject := decoded.(object)
		if err != nil || !isObject {
			sendJSON(w, 400, object{"error": object{"code": "invalid_request", "message": "the body is not a JSON object"}})
			return
		}
		req.body = body
	}
	status, body, err := handle(req, ids)
	if err != nil {
		if refusal, ok := err.(*apiError); ok {
			sendJSON(w, refusal.status, refusal.body())
		} else {
			sendJSON(w, 500, object{"error": object{"code": "internal", "message": err.Error()}})
		}
		return
	}
	sendJSON(w, status, body)
}

func main() {
	address := "127.0.0.1:" + port
	log.Printf("notes (%s) on http://%s, asking Owl at %s", backend, address, owlURL)
	log.Fatal(http.ListenAndServe(address, http.HandlerFunc(answer)))
}
