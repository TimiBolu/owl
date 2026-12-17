//! A formatter for OQL.
//!
//! It works on the tokens of the text, not on the parsed query, because
//! the parsed form has lost the comments and has written a block as a
//! chain. Layout is the usual one for brace languages: what fits on a
//! line (100 columns) stays on one, and what does not is broken at its
//! brackets, at `&&` and `||`, at `->`, and between the stages of a chain.
//!
//! A statement is only replaced if the engine's parser reads the new text
//! as the very same statement as the old, so the formatter cannot change
//! what a query means. A statement that does not parse is left as it is.

use owl_db::parser::{parse_oql_file, split_statements_with_lines};

const WIDTH: usize = 100;
const INDENT: usize = 2;

// ---- tokens ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Word,
    Path,
    Str,
    LineComment,
    BlockComment,
    Open,
    Close,
    Comma,
    Semi,
    Colon,
    Op,
}

#[derive(Clone, Debug)]
struct Tok {
    text: String,
    kind: Kind,
    /// Whitespace, or a newline, came before it.
    space: bool,
    newline: bool,
}

fn lex(text: &str) -> Vec<Tok> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let (mut i, mut space, mut newline) = (0, false, false);
    let word_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let c = bytes[i];
        let rest = &text[i..];
        if c == b'\n' {
            newline = true;
            space = true;
            i += 1;
            continue;
        }
        if c.is_ascii_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        let start = i;
        let kind = if rest.starts_with("//") || (rest.starts_with("--") && matches!(bytes.get(i + 2), None | Some(b' ' | b'\n' | b'\t' | b'\r'))) {
            i = rest.find('\n').map_or(text.len(), |n| i + n);
            Kind::LineComment
        } else if rest.starts_with("/*") {
            i = rest[2..].find("*/").map_or(text.len(), |n| i + n + 4);
            Kind::BlockComment
        } else if c == b'"' || c == b'\'' {
            i += 1;
            while i < bytes.len() && bytes[i] != c {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i = (i + 1).min(text.len());
            Kind::Str
        } else if c == b'.' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
            while i < bytes.len() && bytes[i] == b'.' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
                i += 1;
                while i < bytes.len() && word_byte(bytes[i]) {
                    i += 1;
                }
            }
            Kind::Path
        } else if c == b'$' || word_byte(c) || c >= 0x80 {
            i += 1;
            while i < bytes.len() && (word_byte(bytes[i]) || bytes[i] >= 0x80 || (bytes[i] == b'.' && c.is_ascii_digit() && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))) {
                i += 1;
            }
            Kind::Word
        } else if b"{[(".contains(&c) {
            i += 1;
            Kind::Open
        } else if b"}])".contains(&c) {
            i += 1;
            Kind::Close
        } else if c == b',' {
            i += 1;
            Kind::Comma
        } else if c == b';' {
            i += 1;
            Kind::Semi
        } else if c == b':' {
            i += 1;
            Kind::Colon
        } else {
            let two = rest.get(..2).unwrap_or("");
            i += if ["==", "!=", "<=", ">=", "&&", "||", "->", "=>"].contains(&two) { 2 } else { 1 };
            Kind::Op
        };
        tokens.push(Tok { text: text[start..i].to_string(), kind, space, newline });
        space = false;
        newline = false;
    }
    tokens
}

// ---- tree -----------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Node {
    Tok(Tok),
    Group { open: Tok, close: Tok, children: Vec<Node> },
}

impl Node {
    fn tok(&self) -> Option<&Tok> {
        match self {
            Node::Tok(token) => Some(token),
            Node::Group { .. } => None,
        }
    }

    fn space(&self) -> bool {
        match self {
            Node::Tok(token) => token.space,
            Node::Group { open, .. } => open.space,
        }
    }

    fn newline(&self) -> bool {
        match self {
            Node::Tok(token) => token.newline,
            Node::Group { open, .. } => open.newline,
        }
    }

    fn is_op(&self, text: &str) -> bool {
        matches!(self, Node::Tok(t) if t.kind == Kind::Op && t.text == text)
    }

    fn is_word(&self, text: &str) -> bool {
        matches!(self, Node::Tok(t) if t.kind == Kind::Word && t.text == text)
    }

    /// Whether a `.name` or an `{` after this still belongs to it.
    fn ends_expression(&self) -> bool {
        match self {
            Node::Group { .. } => true,
            Node::Tok(t) => match t.kind {
                Kind::Str | Kind::Path => true,
                Kind::Word => !matches!(
                    t.text.as_str(),
                    "in" | "contains" | "starts_with" | "ends_with" | "and" | "or" | "not" | "if" | "then" | "else" | "as" | "on" | "match" | "case" | "fn" | "schema"
                ),
                _ => false,
            },
        }
    }
}

/// Group the tokens by their brackets. `None` if they do not match.
fn build(tokens: &[Tok]) -> Option<Vec<Node>> {
    let mut stack: Vec<(Tok, Vec<Node>)> = Vec::new();
    let mut current: Vec<Node> = Vec::new();
    for token in tokens {
        match token.kind {
            Kind::Open => {
                stack.push((token.clone(), std::mem::take(&mut current)));
            }
            Kind::Close => {
                let (open, outer) = stack.pop()?;
                let pair = matches!((open.text.as_str(), token.text.as_str()), ("{", "}") | ("[", "]") | ("(", ")"));
                if !pair {
                    return None;
                }
                let children = std::mem::replace(&mut current, outer);
                current.push(Node::Group { open, close: token.clone(), children });
            }
            _ => current.push(Node::Tok(token.clone())),
        }
    }
    stack.is_empty().then_some(current)
}

// ---- documents ------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Doc {
    Text(String),
    Concat(Vec<Doc>),
    Indent(Box<Doc>),
    Group(Box<Doc>),
    /// A space when flat, a new line when broken.
    Line,
    /// Nothing when flat, a new line when broken.
    Soft,
    /// Always a new line, and breaks every group around it.
    Hard,
}

fn text(s: impl Into<String>) -> Doc {
    Doc::Text(s.into())
}

fn concat(parts: Vec<Doc>) -> Doc {
    Doc::Concat(parts)
}

fn has_hard(doc: &Doc) -> bool {
    match doc {
        Doc::Hard => true,
        Doc::Concat(parts) => parts.iter().any(has_hard),
        Doc::Indent(inner) | Doc::Group(inner) => has_hard(inner),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Flat,
    Break,
}

fn fits(mut remaining: isize, first: (usize, Mode, &Doc), rest: &[(usize, Mode, &Doc)]) -> bool {
    let mut stack: Vec<(usize, Mode, &Doc)> = vec![first];
    let mut rest_index = rest.len();
    loop {
        let (indent, mode, doc) = match stack.pop() {
            Some(item) => item,
            None => {
                if rest_index == 0 {
                    return true;
                }
                rest_index -= 1;
                rest[rest_index]
            }
        };
        match doc {
            Doc::Text(s) => {
                remaining -= s.chars().count() as isize;
                if remaining < 0 {
                    return false;
                }
            }
            Doc::Concat(parts) => parts.iter().rev().for_each(|part| stack.push((indent, mode, part))),
            Doc::Indent(inner) => stack.push((indent + INDENT, mode, inner)),
            Doc::Group(inner) => stack.push((indent, mode, inner)),
            Doc::Line => match mode {
                Mode::Flat => remaining -= 1,
                Mode::Break => return true,
            },
            Doc::Soft => {
                if mode == Mode::Break {
                    return true;
                }
            }
            Doc::Hard => return mode == Mode::Break,
        }
    }
}

fn print(doc: &Doc) -> String {
    let mut out = String::new();
    let mut column = 0usize;
    let mut stack: Vec<(usize, Mode, &Doc)> = vec![(0, Mode::Break, doc)];
    while let Some((indent, mode, doc)) = stack.pop() {
        match doc {
            Doc::Text(s) => {
                out.push_str(s);
                column += s.chars().count();
            }
            Doc::Concat(parts) => parts.iter().rev().for_each(|part| stack.push((indent, mode, part))),
            Doc::Indent(inner) => stack.push((indent + INDENT, mode, inner)),
            Doc::Group(inner) => {
                let flat = mode == Mode::Flat || (!has_hard(inner) && fits(WIDTH as isize - column as isize, (indent, Mode::Flat, inner), &stack));
                stack.push((indent, if flat { Mode::Flat } else { Mode::Break }, inner));
            }
            Doc::Line | Doc::Soft | Doc::Hard => {
                let broken = matches!(doc, Doc::Hard) || mode == Mode::Break;
                if broken {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push('\n');
                    out.push_str(&" ".repeat(indent));
                    column = indent;
                } else if matches!(doc, Doc::Line) {
                    out.push(' ');
                    column += 1;
                }
            }
        }
    }
    out
}

// ---- layout ---------------------------------------------------------------------------------

const BINARY: [&str; 11] = ["==", "!=", "<=", ">=", "&&", "||", "->", "=>", "=", "<", ">"];

const STAGES: [&str; 14] = [
    "where", "select", "sort", "limit", "offset", "group_by", "having", "partition_by", "distinct", "nearest", "walk", "first", "update", "delete",
];

/// Whether a space belongs between two neighbouring nodes.
fn gap(previous: &Node, current: &Node) -> bool {
    if let Node::Tok(t) = current {
        match t.kind {
            Kind::Comma | Kind::Semi | Kind::Colon => return false,
            Kind::Op if BINARY.contains(&t.text.as_str()) => return true,
            _ => {}
        }
    }
    match previous {
        Node::Tok(t) => match t.kind {
            Kind::Colon | Kind::Comma | Kind::Semi => return true,
            Kind::Op if BINARY.contains(&t.text.as_str()) => return true,
            _ => {}
        },
        Node::Group { .. } => {}
    }
    if let Node::Group { open, .. } = current {
        if open.text == "{" {
            return true;
        }
    }
    // `x .where` is `x.where`: a path that follows a value is its next step.
    if matches!(current, Node::Tok(t) if t.kind == Kind::Path) && previous.ends_expression() {
        return false;
    }
    current.space()
}

/// One entry of a group: the nodes, how it ended, and a comment that follows it on its line.
struct Item {
    nodes: Vec<Node>,
    separator: Separator,
    comment: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Separator {
    Comma,
    Semi,
    Newline,
    End,
}

/// Whether `nodes[i]` begins a new entry of a block written one to a line.
fn starts_entry(nodes: &[Node], i: usize) -> bool {
    if i == 0 || !nodes[i].newline() || !nodes[i - 1].ends_expression() {
        return false;
    }
    let Node::Tok(token) = &nodes[i] else { return false };
    if token.kind != Kind::Word {
        return false;
    }
    let next = nodes.get(i + 1);
    let after = nodes.get(i + 2);
    match next {
        Some(n) if n.is_op("=") => true,
        Some(n) if n.is_word("in") => true,
        Some(n) if n.is_op("?") && after.is_some_and(|a| a.is_word("in")) => true,
        Some(Node::Group { open, .. }) => STAGES.contains(&token.text.as_str()) && matches!(open.text.as_str(), "{" | "("),
        _ => false,
    }
}

fn split_items(children: &[Node]) -> Vec<Item> {
    let mut items = Vec::new();
    let mut nodes: Vec<Node> = Vec::new();
    let mut i = 0;
    while i < children.len() {
        let child = &children[i];
        let separator = match child {
            Node::Tok(t) if t.kind == Kind::Comma => Some(Separator::Comma),
            Node::Tok(t) if t.kind == Kind::Semi => Some(Separator::Semi),
            _ if starts_entry(children, i) && !nodes.is_empty() => Some(Separator::Newline),
            _ => None,
        };
        match separator {
            Some(sep) => {
                let mut comment = None;
                if sep != Separator::Newline {
                    // A comment on the same line as the comma belongs to the entry before it.
                    if let Some(Node::Tok(t)) = children.get(i + 1) {
                        if t.kind == Kind::LineComment && !t.newline {
                            comment = Some(t.text.clone());
                            i += 1;
                        }
                    }
                    i += 1;
                }
                items.push(Item { nodes: std::mem::take(&mut nodes), separator: sep, comment });
            }
            None => {
                nodes.push(child.clone());
                i += 1;
            }
        }
    }
    if !nodes.is_empty() {
        items.push(Item { nodes, separator: Separator::End, comment: None });
    }
    // A stray comma leaves an entry with nothing in it. It means nothing, so it is dropped.
    items.retain(|item| !item.nodes.is_empty() || item.comment.is_some());
    items
}

fn comment_doc(token: &Tok, at_start: bool) -> Doc {
    match token.kind {
        Kind::LineComment if token.newline && !at_start => concat(vec![Doc::Hard, text(token.text.clone()), Doc::Hard]),
        Kind::LineComment if token.newline => concat(vec![text(token.text.clone()), Doc::Hard]),
        _ => concat(vec![text(format!(" {}", token.text)), Doc::Hard]),
    }
}

/// A run of nodes that is not split further: spaced by the rules of `gap`.
fn plain(nodes: &[Node]) -> Doc {
    let mut parts: Vec<Doc> = Vec::new();
    let mut at_line_start = true;
    for (index, node) in nodes.iter().enumerate() {
        if let Node::Tok(token) = node {
            if token.kind == Kind::LineComment {
                // One that follows another comment already starts a line.
                let after_comment = index > 0 && matches!(&nodes[index - 1], Node::Tok(t) if t.kind == Kind::LineComment);
                parts.push(comment_doc(token, index == 0 || after_comment));
                at_line_start = true;
                continue;
            }
        }
        if index > 0 && !at_line_start && gap(&nodes[index - 1], node) {
            parts.push(text(" "));
        }
        at_line_start = false;
        match node {
            Node::Tok(token) => parts.push(text(token.text.clone())),
            Node::Group { open, close, children } => parts.push(group(open, close, children)),
        }
    }
    concat(parts)
}

fn group(open: &Tok, close: &Tok, children: &[Node]) -> Doc {
    group_with(open, close, children, false)
}

/// A group, optionally one that is always broken, one entry to a line.
fn group_with(open: &Tok, close: &Tok, children: &[Node], always_broken: bool) -> Doc {
    let items = split_items(children);
    if items.is_empty() {
        return text(format!("{}{}", open.text, close.text));
    }
    let braces = open.text == "{";
    let edge = if braces { Doc::Line } else { Doc::Soft };
    let mut inner: Vec<Doc> = vec![if always_broken { Doc::Hard } else { edge.clone() }];
    let count = items.len();
    for (index, item) in items.iter().enumerate() {
        inner.push(item_doc(&item.nodes));
        let last = index + 1 == count;
        if !last {
            match item.separator {
                Separator::Comma => inner.push(text(",")),
                Separator::Semi => inner.push(text(";")),
                _ => {}
            }
        }
        if let Some(comment) = &item.comment {
            inner.push(text(format!(" {comment}")));
            inner.push(Doc::Hard);
        }
        if !last {
            match item.separator {
                Separator::Newline => inner.push(Doc::Hard),
                _ if item.comment.is_some() => {}
                _ => inner.push(Doc::Line),
            }
        }
    }
    Doc::Group(Box::new(concat(vec![text(open.text.clone()), Doc::Indent(Box::new(concat(inner))), edge, text(close.text.clone())])))
}

fn position_of(nodes: &[Node], matches: impl Fn(&Node) -> bool) -> Vec<usize> {
    nodes.iter().enumerate().filter(|(_, node)| matches(node)).map(|(i, _)| i).collect()
}

/// An entry: split at `->`, after a `key:` or `name =`, at `&&` and `||`, or
/// between the stages of a chain, in that order.
fn item_doc(nodes: &[Node]) -> Doc {
    if nodes.is_empty() {
        return text("");
    }
    if nodes.iter().any(|n| matches!(n, Node::Tok(t) if t.kind == Kind::LineComment)) {
        return plain(nodes);
    }
    // `pattern -> value`
    if let Some(&at) = position_of(nodes, |n| n.is_op("->")).first() {
        if at > 0 && at + 1 < nodes.len() {
            return Doc::Group(Box::new(concat(vec![
                item_doc(&nodes[..at]),
                text(" ->"),
                Doc::Indent(Box::new(concat(vec![Doc::Line, item_doc(&nodes[at + 1..])]))),
            ])));
        }
    }
    // `key: value`
    if nodes.len() > 2 && matches!(&nodes[0], Node::Tok(t) if matches!(t.kind, Kind::Word | Kind::Str)) && matches!(&nodes[1], Node::Tok(t) if t.kind == Kind::Colon) {
        let key = nodes[0].tok().map(|t| t.text.clone()).unwrap_or_default();
        return concat(vec![text(format!("{key}: ")), item_doc(&nodes[2..])]);
    }
    // `name = value`
    if nodes.len() > 2 && matches!(&nodes[0], Node::Tok(t) if t.kind == Kind::Word) && nodes[1].is_op("=") {
        let name = nodes[0].tok().map(|t| t.text.clone()).unwrap_or_default();
        return concat(vec![text(format!("{name} = ")), item_doc(&nodes[2..])]);
    }
    // `a && b || c`
    let operators = position_of(nodes, |n| n.is_op("&&") || n.is_op("||"));
    if !operators.is_empty() && operators[0] > 0 && *operators.last().unwrap() + 1 < nodes.len() {
        let mut cuts = vec![0];
        cuts.extend(operators.iter().copied());
        cuts.push(nodes.len());
        let mut tail = Vec::new();
        for (n, pair) in cuts.windows(2).enumerate() {
            let (from, to) = (pair[0], pair[1]);
            if n == 0 {
                continue;
            }
            let operator = nodes[from].tok().map(|t| t.text.clone()).unwrap_or_default();
            tail.push(Doc::Line);
            tail.push(text(format!("{operator} ")));
            tail.push(item_doc(&nodes[from + 1..to]));
        }
        return Doc::Group(Box::new(concat(vec![item_doc(&nodes[..operators[0]]), Doc::Indent(Box::new(concat(tail)))])));
    }
    chain(nodes)
}

/// `root.where { .. }.sort { .. }.select { .. }`: one stage to a line when it is too long for one.
fn chain(nodes: &[Node]) -> Doc {
    let mut cuts = Vec::new();
    for i in 1..nodes.len() {
        let is_path = matches!(&nodes[i], Node::Tok(t) if t.kind == Kind::Path);
        if is_path && nodes[i - 1].ends_expression() && (!nodes[i].space() || nodes[i].newline()) {
            cuts.push(i);
        }
    }
    let has_braces = nodes.iter().any(|n| matches!(n, Node::Group { open, .. } if open.text == "{"));
    if cuts.len() < 2 || !has_braces {
        return plain(nodes);
    }
    let first = plain(&nodes[..cuts[0]]);
    if has_hard(&first) {
        return plain(nodes);
    }
    let mut tail = Vec::new();
    for (n, &from) in cuts.iter().enumerate() {
        let to = cuts.get(n + 1).copied().unwrap_or(nodes.len());
        tail.push(Doc::Soft);
        tail.push(plain(&nodes[from..to]));
    }
    Doc::Group(Box::new(concat(vec![first, Doc::Indent(Box::new(concat(tail)))])))
}

// ---- entry points ---------------------------------------------------------------------------

/// One statement, laid out. `None` if its brackets do not match.
fn layout(statement: &str) -> Option<String> {
    let nodes = build(&lex(statement))?;
    let mut rendered = print(&concat(vec![chain_or_plain(&nodes)]));
    while rendered.ends_with(char::is_whitespace) {
        rendered.pop();
    }
    Some(rendered)
}

fn chain_or_plain(nodes: &[Node]) -> Doc {
    // Statement level: a header such as `schema x {` or `fn f(..) {` is not a chain.
    let header = nodes.first().is_some_and(|n| n.is_word("schema") || n.is_word("fn") || n.is_word("drop"));
    if nodes.first().is_some_and(|n| n.is_word("schema")) {
        // A schema reads best with a field to a line, however short.
        let mut parts = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            if index > 0 && gap(&nodes[index - 1], node) {
                parts.push(text(" "));
            }
            match node {
                Node::Tok(token) => parts.push(text(token.text.clone())),
                Node::Group { open, close, children } if open.text == "{" => parts.push(group_with(open, close, children, true)),
                Node::Group { open, close, children } => parts.push(group(open, close, children)),
            }
        }
        concat(parts)
    } else if header {
        plain(nodes)
    } else {
        item_doc(nodes)
    }
}

/// Whether the engine reads two texts as the same statements.
fn same_meaning(before: &str, after: &str) -> bool {
    match (parse_oql_file(before), parse_oql_file(after)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Format a whole file. Statements that do not parse, or that would be
/// read differently once laid out, are kept as written.
pub fn format_file(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut done = 0;
    let mut search_from = 0;
    for (_, chunk) in split_statements_with_lines(source) {
        let written = chunk.trim();
        if written.is_empty() {
            continue;
        }
        let Some(found) = source[search_from..].find(written) else { continue };
        let (start, end) = (search_from + found, search_from + found + written.len());
        search_from = end;
        out.push_str(&source[done..start]);
        done = end;
        let only_comments = lex(written).iter().all(|t| matches!(t.kind, Kind::LineComment | Kind::BlockComment));
        let replacement = if only_comments {
            None
        } else {
            layout(written).filter(|laid| laid != written && same_meaning(written, laid))
        };
        out.push_str(replacement.as_deref().unwrap_or(written));
    }
    out.push_str(&source[done..]);
    tidy(&out)
}

/// No trailing spaces, and no run of blank lines.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.split('\n') {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    // `split` gives one piece past the last newline.
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !text.ends_with('\n') && !out.is_empty() {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_fits_stays_on_a_line() {
        assert_eq!(format_file("orders.where{ .total>5 }.count()"), "orders.where { .total > 5 }.count()");
    }

    #[test]
    fn a_long_chain_goes_one_stage_to_a_line() {
        let source = r#"third_parties.where { .org == $org_id && .deleted_at == null && .lifecycle in ["COMPANY_LIFECYCLE_ONBOARDED", "COMPANY_LIFECYCLE_IN_EVALUATION"] }.sort { .id }.select { id, name: .third_party_name(), risk: .inherent_risk() }"#;
        let expected = r#"third_parties
  .where {
    .org == $org_id
      && .deleted_at == null
      && .lifecycle in ["COMPANY_LIFECYCLE_ONBOARDED", "COMPANY_LIFECYCLE_IN_EVALUATION"]
  }
  .sort { .id }
  .select { id, name: .third_party_name(), risk: .inherent_risk() }"#;
        assert_eq!(format_file(source), expected);
    }

    #[test]
    fn a_block_keeps_one_entry_to_a_line() {
        let source = "third_parties {\n    where { .org == $org_id }\n  live = .signals.where { .open }\n select { id, live }\n}";
        let expected = "third_parties {\n  where { .org == $org_id }\n  live = .signals.where { .open }\n  select { id, live }\n}";
        assert_eq!(format_file(source), expected);
    }

    #[test]
    fn comments_survive_where_they_were() {
        let source = "-- name: big\n// the totals\norders.select { id, // the key\n total }";
        let formatted = format_file(source);
        assert!(formatted.contains("-- name: big\n// the totals\n"), "{formatted}");
        assert!(formatted.contains("id, // the key"), "{formatted}");
    }

    #[test]
    fn a_statement_that_does_not_parse_is_left_alone() {
        let source = "orders.where { .total >> }";
        assert_eq!(format_file(source), source);
    }

    #[test]
    fn blank_lines_between_statements_are_kept_to_one() {
        assert_eq!(format_file("orders.count()\n\n\n\nusers.count()\n"), "orders.count()\n\nusers.count()\n");
    }

    #[test]
    fn two_comment_lines_in_a_row_stay_two_lines() {
        let formatted = format_file("orders.select {\n  id,\n  // first\n  // second\n  total: .total\n}");
        assert!(formatted.contains("// first\n  // second\n"), "{formatted}");
    }

    #[test]
    fn a_stage_on_its_own_line_is_joined_to_what_it_follows() {
        let formatted = format_file("orders.where { .total > 1 }\n  .select { id }");
        assert_eq!(formatted, "orders.where { .total > 1 }.select { id }");
    }

    #[test]
    fn stray_commas_are_dropped_and_then_stay_dropped() {
        let once = format_file("schema t {\n  id: String,\n  ,\n  name: String,\n  ,\n}");
        assert_eq!(once, "schema t {\n  id: String,\n  name: String\n}");
        assert_eq!(format_file(&once), once);
    }

    #[test]
    fn formatting_twice_changes_nothing() {
        let source = r#"things.insert [ { id: "1", name: "x" }, { id: "2", name: "y" }, { id: "3", name: "zzzzzzzzzzzzzzzzzzzzzzzzzz" }, { id: "4", name: "wwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwwww" } ]"#;
        let once = format_file(source);
        assert_eq!(format_file(&once), once);
        assert!(once.lines().count() > 1);
    }

    /// Every `.oql` file the repository keeps outside `__private__`: formatting is
    /// stable on each, and a second pass changes nothing.
    #[test]
    fn the_repository_s_own_files_format_stably() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        let mut stack = vec![root.join("oql"), root.join("examples"), root.join("apps")];
        while let Some(path) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&path) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if !matches!(path.file_name().and_then(|n| n.to_str()), Some("target" | "node_modules")) {
                        stack.push(path);
                    }
                } else if path.extension().is_some_and(|e| e == "oql") {
                    files.push(path);
                }
            }
        }
        assert!(!files.is_empty());
        let mut changed = 0;
        for file in &files {
            let source = std::fs::read_to_string(file).unwrap();
            let once = format_file(&source);
            assert_eq!(format_file(&once), once, "not stable: {}", file.display());
            changed += usize::from(once != source);
        }
        eprintln!("{} files, {changed} reformatted", files.len());
    }
}
