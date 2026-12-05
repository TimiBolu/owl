// Owlgen writes a Go function for every named query in a queries file.
//
//	owlgen -queries queries.oql -out notesdb/queries.go -package notesdb
//
// It asks an Owl server that holds the schema what each query takes and
// gives, and writes a function with typed parameters and typed rows. A
// query the schema does not accept stops it, naming the query, so a field
// renamed in the schema is found when the code is made and not when a
// request runs. The server is read from -url and -token, or OWL_URL and
// OWL_TOKEN.
//
// The queries stay in OQL, in the one file every language reads. Nothing
// here builds a query.
//
// Every name the file written declares must be one thing. Owlgen stops,
// and writes nothing, when a name is given twice in the queries file, when
// two queries would have the same Go name, or when a query would have a
// name the file keeps for itself: Verify, Queries, Query.
package main

import (
	"bytes"
	"context"
	"flag"
	"fmt"
	"go/format"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	owl "github.com/TimiBolu/owl/drivers/go"
)

func main() {
	queries := flag.String("queries", "queries.oql", "the file of named queries")
	out := flag.String("out", "queries_owl.go", "the Go file to write")
	pkg := flag.String("package", "", "the package of the file written; by default the name of its directory")
	url := flag.String("url", os.Getenv("OWL_URL"), "an Owl server that holds the schema")
	token := flag.String("token", os.Getenv("OWL_TOKEN"), "that server's token")
	flag.Parse()
	if err := run(*queries, *out, *pkg, *url, *token); err != nil {
		fmt.Fprintln(os.Stderr, "owlgen:", err)
		os.Exit(1)
	}
}

// query is one named query and what the server said of it.
type query struct {
	name string
	// line is where the file names it, counted from 1.
	line    int
	doc     []string
	text    string
	checked *owl.Checked
}

func run(path, out, pkg, url, token string) error {
	if url == "" {
		return fmt.Errorf("no server: give -url or set OWL_URL to an Owl server that holds the schema")
	}
	source, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	if pkg == "" {
		absolute, err := filepath.Abs(out)
		if err != nil {
			return err
		}
		pkg = filepath.Base(filepath.Dir(absolute))
	}
	found, err := read(string(source))
	if err != nil {
		return fmt.Errorf("%s: %w", path, err)
	}
	if len(found) == 0 {
		return fmt.Errorf("%s has no query: one begins at a line `-- name: <name>`", path)
	}
	if err := clashes(found); err != nil {
		return fmt.Errorf("%s: %w", path, err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
	defer cancel()
	db := owl.New(url, owl.WithToken(token))
	var refused []string
	for index := range found {
		checked, err := db.Check(ctx, found[index].text)
		if err != nil {
			return fmt.Errorf("ask the server about %s: %w", found[index].name, err)
		}
		if !checked.OK {
			refused = append(refused, fmt.Sprintf("  %s: %s", found[index].name, problem(checked)))
			continue
		}
		found[index].checked = checked
	}
	if len(refused) > 0 {
		return fmt.Errorf("the schema does not accept %d of the queries in %s:\n%s", len(refused), path, strings.Join(refused, "\n"))
	}
	code, err := render(pkg, filepath.Base(path), found)
	if err != nil {
		return err
	}
	return os.WriteFile(out, code, 0o644)
}

func problem(checked *owl.Checked) string {
	if reason := checked.Reason(); reason != "" {
		return reason
	}
	return string(checked.Problem)
}

// read gives the queries of a file in the order they are written, each
// with the comment that stands above its text. The text of a query is
// what the driver's ParseQueries gives for it. A name given twice is an
// error: which of the two texts was meant is not for owlgen to choose.
func read(source string) ([]query, error) {
	texts := owl.ParseQueries(source)
	var found []query
	var current *query
	inComment := false
	lines := map[string]int{}
	for index, line := range strings.Split(source, "\n") {
		line = strings.TrimSuffix(line, "\r")
		if rest, named := strings.CutPrefix(line, "-- name:"); named {
			name := strings.TrimSpace(rest)
			if name == "" {
				return nil, fmt.Errorf("line %d names a query nothing: write `-- name: <name>`", index+1)
			}
			if first, twice := lines[name]; twice {
				return nil, fmt.Errorf("the name %s is given to two queries, at line %d and at line %d: a name is one query's", name, first, index+1)
			}
			lines[name] = index + 1
			found = append(found, query{name: name, line: index + 1})
			current, inComment = &found[len(found)-1], true
			continue
		}
		if current == nil {
			continue
		}
		if comment, is := strings.CutPrefix(line, "--"); is && inComment {
			current.doc = append(current.doc, strings.TrimSpace(comment))
		} else {
			inComment = false
		}
	}
	for index := range found {
		found[index].text, _ = texts.Get(found[index].name)
	}
	return found, nil
}

// own are the names the file written declares for itself, and what each
// is, as an error says it.
var own = map[string]string{
	"Verify":  "the check a program makes when it starts",
	"Queries": "the function that gives the queries",
	"Query":   "the type of a query's name and text",
	"made":    "the table of the queries",
}

// declared are the names a query has in the file written, with what each
// is. All of them are counted whether or not this query uses them, so a
// clash does not come and go as a query gains a parameter or typed rows.
func declared(one query) [][2]string {
	name := goName(one.name)
	return [][2]string{
		{name, "function"},
		{name + "As", "As function"},
		{name + "Params", "parameters"},
		{name + "Row", "row"},
		{lowerFirst(name) + "Query", "text"},
	}
}

// clashes is an error when two queries would be written under one Go
// name, or a query under a name the file keeps for itself.
func clashes(queries []query) error {
	type owner struct {
		query query
		what  string
	}
	taken := map[string]owner{}
	for _, one := range queries {
		for _, name := range declared(one) {
			if what, kept := own[name[0]]; kept {
				return fmt.Errorf("the query %s (line %d) would have the Go name %s for its %s, which the file written keeps for %s: give the query another name",
					one.name, one.line, name[0], name[1], what)
			}
			if other, is := taken[name[0]]; is {
				return fmt.Errorf("the queries %s (line %d) and %s (line %d) would both have the Go name %s, the first for its %s and the second for its %s: give one of them another name",
					other.query.name, other.query.line, one.name, one.line, name[0], other.what, name[1])
			}
			taken[name[0]] = owner{one, name[1]}
		}
	}
	return nil
}

func render(pkg, file string, queries []query) ([]byte, error) {
	var body bytes.Buffer
	imports := map[string]bool{"context": true, "fmt": true, "strings": true, `owl "github.com/TimiBolu/owl/drivers/go"`: true}
	for _, one := range queries {
		renderQuery(&body, imports, one)
	}
	renderVerify(&body, file, queries)

	var code bytes.Buffer
	fmt.Fprintf(&code, "// Code generated by owlgen from %s; DO NOT EDIT.\n\n", file)
	fmt.Fprintf(&code, "package %s\n\nimport (\n", pkg)
	paths := make([]string, 0, len(imports))
	for path := range imports {
		paths = append(paths, path)
	}
	sort.Slice(paths, func(i, j int) bool {
		return strings.Trim(strings.TrimPrefix(paths[i], "owl "), `"`) < strings.Trim(strings.TrimPrefix(paths[j], "owl "), `"`)
	})
	for _, path := range paths {
		if strings.Contains(path, " ") {
			fmt.Fprintf(&code, "\t%s\n", path)
		} else {
			fmt.Fprintf(&code, "\t%q\n", path)
		}
	}
	code.WriteString(")\n\n")
	code.Write(body.Bytes())
	formatted, err := format.Source(code.Bytes())
	if err != nil {
		return nil, fmt.Errorf("the code written is not Go (this is a fault in owlgen): %w\n%s", err, code.String())
	}
	return formatted, nil
}

func renderQuery(out *bytes.Buffer, imports map[string]bool, one query) {
	name := goName(one.name)
	constant := lowerFirst(name) + "Query"
	checked := one.checked

	fmt.Fprintf(out, "// %s is the text of the query %s.\n", constant, one.name)
	fmt.Fprintf(out, "const %s = %s\n\n", constant, literal(one.text))

	params := ""
	taken := fieldNames(checked.Takes)
	if len(checked.Takes) > 0 {
		params = name + "Params"
		fmt.Fprintf(out, "// %s is what the query %s takes.\n", params, one.name)
		fmt.Fprintf(out, "type %s struct {\n", params)
		for index, field := range checked.Takes {
			fmt.Fprintf(out, "\t%s %s\n", taken[index], goType(field.Type, true, imports))
		}
		out.WriteString("}\n\n")
	}

	// A row with a field whose name JSON cannot be told to read is given
	// as the server wrote it, like a row the server could not type.
	row := "json.RawMessage"
	if fields, can := structFields(checked.Gives, false, imports); can && checked.Gives != nil {
		row = name + "Row"
		fmt.Fprintf(out, "// %s is a row the query %s gives.\n", row, one.name)
		fmt.Fprintf(out, "type %s struct {\n", row)
		for _, field := range fields {
			fmt.Fprintf(out, "\t%s\n", field)
		}
		out.WriteString("}\n\n")
	} else {
		imports["encoding/json"] = true
	}
	typed := row != "json.RawMessage"

	for _, line := range one.doc {
		fmt.Fprintf(out, "// %s\n", line)
	}
	if len(one.doc) > 0 {
		out.WriteString("//\n")
	}
	kind := "reads"
	if checked.Writes {
		kind = "writes"
	}
	switch {
	case checked.One:
		fmt.Fprintf(out, "// %s runs the query %s, which %s and gives one row, or owl.ErrNoRow.\n", name, one.name, kind)
	case !typed:
		fmt.Fprintf(out, "// %s runs the query %s, which %s. Its rows are given as the server wrote them.\n", name, one.name, kind)
	default:
		fmt.Fprintf(out, "// %s runs the query %s, which %s.\n", name, one.name, kind)
	}
	fmt.Fprintf(out, "// db is a *owl.Client, or a *owl.Tx to run it in a transaction.\n")

	signature := "ctx context.Context, db owl.Querier"
	if params != "" {
		signature += ", p " + params
	}
	arguments := "nil"
	if params != "" {
		var pairs []string
		for index, field := range checked.Takes {
			pairs = append(pairs, fmt.Sprintf("%q: p.%s", field.Name, taken[index]))
		}
		arguments = "owl.Params{" + strings.Join(pairs, ", ") + "}"
	}
	options := ""
	if !checked.Writes {
		options = ", owl.Reads()"
	}
	pass := "ctx, db"
	if params != "" {
		pass += ", p"
	}
	if checked.One {
		fmt.Fprintf(out, "func %s(%s) (%s, error) {\n", name, signature, row)
		fmt.Fprintf(out, "\treturn %sAs[%s](%s)\n}\n\n", name, row, pass)
	} else {
		fmt.Fprintf(out, "func %s(%s) ([]%s, error) {\n", name, signature, row)
		fmt.Fprintf(out, "\treturn %sAs[%s](%s)\n}\n\n", name, row, pass)
	}

	// The same, with the row's type the caller's to choose.
	fmt.Fprintf(out, "// %sAs is %s with each row decoded as T: json.RawMessage for the row as\n", name, name)
	fmt.Fprintf(out, "// the server wrote it, to pass on unchanged, or a type of your own.\n")
	if checked.One {
		fmt.Fprintf(out, "func %sAs[T any](%s) (T, error) {\n", name, signature)
		fmt.Fprintf(out, "\treturn owl.One[T](ctx, db, %s, %s%s)\n}\n\n", constant, arguments, options)
	} else {
		fmt.Fprintf(out, "func %sAs[T any](%s) ([]T, error) {\n", name, signature)
		fmt.Fprintf(out, "\treturn owl.Many[T](ctx, db, %s, %s%s)\n}\n\n", constant, arguments, options)
	}
}

// renderVerify writes the queries as a program can list them, and the
// check a program makes when it starts: that the server it has reached
// still takes and gives what this file was made for. Both read one table.
func renderVerify(out *bytes.Buffer, file string, queries []query) {
	out.WriteString("// made is each query of this file in the order " + file + " has them, with what it\n")
	out.WriteString("// took and gave when the file was written.\n")
	out.WriteString("var made = []struct{ name, text, signature string }{\n")
	for _, one := range queries {
		fmt.Fprintf(out, "\t{%q, %sQuery, %q},\n", one.name, lowerFirst(goName(one.name)), owl.Signature(one.checked))
	}
	out.WriteString("}\n\n")
	out.WriteString("// Query is one query of " + file + ": the name it has there and its text.\n")
	out.WriteString(`type Query struct {
	Name string
	Text string
}

// Queries gives every query this file has a function for, in the order
`)
	out.WriteString("// " + file + " has them. A program that shows or lists its queries reads them\n")
	out.WriteString(`// here and has no need of the file when it runs. The slice is the caller's
// own.
func Queries() []Query {
	queries := make([]Query, len(made))
	for index, query := range made {
		queries[index] = Query{Name: query.name, Text: query.text}
	}
	return queries
}

// Verify asks the server about every query in this file and compares the
// answer with what the file was written for. It returns an error that
// names each query the server no longer accepts, or now takes or gives
// something else: the schema has moved on, and this file is to be made
// again. Call it once when the program starts.
func Verify(ctx context.Context, db *owl.Client) error {
	var changed []string
	for _, query := range made {
		checked, err := db.Check(ctx, query.text)
		if err != nil {
			return err
		}
		switch {
		case !checked.OK:
			changed = append(changed, query.name+": the server does not accept it: "+checked.Reason())
		case owl.Signature(checked) != query.signature:
			changed = append(changed, query.name+": was "+query.signature+"; is "+owl.Signature(checked))
		}
	}
	if len(changed) == 0 {
		return nil
	}
	return fmt.Errorf("the queries no longer fit the schema; run owlgen again:\n  %s", strings.Join(changed, "\n  "))
}
`)
}

// goType is the Go type for a type written as a schema writes it. A type
// not known is json.RawMessage in a row, so that nothing is lost, and any
// in a parameter, so that anything can be given.
//
// An object is a struct, to any depth: one inside another, a list of
// them, one that holds lists. An optional object is a pointer to its
// struct.
func goType(declared string, param bool, imports map[string]bool) string {
	declared = strings.TrimSpace(declared)
	inside := func(prefix string) (string, bool) {
		if strings.HasPrefix(declared, prefix+"(") && strings.HasSuffix(declared, ")") {
			return declared[len(prefix)+1 : len(declared)-1], true
		}
		return "", false
	}
	unknown := func() string {
		if param {
			return "any"
		}
		imports["encoding/json"] = true
		return "json.RawMessage"
	}
	switch declared {
	case "String":
		return "string"
	case "Integer":
		return "int64"
	case "Float":
		return "float64"
	case "Boolean":
		return "bool"
	case "DateTime":
		imports["time"] = true
		return "time.Time"
	}
	if _, is := inside("Ref"); is {
		// A reference is the id of the row it points at.
		return "string"
	}
	if _, is := inside("Vector"); is {
		return "[]float32"
	}
	if declared == "Point" {
		// A point is [latitude, longitude].
		return "[2]float64"
	}
	if inner, is := inside("Optional"); is {
		of := goType(inner, param, imports)
		// A slice, any and json.RawMessage can be nil as they are, and a
		// pointer to a pointer says nothing more than one does.
		if strings.HasPrefix(of, "[]") || strings.HasPrefix(of, "*") || of == "any" || of == "json.RawMessage" {
			return of
		}
		return "*" + of
	}
	if inner, is := inside("List"); is {
		return "[]" + goType(inner, param, imports)
	}
	if strings.HasPrefix(declared, "{") && strings.HasSuffix(declared, "}") {
		var fields []owl.Typed
		for _, part := range split(declared[1 : len(declared)-1]) {
			name, of, found := strings.Cut(part, ":")
			if !found {
				return unknown()
			}
			fields = append(fields, owl.Typed{Name: strings.TrimSpace(name), Type: of})
		}
		written, can := structFields(fields, param, imports)
		if !can {
			return unknown()
		}
		if len(written) == 0 {
			return "struct{}"
		}
		return "struct { " + strings.Join(written, "; ") + " }"
	}
	return unknown()
}

// structFields writes the fields of a struct, each with the tag that
// reads it from JSON under the name the server gives it. can is false
// when a name is one a tag cannot hold, such as one with a comma or a
// quote in it: the struct would then lose that field without a word, so
// the caller gives the whole value as the server wrote it.
func structFields(fields []owl.Typed, param bool, imports map[string]bool) (written []string, can bool) {
	names := fieldNames(fields)
	for index, field := range fields {
		tag, can := jsonTag(field.Name)
		if !can {
			return nil, false
		}
		written = append(written, fmt.Sprintf("%s %s `json:\"%s\"`", names[index], goType(field.Type, param, imports), tag))
	}
	return written, true
}

// fieldNames gives each field a Go name that is its alone in its struct.
// Names that come out the same in Go, as first_name and first-name do,
// are told apart by a number: FirstName, FirstName2.
func fieldNames(fields []owl.Typed) []string {
	names := make([]string, len(fields))
	seen := map[string]bool{}
	for index, field := range fields {
		name := goName(field.Name)
		for number := 2; seen[name]; number++ {
			name = goName(field.Name) + strconv.Itoa(number)
		}
		seen[name] = true
		names[index] = name
	}
	return names
}

// jsonTag is what stands in a field's json tag for a name, and whether a
// tag can hold the name at all. encoding/json reads a tag's name only
// when it is made of letters, digits and a few signs, and reads "-" alone
// as "leave this field out".
func jsonTag(name string) (string, bool) {
	if name == "" {
		return "", false
	}
	if name == "-" {
		return "-,", true
	}
	for _, char := range name {
		if !unicode.IsLetter(char) && !unicode.IsDigit(char) && !strings.ContainsRune("!#$%&()*+-./:;<=>?@[]^_{|}~ ", char) {
			return "", false
		}
	}
	return name, true
}

// split cuts a list at the commas that are not inside brackets.
func split(list string) []string {
	var parts []string
	depth, start := 0, 0
	for index, char := range list {
		switch char {
		case '(', '{':
			depth++
		case ')', '}':
			depth--
		case ',':
			if depth == 0 {
				parts = append(parts, list[start:index])
				start = index + 1
			}
		}
	}
	if strings.TrimSpace(list[start:]) != "" {
		parts = append(parts, list[start:])
	}
	return parts
}

// initialisms are the words Go writes in capitals.
var initialisms = map[string]string{"id": "ID", "url": "URL", "ip": "IP", "api": "API", "json": "JSON", "html": "HTML", "uuid": "UUID"}

// goName turns notes_list into NotesList and notebook_id into NotebookID.
// What it gives is always a Go name that is exported: anything in the
// name that is not a letter or a digit ends a word and is left out, and
// a name that would not begin with a capital has an X put before it.
func goName(name string) string {
	var out strings.Builder
	words := strings.FieldsFunc(name, func(char rune) bool { return !unicode.IsLetter(char) && !unicode.IsDigit(char) })
	for _, word := range words {
		if upper, is := initialisms[strings.ToLower(word)]; is {
			out.WriteString(upper)
			continue
		}
		first, size := utf8.DecodeRuneInString(word)
		out.WriteRune(unicode.ToUpper(first))
		out.WriteString(word[size:])
	}
	if first, _ := utf8.DecodeRuneInString(out.String()); !unicode.IsUpper(first) {
		return "X" + out.String()
	}
	return out.String()
}

func lowerFirst(name string) string {
	first, size := utf8.DecodeRuneInString(name)
	return string(unicode.ToLower(first)) + name[size:]
}

// literal writes text as a Go string, between backticks where it can be.
func literal(text string) string {
	if strings.Contains(text, "`") {
		return strconv.Quote(text)
	}
	return "`" + text + "`"
}
