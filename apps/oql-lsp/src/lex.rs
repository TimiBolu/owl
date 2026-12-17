//! A forgiving lexer for highlighting.
//!
//! The engine's tokenizer stops at the first thing it cannot read, which
//! is most of the time while someone is typing. This one never fails: it
//! cuts the text into spans and names what each looks like, so colours
//! stay put while the rest of the file is half written.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Comment,
    String,
    Number,
    Keyword,
    Function,
    Property,
    Variable,
    Parameter,
    Type,
    Operator,
    Class,
}

/// The legend sent to the editor. The index of a name here is the number
/// a [`Kind`] is sent as.
pub const LEGEND: [&str; 11] = [
    "comment", "string", "number", "keyword", "function", "property", "variable", "parameter", "type",
    "operator", "class",
];

impl Kind {
    pub fn index(self) -> u32 {
        self as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
}

/// Words that shape a statement.
const KEYWORDS: [&str; 47] = [
    "schema", "fn", "let", "drop", "transaction", "begin", "commit", "where", "select", "insert", "upsert",
    "update", "delete", "sort", "limit", "offset", "first", "exists", "group_by", "having", "nearest",
    "distinct", "explain", "walk", "and", "or", "not", "if", "then", "else", "match", "case", "in", "contains",
    "starts_with", "ends_with", "as", "on", "true", "false", "null", "asc", "desc", "nulls_last", "nulls_first",
    "check", "unique",
];

/// Words that are keywords after a dot and calls before a bracket.
const CALLED: [&str; 7] = ["count", "sum", "avg", "min", "max", "first", "exists"];

const TYPES: [&str; 12] = [
    "String", "Integer", "Float", "Boolean", "DateTime", "Object", "Any", "List", "Optional", "Ref", "Vector",
    "Date",
];

pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

pub fn keywords() -> &'static [&'static str] {
    &KEYWORDS
}

pub fn types() -> &'static [&'static str] {
    &TYPES
}

/// Cut `text` into coloured spans. `collections` are the names the
/// database knows, which are coloured as classes where they stand.
pub fn lex(text: &str, collections: &HashSet<String>) -> Vec<Span> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    // The last word that was a plain name or keyword, for `schema X` and `fn f`.
    let mut previous_word: Option<&str> = None;
    while i < bytes.len() {
        let c = bytes[i];
        let rest = &text[i..];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if rest.starts_with("//") || (rest.starts_with("--") && (rest.len() == 2 || rest.as_bytes()[2] == b' ' || rest.as_bytes()[2] == b'\n')) {
            let end = rest.find('\n').map_or(text.len(), |n| i + n);
            spans.push(Span { start: i, end, kind: Kind::Comment });
            i = end;
            continue;
        }
        if rest.starts_with("/*") {
            let end = rest[2..].find("*/").map_or(text.len(), |n| i + 2 + n + 2);
            spans.push(Span { start: i, end, kind: Kind::Comment });
            i = end;
            continue;
        }
        if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != c {
                if bytes[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(text.len());
            spans.push(Span { start: i, end, kind: Kind::String });
            i = end;
            continue;
        }
        if c == b'$' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            spans.push(Span { start: i, end: j, kind: Kind::Parameter });
            i = j;
            continue;
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || (bytes[j] == b'.' && bytes.get(j + 1).is_some_and(u8::is_ascii_digit))) {
                j += 1;
            }
            spans.push(Span { start: i, end: j, kind: Kind::Number });
            i = j;
            continue;
        }
        if c == b'.' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
            // `.a.b.c`: one span for each segment, so each can be told apart.
            let mut j = i;
            while j < bytes.len() && bytes[j] == b'.' && bytes.get(j + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
                let start = j;
                j += 1;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                let word = &text[start + 1..j];
                let called = text[j..].trim_start_matches([' ', '\t']).starts_with('(');
                let kind = if is_keyword(word) && !CALLED.contains(&word) {
                    Kind::Keyword
                } else if called || CALLED.contains(&word) && text[j..].trim_start().starts_with('{') {
                    Kind::Function
                } else {
                    Kind::Property
                };
                spans.push(Span { start, end: j, kind });
            }
            previous_word = None;
            i = j;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let word = &text[i..j];
            let after = text[j..].trim_start_matches([' ', '\t']);
            let called = after.starts_with('(');
            let kind = match previous_word {
                Some("schema" | "drop") => Kind::Class,
                Some("fn") => Kind::Function,
                _ if collections.contains(word) && !called => Kind::Class,
                _ if CALLED.contains(&word) && called => Kind::Function,
                _ if is_keyword(word) => Kind::Keyword,
                _ if TYPES.contains(&word) => Kind::Type,
                _ if called => Kind::Function,
                _ => Kind::Variable,
            };
            spans.push(Span { start: i, end: j, kind });
            previous_word = Some(word);
            i = j;
            continue;
        }
        previous_word = None;
        if b"=!<>+-*/%|&".contains(&c) {
            let mut j = i + 1;
            while j < bytes.len() && b"=>&|".contains(&bytes[j]) {
                j += 1;
            }
            spans.push(Span { start: i, end: j, kind: Kind::Operator });
            i = j;
            continue;
        }
        // Brackets, commas and anything else are left to the editor.
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str) -> Vec<(&str, Kind)> {
        let known: HashSet<String> = ["orders".to_string()].into();
        lex(text, &known).iter().map(|s| (&text[s.start..s.end], s.kind)).collect()
    }

    #[test]
    fn a_query_is_coloured_by_what_each_word_does() {
        assert_eq!(
            kinds(r#"orders.where { .total > $min }.count() // all"#),
            vec![
                ("orders", Kind::Class),
                (".where", Kind::Keyword),
                (".total", Kind::Property),
                (">", Kind::Operator),
                ("$min", Kind::Parameter),
                (".count", Kind::Function),
                ("// all", Kind::Comment),
            ]
        );
    }

    #[test]
    fn a_half_written_statement_is_still_coloured() {
        let spans = kinds("orders.where { .total > \"abc");
        assert_eq!(spans.last(), Some(&("\"abc", Kind::String)));
    }

    #[test]
    fn schema_and_fn_names_are_named_for_what_they_define() {
        assert_eq!(kinds("schema people { name: String }")[1], ("people", Kind::Class));
        assert_eq!(kinds("fn total(o: orders) { 1 }")[1], ("total", Kind::Function));
    }

    #[test]
    fn a_double_dash_comment_needs_a_space() {
        assert_eq!(kinds("-- note")[0].1, Kind::Comment);
        assert_eq!(kinds("a --b")[1].1, Kind::Operator);
    }
}
