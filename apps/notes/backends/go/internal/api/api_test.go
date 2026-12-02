package api

import (
	"encoding/json"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"

	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/config"
	"github.com/TimiBolu/owl/apps/notes/backends/go/internal/store"
	owl "github.com/TimiBolu/owl/drivers/go"
	"github.com/gin-gonic/gin"
)

// These tests cover what the backend answers by itself, with no Owl server
// behind it. What it answers with one is held by ../../../../conformance.py.

func backend(t *testing.T) (http.Handler, string) {
	t.Helper()
	gin.SetMode(gin.TestMode)
	// The app's folder is empty: no queries.oql, which the backend does
	// not read, and no seed or built page until a test puts one there.
	app := t.TempDir()
	// An address nothing listens on.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	owlURL := "http://" + listener.Addr().String()
	listener.Close()

	settings := config.Config{OwlURL: owlURL, OwlToken: "test-token", App: app}
	return Router(settings, store.Open(settings)), app
}

type refusal struct {
	Error struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func ask(t *testing.T, handler http.Handler, method, path, body string) *httptest.ResponseRecorder {
	t.Helper()
	request := httptest.NewRequest(method, path, strings.NewReader(body))
	answer := httptest.NewRecorder()
	handler.ServeHTTP(answer, request)
	return answer
}

func TestRefusalsHaveOneShape(t *testing.T) {
	handler, _ := backend(t)
	cases := []struct {
		method, path, body string
		status             int
		code, message      string
	}{
		{"GET", "/api/no-such-thing", "", 404, "not_found", "there is nothing at GET /api/no-such-thing"},
		{"PATCH", "/api/notes", "", 404, "not_found", "there is nothing at PATCH /api/notes"},
		{"GET", "/api/notes/", "", 404, "not_found", "there is nothing at GET /api/notes/"},
		{"POST", "/somewhere", "", 404, "not_found", "there is nothing at /somewhere"},
		{"GET", "/", "", 404, "not_found", "there is nothing at /"},
		{"GET", "/assets/missing.js", "", 404, "not_found", "there is nothing at /assets/missing.js"},
		{"POST", "/api/notes", "{not json", 400, "invalid_request", "the body is not a JSON object"},
		{"POST", "/api/notes", "[1, 2]", 400, "invalid_request", "the body is not a JSON object"},
		{"POST", "/api/notes", "null", 400, "invalid_request", "the body is not a JSON object"},
		{"POST", "/api/notes/n01/pin", `"text"`, 400, "invalid_request", "the body is not a JSON object"},
		{"POST", "/api/notes", "", 400, "invalid_request", "a note needs a title"},
		{"POST", "/api/notes", `{"title": "  ", "notebook": "work"}`, 400, "invalid_request", "a note needs a title"},
		{"POST", "/api/notes", `{"title": 5, "notebook": "work"}`, 400, "invalid_request", "a note needs a title"},
		{"POST", "/api/notes", `{"title": "A title"}`, 400, "invalid_request", "a note needs a notebook"},
		{"POST", "/api/notes", `{"title": "A title", "notebook": "work", "tags": "one"}`, 400, "invalid_request", "tags is not the kind of value expected"},
		{"PUT", "/api/notes/n01", `{"title": " "}`, 400, "invalid_request", "a note needs a title"},
		{"POST", "/api/notebooks", `{}`, 400, "invalid_request", "a notebook needs a name"},
		{"POST", "/api/notes/n01/tags", `{}`, 400, "invalid_request", "give a tag to add or a tag to remove"},
		{"POST", "/api/notes/n01/tags", `{"add": "a", "remove": "b"}`, 400, "invalid_request", "give a tag to add or a tag to remove"},
		{"POST", "/api/notes/n01/checklist", `{}`, 400, "invalid_request", "give an item to add or the place of one to toggle"},
		{"POST", "/api/notes/n01/checklist", `{"toggle": "two"}`, 400, "invalid_request", "toggle is not the kind of value expected"},
		{"POST", "/api/links", `{"source": "n01"}`, 400, "invalid_request", "a link runs from one note to another"},
		{"POST", "/api/links", `{"source": "n01", "target": " n01 "}`, 400, "invalid_request", "a link runs from one note to another"},
		{"POST", "/api/console/run", `{"query": ""}`, 400, "invalid_request", "write a query"},
		{"GET", "/api/search?q=%20", "", 400, "invalid_request", "say what to search for"},
	}
	for _, c := range cases {
		answer := ask(t, handler, c.method, c.path, c.body)
		var got refusal
		if err := json.Unmarshal(answer.Body.Bytes(), &got); err != nil {
			t.Errorf("%s %s %s: not JSON: %s", c.method, c.path, c.body, answer.Body)
			continue
		}
		if answer.Code != c.status || got.Error.Code != c.code || got.Error.Message != c.message {
			t.Errorf("%s %s %s: got %d %s %q", c.method, c.path, c.body, answer.Code, got.Error.Code, got.Error.Message)
		}
	}
}

func TestAnOwlServerThatDoesNotAnswerIsA502(t *testing.T) {
	handler, _ := backend(t)
	for _, path := range []string{"/api/health", "/api/users", "/api/catalogue"} {
		answer := ask(t, handler, "GET", path, "")
		var got refusal
		_ = json.Unmarshal(answer.Body.Bytes(), &got)
		if answer.Code != 502 || got.Error.Code != "owl_unreachable" || !strings.Contains(got.Error.Message, "did not answer") {
			t.Errorf("%s: got %d %s", path, answer.Code, answer.Body)
		}
	}
	// A change, which opens a transaction first.
	answer := ask(t, handler, "POST", "/api/notes/n01/pin", "")
	if answer.Code != 502 {
		t.Errorf("a change: got %d %s", answer.Code, answer.Body)
	}
}

func TestCORS(t *testing.T) {
	handler, _ := backend(t)
	for _, path := range []string{"/api/notes", "/api/no-such-thing", "/"} {
		answer := ask(t, handler, "OPTIONS", path, "")
		header := answer.Header()
		if answer.Code != 204 || header.Get("Access-Control-Allow-Origin") != "*" ||
			header.Get("Access-Control-Allow-Methods") != "GET, POST, PUT, DELETE, OPTIONS" ||
			header.Get("Access-Control-Allow-Headers") != "Content-Type, X-User" {
			t.Errorf("OPTIONS %s: %d %v", path, answer.Code, header)
		}
	}
	if origin := ask(t, handler, "GET", "/api/embed?text=owl", "").Header().Get("Access-Control-Allow-Origin"); origin != "*" {
		t.Errorf("an answer allows the origin %q", origin)
	}
}

func TestTheBuiltPageIsServed(t *testing.T) {
	handler, app := backend(t)
	// Before the page is built there is nothing, and that is not a crash.
	if answer := ask(t, handler, "GET", "/", ""); answer.Code != 404 {
		t.Fatalf("with no dist folder: %d", answer.Code)
	}
	dist := filepath.Join(app, "web", "dist")
	if err := os.MkdirAll(filepath.Join(dist, "assets"), 0o755); err != nil {
		t.Fatal(err)
	}
	files := map[string]string{"index.html": "<!doctype html><title>Notes</title>", "assets/app.js": "console.log(1)"}
	for name, content := range files {
		if err := os.WriteFile(filepath.Join(dist, name), []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for path, want := range map[string]string{"/": files["index.html"], "/index.html": files["index.html"], "/assets/app.js": files["assets/app.js"]} {
		answer := ask(t, handler, "GET", path, "")
		if answer.Code != 200 || answer.Body.String() != want {
			t.Errorf("GET %s: %d %q", path, answer.Code, answer.Body)
		}
	}
	if kind := ask(t, handler, "GET", "/", "").Header().Get("Content-Type"); !strings.HasPrefix(kind, "text/html") {
		t.Errorf("the page is served as %q", kind)
	}
	if kind := ask(t, handler, "GET", "/assets/app.js", "").Header().Get("Content-Type"); !strings.Contains(kind, "javascript") {
		t.Errorf("a script is served as %q", kind)
	}
	// A folder is not a file, and nothing outside dist is reachable.
	for _, path := range []string{"/assets", "/assets/", "/../../queries.oql", "/assets/../../../queries.oql"} {
		request := httptest.NewRequest("GET", "/", nil)
		request.URL.Path = path
		answer := httptest.NewRecorder()
		handler.ServeHTTP(answer, request)
		if answer.Code != 404 {
			t.Errorf("GET %s: %d %q", path, answer.Code, answer.Body)
		}
	}
}

func TestEmbedAndQueriesNeedNoOwl(t *testing.T) {
	handler, _ := backend(t)
	var embedded struct {
		Vector []float64 `json:"vector"`
	}
	answer := ask(t, handler, "GET", "/api/embed?text=Jollof+rice", "")
	if err := json.Unmarshal(answer.Body.Bytes(), &embedded); err != nil || len(embedded.Vector) != 64 {
		t.Fatalf("%d %s", answer.Code, answer.Body)
	}
	if body := ask(t, handler, "GET", "/api/embed?text=of+the", "").Body.String(); strings.TrimSpace(body) != `{"vector":null}` {
		t.Fatalf("no words: %s", body)
	}
}

// The queries are those of the generated file, sent by name. queries.oql
// is read here only to say what the answer should be: the backend was
// given a folder without it.
func TestTheQueriesAreAnsweredWithoutTheFile(t *testing.T) {
	handler, _ := backend(t)
	answer := ask(t, handler, "GET", "/api/queries", "")
	var got struct {
		Rows []struct {
			Name  string `json:"name"`
			Query string `json:"query"`
		} `json:"rows"`
	}
	if err := json.Unmarshal(answer.Body.Bytes(), &got); err != nil || answer.Code != 200 {
		t.Fatalf("%d %s", answer.Code, answer.Body)
	}
	file, err := owl.LoadQueries(filepath.Join("..", "..", "..", "..", "queries.oql"))
	if err != nil {
		t.Fatal(err)
	}
	names := file.Names()
	sort.Strings(names)
	if len(got.Rows) != len(names) || len(names) == 0 {
		t.Fatalf("%d queries answered, %d in queries.oql", len(got.Rows), len(names))
	}
	for index, name := range names {
		text, _ := file.Get(name)
		if got.Rows[index].Name != name || got.Rows[index].Query != text {
			t.Errorf("query %d: got %s, want %s:\n%s", index, got.Rows[index].Name, name, got.Rows[index].Query)
		}
	}
	// The shape: an object with rows, each a name and then its query.
	if start := `{"rows":[{"name":"` + names[0] + `","query":"`; !strings.HasPrefix(answer.Body.String(), start) {
		t.Errorf("the answer begins %.80s, not %s", answer.Body, start)
	}
}
