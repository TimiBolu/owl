use std::collections::HashMap;
use std::path::Path;

use crate::Error;

/// Queries kept in a file and asked for by name, so that a program holds
/// no query text of its own.
///
/// ```text
/// -- name: order_by_id
/// -- A line that starts with two dashes is a comment.
/// orders.where { .id == $id }
///
/// -- name: orders_count
/// orders.count()
/// ```
///
/// A query starts at its `-- name:` line and runs to the next one. Comment
/// lines are dropped and the text is trimmed.
#[derive(Clone, Debug, Default)]
pub struct Queries {
    names: Vec<String>,
    texts: HashMap<String, String>,
}

impl Queries {
    /// Read the queries in a file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|source| Error::ReadQueries { path: path.to_path_buf(), source })?;
        Ok(Self::parse(&text))
    }

    /// Read the queries in a file's text.
    pub fn parse(text: &str) -> Self {
        let mut queries = Queries::default();
        let mut name: Option<&str> = None;
        let mut lines: Vec<&str> = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("-- name:") {
                if let Some(name) = name {
                    queries.add(name, &lines);
                }
                name = Some(rest.trim());
                lines.clear();
            } else if name.is_some() && !line.starts_with("--") {
                lines.push(line);
            }
        }
        if let Some(name) = name {
            queries.add(name, &lines);
        }
        queries
    }

    fn add(&mut self, name: &str, lines: &[&str]) {
        let text = lines.join("\n").trim().to_string();
        // A name given twice keeps its first place and its last text.
        if self.texts.insert(name.to_string(), text).is_none() {
            self.names.push(name.to_string());
        }
    }

    /// The text of a query. Asking for a name the file does not hold is an
    /// error, [`Error::UnknownQuery`].
    pub fn get(&self, name: &str) -> Result<&str, Error> {
        self.texts.get(name).map(String::as_str).ok_or_else(|| Error::UnknownQuery(name.to_string()))
    }

    /// The names, in the order the file gives them.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Each name and its text, in the order the file gives them.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.names.iter().map(|name| (name.as_str(), self.texts[name].as_str()))
    }

    /// How many queries there are.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// Read the named queries in a file. The same as [`Queries::load`].
pub fn load_queries(path: impl AsRef<Path>) -> Result<Queries, Error> {
    Queries::load(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "-- A heading, which belongs to no query.\nstray text\n\n-- name: second_thing\n-- why it is here\norders\n  .count()\n\n\n-- name:first_thing  \r\norders.where { .id == $id } -- kept: not at the start of a line\r\n-- name: empty\n";

    #[test]
    fn a_query_runs_from_its_name_to_the_next() {
        let queries = Queries::parse(FILE);
        assert_eq!(queries.names(), ["second_thing", "first_thing", "empty"]);
        assert_eq!(queries.get("second_thing").unwrap(), "orders\n  .count()");
        assert_eq!(
            queries.get("first_thing").unwrap(),
            "orders.where { .id == $id } -- kept: not at the start of a line"
        );
        assert_eq!(queries.get("empty").unwrap(), "");
        assert_eq!(queries.len(), 3);
        assert_eq!(queries.iter().next(), Some(("second_thing", "orders\n  .count()")));
    }

    #[test]
    fn an_unknown_name_is_an_error() {
        let error = Queries::parse(FILE).get("no_such").unwrap_err();
        assert!(matches!(&error, Error::UnknownQuery(name) if name == "no_such"));
        assert_eq!(error.code(), "unknown_query");
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let error = load_queries("/no/such/folder/queries.oql").unwrap_err();
        assert!(matches!(error, Error::ReadQueries { .. }));
    }
}
