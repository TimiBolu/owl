package owl

import (
	"fmt"
	"os"
	"strings"
)

// Queries are statements kept in a file under names, so that a program
// holds no query text of its own:
//
//	-- name: open_orders
//	-- Orders not yet sent, oldest first.
//	orders.where { .sent is null && .customer == $who }
//	  .sort { .placed.asc }
//
//	-- name: order_count
//	orders.count()
//
// A query starts at its `-- name:` line and runs to the next one. Other
// lines that start with `--` are comments and are left out.
type Queries struct {
	names []string
	text  map[string]string
}

// LoadQueries reads the named queries in the file at path.
func LoadQueries(path string) (*Queries, error) {
	source, err := os.ReadFile(path)
	if err != nil {
		return nil, fmt.Errorf("owl: read queries: %w", err)
	}
	return ParseQueries(string(source)), nil
}

// ParseQueries reads named queries from the text of a queries file.
func ParseQueries(source string) *Queries {
	queries := &Queries{text: map[string]string{}}
	name := ""
	var lines []string
	keep := func() {
		if name == "" {
			return
		}
		if _, known := queries.text[name]; !known {
			queries.names = append(queries.names, name)
		}
		queries.text[name] = strings.TrimSpace(strings.Join(lines, "\n"))
	}
	for _, line := range strings.Split(source, "\n") {
		line = strings.TrimSuffix(line, "\r")
		if rest, named := strings.CutPrefix(line, "-- name:"); named {
			keep()
			name, lines = strings.TrimSpace(rest), nil
		} else if name != "" && !strings.HasPrefix(line, "--") {
			lines = append(lines, line)
		}
	}
	keep()
	return queries
}

// Get gives the text of the query with this name. A name the file does not
// have is an error.
func (q *Queries) Get(name string) (string, error) {
	text, known := q.text[name]
	if !known {
		return "", fmt.Errorf("owl: there is no query named %q", name)
	}
	return text, nil
}

// Names gives the names of the queries in the order the file has them.
func (q *Queries) Names() []string {
	return append([]string(nil), q.names...)
}
