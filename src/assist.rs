//! What a program that writes OQL needs from the database, as data.
//!
//! A person reads a schema file and an error message. A program that
//! writes queries, a language model above all, needs the same three
//! things in a form it can act on:
//!
//! - [`catalogue`]: what is in the database. Every collection, its fields
//!   and their types, which field refers to which collection and by what
//!   name the rows that refer to it are reached, the indexes, how many
//!   rows, and the functions that can be called.
//! - [`check`]: whether a statement is one the database would accept,
//!   without running it.
//! - [`Problem`]: what was wrong when it is not: a code to branch on, the
//!   message a person would read, where in the text, the name that was
//!   probably meant, and the names that do exist where one did not.

use crate::error::OQLError;
use crate::executor::QueryExecutor;
use crate::parser::{ComparisonOperator, Condition, Expression, Literal, OQLQuery, Operation};
use crate::schema::{FieldType, Schema};
use crate::storage::DocumentStore;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// Why a statement was not accepted, or did not finish.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Problem {
    /// What kind of problem, for a program to branch on:
    ///
    /// | Code | The statement |
    /// |---|---|
    /// | `parse_error` | is not OQL |
    /// | `unknown_collection` | names a collection that is not there |
    /// | `unknown_name` | reads a field or relationship that is not there |
    /// | `unknown_function` | calls a function that is not defined |
    /// | `type_mismatch` | compares kinds that could never be equal, or gives a field a value of the wrong kind |
    /// | `read_only` | would write, where only reads are taken |
    /// | `over_budget` | was stopped at its budget of time or rows |
    /// | `still_referenced` | would delete a row that others refer to |
    /// | `missing_reference` | refers to a row that is not there |
    /// | `not_unique` | repeats a value that must be unique |
    /// | `check_failed` | breaks a `check` rule of the schema |
    /// | `rejected` | was refused for another reason; see the message |
    pub code: &'static str,
    /// What a person would be told.
    pub message: String,
    /// Where the statement stops being OQL, counted from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    /// The name that was probably meant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    /// For each collection the message names: the fields and
    /// relationships it does have.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<String, Vec<String>>,
}

impl Problem {
    /// A problem with a code and a message and nothing else known.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            line: None,
            column: None,
            suggestion: None,
            names: BTreeMap::new(),
        }
    }

    /// The problem a statement's text has, when it does not parse.
    pub fn of_parse(text: &str, message: impl Into<String>) -> Self {
        let mut problem = Self::new("parse_error", message);
        if let Some((line, column)) = crate::parser::parse_error_position(text) {
            problem.line = Some(line);
            problem.column = Some(column);
        }
        problem
    }

    /// The problem an error of the engine's is, with what `catalogue`
    /// knows about the names in it.
    /// What an error says, without the name of its kind in front: the
    /// sentence a person would be shown. The kind is the code.
    pub fn plain_message(error: &OQLError) -> String {
        match error {
            OQLError::SchemaValidation { message }
            | OQLError::QueryExecution { message }
            | OQLError::Generic { message }
            | OQLError::BudgetExceeded { message }
            | OQLError::FunctionError { message }
            | OQLError::ParseError { message }
            | OQLError::ReferenceError { message }
            | OQLError::TransactionConflict { message }
            | OQLError::TransactionError { message } => message.clone(),
            OQLError::TypeError { expected, actual } => format!("Expected {expected}, got {actual}"),
            other => other.to_string(),
        }
    }

    pub fn of_error(error: &OQLError, catalogue: &Catalogue) -> Self {
        let message = Self::plain_message(error);
        let code = match error {
            OQLError::BudgetExceeded { .. } => "over_budget",
            _ if message.contains("is not defined: no collection") => "unknown_collection",
            _ if message.contains("Unknown function") || message.contains("cannot be used:") => {
                "unknown_function"
            }
            _ if message.contains("' has no ") || message.contains("has no field") => "unknown_name",
            _ if message.contains("could never hold") => "type_mismatch",
            OQLError::TypeError { .. } => "type_mismatch",
            _ if message.contains("read-only") => "read_only",
            // What a write was refused for, so that a program need not read
            // the sentence to know.
            OQLError::ReferenceError { .. } if message.starts_with("cannot delete") => "still_referenced",
            OQLError::ReferenceError { .. } => "missing_reference",
            _ if message.contains("which must be unique") => "not_unique",
            _ if message.contains(" fails check(") => "check_failed",
            _ => "rejected",
        };
        let mut problem = Self::new(code, message);
        problem.suggestion = quoted_after(&problem.message, "Did you mean ");
        if matches!(code, "unknown_name" | "unknown_collection") {
            for word in quoted(&problem.message) {
                if let Some(collection) = catalogue.collection(&word) {
                    problem.names.insert(word, collection.names());
                }
            }
        }
        if code == "unknown_collection" {
            problem.names.insert(
                "collections".to_string(),
                catalogue.collections.iter().map(|collection| collection.name.clone()).collect(),
            );
        }
        problem
    }
}

/// Every `'word'` in a message.
fn quoted(message: &str) -> Vec<String> {
    message.split('\'').skip(1).step_by(2).map(str::to_string).collect()
}

/// The `'word'` that follows `lead` in a message.
fn quoted_after(message: &str, lead: &str) -> Option<String> {
    let rest = &message[message.find(lead)? + lead.len()..];
    let rest = rest.strip_prefix('\'')?;
    Some(rest[..rest.find('\'')?].to_string())
}

/// What is known of a statement that passed the check.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Checked {
    /// The collection the statement starts from.
    pub collection: String,
    /// Whether running it would change the database.
    pub writes: bool,
    /// The `$name` parameters it needs values for.
    pub parameters: Vec<String>,
    /// The same parameters, each with the type the statement uses it as:
    /// the type of the field it is stored in or compared with, as a
    /// schema would write it. `Any` where the statement does not say.
    pub takes: Vec<Typed>,
    /// The fields of each row the statement gives, in order, where they
    /// can be told from the statement and the schema: what its `select`
    /// names, or the whole row of its collection. `None` where they
    /// cannot, as for a count or a grouping. A field whose type cannot be
    /// told is `Any`.
    pub gives: Option<Vec<Typed>>,
    /// Whether the statement gives one row at most: it ends in `first()`,
    /// inserts or upserts one row, or asks for a row by its `id`.
    pub one: bool,
}

/// A name and its type, written as a schema declares one: `String`,
/// `Optional(Ref(people))`, `List(String)`. `Any` is a type not known.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Typed {
    pub name: String,
    #[serde(rename = "type")]
    pub declared: String,
}

const ANY: &str = "Any";

/// Not a type: the mark that a parameter was compared with null.
const MAY_BE_NULL: &str = "?";

fn typed(name: &str, declared: impl Into<String>) -> Typed {
    Typed {
        name: name.to_string(),
        declared: declared.into(),
    }
}

/// `Optional(T)` as `T`, and anything else as it is.
fn required(declared: &str) -> &str {
    declared
        .strip_prefix("Optional(")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or(declared)
}

fn optional(declared: String) -> String {
    match declared.starts_with("Optional(") || declared == ANY {
        true => declared,
        false => format!("Optional({declared})"),
    }
}

/// What a statement takes and gives, read off its tree and the schema.
///
/// This is not the engine's own typing of a statement, which it does not
/// have: it is what can be said for certain from the names. Whatever it
/// cannot say for certain it calls `Any`, or leaves out, and it is never
/// wrong about what it does say.
struct Shapes<'a> {
    known: &'a Catalogue,
    /// The functions written in OQL and kept in the database, by name:
    /// what one gives is read off its body.
    stored: HashMap<String, crate::parser::FunctionDefinition>,
    /// What each parameter has been seen used as, noted as the statement
    /// is read, wherever in it the parameter is.
    uses: std::cell::RefCell<Uses>,
    /// How many kept functions are being read inside one another, so that
    /// one that calls itself is given up on.
    inside: std::cell::Cell<u32>,
}

/// What the names in an expression are read against.
#[derive(Clone, Debug, PartialEq)]
enum Rows {
    /// Rows of a collection.
    Of(String),
    /// Rows with these fields: what a `select` made, or the objects of a
    /// list of objects.
    With(Vec<Typed>),
    /// Values of one type, as the elements of a list of text are.
    Each(String),
    /// Rows this cannot describe.
    Unknown,
}

/// Where a chain of steps has got to.
#[derive(Clone, Debug)]
struct Reached {
    rows: Rows,
    /// Names a step put on every row besides its own: `_depth` after a
    /// walk, `_score` after a search for the nearest.
    carried: Vec<Typed>,
    /// Names a scoped block gave to the members of something: `item in
    /// .checklist`. Each with what it is a member of, and whether the row
    /// is kept when there is none.
    bound: Vec<(String, Rows, bool)>,
    /// After a grouping, the names of its keys. The names in the `select`
    /// that follows are these, and what it counts or adds up is read
    /// against the rows that were grouped.
    keys: Option<Vec<Typed>>,
    /// The fields of each row given, where they can be told.
    gives: Option<Vec<Typed>>,
    /// Whether there is one row at most.
    one: bool,
}

/// The type each parameter was seen used as, and the ones compared with
/// null.
#[derive(Default)]
struct Uses {
    found: HashMap<String, String>,
    nullable: Vec<String>,
}

impl Uses {
    /// One used as two things is `Any`.
    fn note(&mut self, parameter: &Expression, declared: String) {
        let Expression::Identifier(name) = parameter else { return };
        let Some(name) = name.strip_prefix('$') else { return };
        if declared == MAY_BE_NULL {
            self.nullable.push(name.to_string());
            return;
        }
        if declared == ANY {
            return;
        }
        self.found
            .entry(name.to_string())
            .and_modify(|was| {
                if *was != declared {
                    *was = ANY.to_string();
                }
            })
            .or_insert(declared);
    }
}

/// The fields of an object type written `{ a: T, b: U }`.
fn object_fields(declared: &str) -> Option<Vec<Typed>> {
    let inside = declared.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut fields = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    let mut cut = |part: &str| -> Option<()> {
        if part.trim().is_empty() {
            return Some(());
        }
        let (name, of) = part.split_once(':')?;
        fields.push(typed(name.trim(), of.trim()));
        Some(())
    };
    for (index, character) in inside.char_indices() {
        match character {
            '(' | '{' => depth += 1,
            ')' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                cut(&inside[start..index])?;
                start = index + 1;
            }
            _ => {}
        }
    }
    cut(&inside[start..])?;
    Some(fields)
}

/// An object type, written as a schema writes one.
fn object_of(fields: &[Typed]) -> String {
    let inside: Vec<String> = fields.iter().map(|field| format!("{}: {}", field.name, field.declared)).collect();
    format!("{{ {} }}", inside.join(", "))
}

/// `List(T)` as `T`.
fn element(declared: &str) -> Option<&str> {
    declared.strip_prefix("List(").and_then(|rest| rest.strip_suffix(')'))
}

impl Shapes<'_> {
    fn start(&self, collection: &str) -> Reached {
        let rows = match self.known.collection(collection) {
            Some(_) => Rows::Of(collection.to_string()),
            None => Rows::Unknown,
        };
        Reached {
            gives: self.row(&rows),
            rows,
            carried: Vec::new(),
            bound: Vec::new(),
            keys: None,
            one: false,
        }
    }

    /// The fields of a whole row: a collection's declared fields, `id`
    /// first, or the fields rows are known to have.
    fn row(&self, rows: &Rows) -> Option<Vec<Typed>> {
        match rows {
            Rows::Of(collection) => Some(
                self.known
                    .collection(collection)?
                    .fields
                    .iter()
                    .map(|field| typed(&field.name, field.declared.clone()))
                    .collect(),
            ),
            Rows::With(fields) => Some(fields.clone()),
            Rows::Each(_) | Rows::Unknown => None,
        }
    }

    /// The type at the end of a path of names, following a reference from
    /// one collection to the next and a name into an object.
    fn path(&self, at: &Reached, path: &[String]) -> String {
        // `.` alone is the value in hand.
        let Some(first) = path.first() else {
            return match &at.rows {
                Rows::Each(declared) => declared.clone(),
                _ => ANY.to_string(),
            };
        };
        // A name a scoped block gave is written `$in:name` by the parser.
        let member = first.strip_prefix("$in:");
        if let Some((_, rows, may_be_none)) = at.bound.iter().find(|(name, _, _)| Some(name.as_str()) == member) {
            let member = Reached {
                rows: rows.clone(),
                carried: Vec::new(),
            bound: Vec::new(),
                keys: None,
                gives: None,
                one: false,
            };
            let declared = match (&path[1..], rows) {
                ([], Rows::With(fields)) => object_of(fields),
                (rest, _) => self.path(&member, rest),
            };
            return match may_be_none {
                true => optional(declared),
                false => declared,
            };
        }
        if path.len() == 1 {
            let named = at.carried.iter().chain(at.keys.iter().flatten()).find(|field| &field.name == first);
            if let Some(field) = named {
                return field.declared.clone();
            }
        }
        // After a grouping only its keys are names; the rest of a row is
        // reached through what counts or adds it up.
        if at.keys.is_some() {
            return ANY.to_string();
        }
        enum In<'c> {
            Collection(&'c Collection),
            Fields(Vec<Typed>),
        }
        let mut within = match &at.rows {
            Rows::Of(collection) => match self.known.collection(collection) {
                Some(collection) => In::Collection(collection),
                None => return ANY.to_string(),
            },
            Rows::With(fields) => In::Fields(fields.clone()),
            Rows::Each(_) | Rows::Unknown => return ANY.to_string(),
        };
        let mut may_be_absent = false;
        for (index, name) in path.iter().enumerate() {
            let (declared, refers_to) = match &within {
                In::Collection(collection) => match collection.fields.iter().find(|field| &field.name == name) {
                    Some(field) => (field.declared.clone(), field.refers_to.clone()),
                    None => return ANY.to_string(),
                },
                In::Fields(fields) => match fields.iter().find(|field| &field.name == name) {
                    Some(field) => (field.declared.clone(), None),
                    None => return ANY.to_string(),
                },
            };
            if index + 1 == path.len() {
                return match may_be_absent {
                    true => optional(declared),
                    false => declared,
                };
            }
            // Only a single reference or an object is gone into: a list
            // leads to something this does not type.
            let inner = required(&declared);
            may_be_absent |= inner != declared;
            let next = inner
                .starts_with("Ref(")
                .then_some(refers_to)
                .flatten()
                .and_then(|target| self.known.collection(&target));
            within = match (next, object_fields(inner)) {
                (Some(collection), _) => In::Collection(collection),
                (None, Some(fields)) => In::Fields(fields),
                (None, None) => return ANY.to_string(),
            };
        }
        ANY.to_string()
    }

    /// The rows a path of names leads to: through references, back along
    /// a relationship, or into a list.
    fn leads_to(&self, rows: &Rows, path: &[String]) -> Rows {
        let Rows::Of(collection) = rows else {
            return match path.is_empty() {
                true => rows.clone(),
                false => Rows::Unknown,
            };
        };
        let Some(mut at) = self.known.collection(collection) else {
            return Rows::Unknown;
        };
        for (index, name) in path.iter().enumerate() {
            let last = index + 1 == path.len();
            let next = match at.fields.iter().find(|field| &field.name == name) {
                Some(field) => match &field.refers_to {
                    Some(target) => target.clone(),
                    // A field that is no reference ends the path: the
                    // values of that field, or the elements of its list.
                    None if last => {
                        let declared = required(&field.declared);
                        let each = element(declared).unwrap_or(declared);
                        return match object_fields(each) {
                            Some(fields) => Rows::With(fields),
                            None => Rows::Each(each.to_string()),
                        };
                    }
                    None => return Rows::Unknown,
                },
                None => match at.relationships.iter().find(|back| &back.name == name) {
                    Some(back) => back.from.clone(),
                    None => return Rows::Unknown,
                },
            };
            match self.known.collection(&next) {
                Some(collection) => at = collection,
                None => return Rows::Unknown,
            }
        }
        Rows::Of(at.name.clone())
    }

    /// The names an expression is a path of, when it is one.
    fn names(expression: &Expression) -> Option<Vec<String>> {
        match expression {
            Expression::FieldAccess(access) => Some(access.path.clone()),
            Expression::Identifier(name) if !name.starts_with('$') => Some(vec![name.clone()]),
            Expression::ChainedAccess { base, field } => {
                let mut names = Self::names(base)?;
                names.push(field.clone());
                Some(names)
            }
            _ => None,
        }
    }

    /// What adding up, or taking the least or most of, values of a type
    /// gives.
    fn folded(function: &str, of: &str) -> String {
        let of = required(of);
        match (function, of) {
            ("count", _) => "Integer".to_string(),
            ("sum" | "min" | "max", "Integer" | "Float") => of.to_string(),
            ("min" | "max", "String" | "DateTime") => of.to_string(),
            _ => ANY.to_string(),
        }
    }

    /// What a chain of steps on some rows comes to as a value: a number
    /// where it ends in a count, and otherwise a list of what it gives.
    fn chain(&self, from: Reached, operations: &[Operation]) -> String {
        let Some((last, before)) = operations.split_last() else {
            return match &from.rows {
                Rows::Each(declared) => format!("List({declared})"),
                _ => ANY.to_string(),
            };
        };
        let ahead = self.follow(from.clone(), before);
        let value = |path: &[String]| self.path(&ahead, path);
        match last {
            Operation::Count => return "Integer".to_string(),
            Operation::Exists => return "Boolean".to_string(),
            Operation::Sum(access) => return Self::folded("sum", &value(&access.path)),
            Operation::Min(access) => return Self::folded("min", &value(&access.path)),
            Operation::Max(access) => return Self::folded("max", &value(&access.path)),
            Operation::AggregateExpr { function, input } => {
                return Self::folded(function, &self.expression(&ahead, input));
            }
            _ => {}
        }
        let all = self.follow(from, operations);
        let each = match (&all.gives, &all.rows) {
            (Some(fields), _) => object_of(fields),
            (None, Rows::Each(declared)) => declared.clone(),
            _ => return ANY.to_string(),
        };
        match all.one {
            true => optional(each),
            false => format!("List({each})"),
        }
    }

    fn expression(&self, at: &Reached, expression: &Expression) -> String {
        if let Some(names) = Self::names(expression) {
            return self.path(at, &names);
        }
        let same = |types: Vec<String>| match types.split_first() {
            Some((first, rest)) if first != ANY && rest.iter().all(|other| other == first) => first.clone(),
            _ => ANY.to_string(),
        };
        match expression {
            Expression::Literal(Literal::String(_)) => "String".to_string(),
            Expression::Literal(Literal::Integer(_)) => "Integer".to_string(),
            Expression::Literal(Literal::Float(_)) => "Float".to_string(),
            Expression::Literal(Literal::Boolean(_)) => "Boolean".to_string(),
            Expression::Literal(Literal::Timestamp(_)) => "DateTime".to_string(),
            Expression::CollectionExpression { source, operations } => {
                let rows = match Self::names(source) {
                    Some(names) if at.keys.is_none() => self.leads_to(&at.rows, &names),
                    _ => Rows::Unknown,
                };
                let from = Reached {
                    gives: self.row(&rows),
                    rows,
                    carried: Vec::new(),
            bound: Vec::new(),
                    keys: None,
                    one: false,
                };
                self.chain(from, operations)
            }
            Expression::QueryExpression { query } => self.chain(self.start(&query.collection), &query.operations),
            Expression::ConditionExpr(condition) => {
                self.compared(at, condition);
                "Boolean".to_string()
            }
            Expression::LogicalAnd(..)
            | Expression::LogicalOr(..)
            | Expression::LogicalNot(_) => "Boolean".to_string(),
            // Whole numbers added, taken away or multiplied are a whole
            // number. Division, and anything with a fraction in it, is
            // left unsaid.
            Expression::BinaryOp { left, operator, right }
                if !matches!(operator, crate::parser::BinaryOperator::Divide)
                    && self.expression(at, left) == "Integer"
                    && self.expression(at, right) == "Integer" =>
            {
                "Integer".to_string()
            }
            Expression::IfThenElse {
                condition,
                then_expr,
                else_expr,
            } => {
                self.compared(at, condition);
                same(vec![self.expression(at, then_expr), self.expression(at, else_expr)])
            }
            Expression::Match { arms, .. } => same(arms.iter().map(|arm| self.expression(at, &arm.body)).collect()),
            Expression::FunctionCall { name, args } => self.call(at, name, args),
            _ => ANY.to_string(),
        }
    }

    /// What a call gives, for the functions whose answer has one type
    /// whatever they are given, and for the ones kept in the database.
    fn call(&self, at: &Reached, name: &str, args: &[Expression]) -> String {
        // In the select after a grouping, what is counted or added up is
        // read against the rows that were grouped.
        let grouped = Reached {
            keys: None,
            ..at.clone()
        };
        let of = |index: usize| args.get(index).map(|arg| self.expression(&grouped, arg));
        match (name, args.len()) {
            ("count", 0) | ("row_number", 0) => "Integer".to_string(),
            ("sum" | "min" | "max", 1) => Self::folded(name, &of(0).unwrap_or_default()),
            ("round", 2) if of(0).is_some_and(|of| matches!(required(&of), "Float" | "Integer")) => "Float".to_string(),
            ("now", 0) => "DateTime".to_string(),
            // Text in, text out. Of text that may be absent nothing is said.
            ("truncate" | "format_date", 2) | ("lower" | "upper" | "trim", 1)
                if of(0).is_some_and(|of| of == "String" || (name == "format_date" && of == "DateTime")) =>
            {
                "String".to_string()
            }
            _ => match self.stored.get(name) {
                // A function kept in the database gives what its body
                // gives, with each parameter the type it is called with.
                Some(function) if self.inside.get() < 8 => {
                    let given = function
                        .parameters
                        .iter()
                        .enumerate()
                        .map(|(index, parameter)| typed(&parameter.name, of(index).unwrap_or_else(|| ANY.to_string())))
                        .collect();
                    let inside = Reached {
                        rows: Rows::Unknown,
                        carried: given,
                        bound: Vec::new(),
                        keys: None,
                        gives: None,
                        one: false,
                    };
                    self.inside.set(self.inside.get() + 1);
                    let gives = self.expression(&inside, &function.body);
                    self.inside.set(self.inside.get() - 1);
                    gives
                }
                _ => ANY.to_string(),
            },
        }
    }

    /// Follow a chain of steps from some rows, noting what each parameter
    /// is used as on the way.
    fn follow(&self, mut at: Reached, operations: &[Operation]) -> Reached {
        for operation in operations {
            match operation {
                Operation::Where(block) => {
                    self.compared(&at, &block.condition);
                    at.one |= matches!(at.rows, Rows::Of(_)) && by_id(&block.condition);
                }
                Operation::Having(block) => self.compared(&at, &block.condition),
                Operation::Sort(_) | Operation::Limit(_) | Operation::Offset(_) | Operation::Distinct | Operation::PartitionBy(_) => {}
                Operation::LimitExpr(count) | Operation::OffsetExpr(count) | Operation::Last(count) => {
                    self.uses.borrow_mut().note(count, "Integer".to_string());
                }
                Operation::First => at.one = true,
                Operation::Insert(block) => {
                    block.fields.iter().for_each(|field| self.stored_in(&at, &field.name, &field.value));
                    at.one = true;
                }
                Operation::Upsert(block) => {
                    block.fields.iter().for_each(|field| self.stored_in(&at, &field.name, &field.value));
                    at.one = true;
                }
                Operation::InsertMany(blocks) => blocks
                    .iter()
                    .flat_map(|block| &block.fields)
                    .for_each(|field| self.stored_in(&at, &field.name, &field.value)),
                Operation::Update(block) => {
                    block.fields.iter().for_each(|field| self.stored_in(&at, &field.name, &field.value));
                }
                Operation::Delete => {}
                Operation::Select(block) => {
                    let gives = self.selected(&at, block);
                    at = Reached {
                        rows: gives.clone().map_or(Rows::Unknown, Rows::With),
                        carried: Vec::new(),
            bound: Vec::new(),
                        keys: None,
                        gives,
                        one: at.one,
                    };
                }
                Operation::Step(access) => {
                    let rows = match at.keys {
                        None => self.leads_to(&at.rows, &access.path),
                        Some(_) => Rows::Unknown,
                    };
                    at = Reached {
                        gives: self.row(&rows),
                        rows,
                        carried: Vec::new(),
            bound: Vec::new(),
                        keys: None,
                        one: false,
                    };
                }
                // Every row reached, each with how far it was: rows this
                // leaves to the `select` that follows to describe.
                Operation::Walk { path, depth, .. } => {
                    if let Some(depth) = depth {
                        self.uses.borrow_mut().note(depth, "Integer".to_string());
                    }
                    let rows = match self.leads_to(&at.rows, &path.path) {
                        Rows::Of(collection) if at.keys.is_none() => Rows::Of(collection),
                        _ => Rows::Unknown,
                    };
                    at = Reached {
                        rows,
                        carried: vec![typed("_depth", "Integer")],
                        bound: Vec::new(),
                        keys: None,
                        gives: None,
                        one: false,
                    };
                }
                // The same rows, each with how near it was.
                Operation::Nearest(block) => {
                    if let Some(k) = &block.k_expression {
                        self.uses.borrow_mut().note(k, "Integer".to_string());
                    }
                    let field = self.path(&at, &block.field.path);
                    self.uses.borrow_mut().note(&block.query, required(&field).to_string());
                    at.carried.push(typed("_score", "Float"));
                    at.gives = None;
                    at.one = false;
                }
                // Rows of one collection with more rows of it are rows of it.
                Operation::Combine { other, .. } => {
                    let theirs = match other {
                        Expression::QueryExpression { query } => {
                            Some(self.follow(self.start(&query.collection), &query.operations))
                        }
                        _ => None,
                    };
                    let alike = theirs.is_some_and(|theirs| {
                        matches!(&at.rows, Rows::Of(_))
                            && theirs.rows == at.rows
                            && theirs.carried.is_empty()
                            && at.carried.is_empty()
                            && theirs.keys.is_none()
                            && at.keys.is_none()
                    });
                    if !alike {
                        at.rows = Rows::Unknown;
                        at.gives = None;
                        at.carried.clear();
                        at.keys = None;
                    }
                    at.one = false;
                }
                Operation::GroupBy(block) => {
                    let mut keys: Vec<Typed> = Vec::new();
                    for access in &block.fields {
                        if let Some(name) = access.path.last() {
                            keys.push(typed(name, self.path(&at, &access.path)));
                        }
                    }
                    for key in &block.computed {
                        keys.push(typed(&key.name, self.expression(&at, &key.expression)));
                    }
                    at.keys = Some(keys);
                    at.gives = None;
                    at.one = false;
                }
                // A name for each member of something, the row once for
                // each: the rows are the same rows.
                Operation::Capture { name, source, optional } => {
                    let rows = match source {
                        Expression::Identifier(collection) if self.known.collection(collection).is_some() => {
                            Rows::Of(collection.clone())
                        }
                        Expression::FieldAccess(access) if at.keys.is_none() => self.leads_to(&at.rows, &access.path),
                        _ => Rows::Unknown,
                    };
                    at.bound.push((name.clone(), rows, *optional));
                    at.gives = None;
                    at.one = false;
                }
                // A count is one row with the one field.
                Operation::Count => {
                    let gives = vec![typed("count", "Integer")];
                    at = Reached {
                        rows: Rows::With(gives.clone()),
                        carried: Vec::new(),
            bound: Vec::new(),
                        keys: None,
                        gives: Some(gives),
                        one: true,
                    };
                }
                // Anything else gives rows this does not describe, until
                // a `select` names them again.
                _ => {
                    at = Reached {
                        rows: Rows::Unknown,
                        carried: Vec::new(),
            bound: Vec::new(),
                        keys: None,
                        gives: None,
                        one: false,
                    };
                }
            }
        }
        at
    }

    /// The fields a `select` makes.
    fn selected(&self, at: &Reached, block: &crate::parser::SelectBlock) -> Option<Vec<Typed>> {
        let mut fields: Vec<Typed> = Vec::new();
        for field in &block.fields {
            // `-name` leaves a field out.
            if matches!(&field.expression, Expression::Identifier(mark) if mark == "$omit") {
                let name = field.alias.as_ref()?;
                fields.retain(|field| &field.name != name);
                continue;
            }
            let names = Self::names(&field.expression);
            // `*` is every field of the row; a field named again after it
            // takes the place of that one.
            let all = field.alias.is_none() && names.as_deref().is_some_and(|names| names == ["*"]);
            let made = match all {
                true => match at.keys {
                    None => self.row(&at.rows)?,
                    Some(_) => return None,
                },
                false => {
                    let name = field.alias.clone().or_else(|| names.and_then(|mut names| names.pop()))?;
                    vec![typed(&name, self.expression(at, &field.expression))]
                }
            };
            for one in made {
                match fields.iter_mut().find(|field| field.name == one.name) {
                    Some(field) => *field = one,
                    None => fields.push(one),
                }
            }
        }
        Some(fields)
    }

    /// What a statement gives, whether one row at most, and what it takes.
    fn read(&self, query: &OQLQuery, names: &[String]) -> (Option<Vec<Typed>>, bool, Vec<Typed>) {
        let reached = self.follow(self.start(&query.collection), &query.operations);
        let uses = self.uses.borrow();
        let takes = names
            .iter()
            .map(|name| {
                let declared = uses.found.get(name).cloned().unwrap_or_else(|| ANY.to_string());
                match uses.nullable.contains(name) {
                    true => typed(name, optional(declared)),
                    false => typed(name, declared),
                }
            })
            .collect();
        // After a grouping with no select, the rows are not described.
        let gives = match reached.keys {
            Some(_) => None,
            None => reached.gives,
        };
        let one = gives.is_some() && reached.one;
        (gives, one, takes)
    }

    /// Note the type of a parameter stored in a field: the field's own;
    /// where the parameter is a choice of a `coalesce`, that type or
    /// nothing, since the next choice is there for when it is null; and
    /// where it is in a list added to the field's list, an element's.
    fn stored_in(&self, at: &Reached, field: &str, value: &Expression) {
        let declared = self.path(at, &[field.to_string()]);
        if declared == ANY {
            return;
        }
        match value {
            Expression::FunctionCall { name, args } if name == "coalesce" => {
                for choice in args {
                    self.uses.borrow_mut().note(choice, optional(declared.clone()));
                }
            }
            Expression::BinaryOp { left, right, .. } => {
                let Some(each) = element(required(&declared)) else { return };
                let inside = object_fields(each).unwrap_or_default();
                for side in [left, right] {
                    let Expression::ArrayLiteral(items) = side.as_ref() else { continue };
                    for item in items {
                        match item {
                            // An object added to a list of objects: each of
                            // its values is the type of that field.
                            Expression::ObjectLiteral(fields) => {
                                for field in fields {
                                    if let Some(of) = inside.iter().find(|of| of.name == field.name) {
                                        self.uses.borrow_mut().note(&field.value, of.declared.clone());
                                    }
                                }
                            }
                            _ => self.uses.borrow_mut().note(item, each.to_string()),
                        }
                    }
                }
            }
            Expression::Identifier(_) => self.uses.borrow_mut().note(value, declared),
            // Anything else is read for the parameters inside it.
            _ => {
                self.expression(at, value);
            }
        }
    }

    /// Note the type of every parameter a condition compares with a field.
    fn compared(&self, at: &Reached, condition: &Condition) {
        match condition {
            Condition::And(left, right) | Condition::Or(left, right) => {
                self.compared(at, left);
                self.compared(at, right);
            }
            Condition::Not(inner) => self.compared(at, inner),
            Condition::Comparison { left, operator, right } => {
                for (parameter, other, on_the_right) in [(right, left, true), (left, right, false)] {
                    if !matches!(parameter, Expression::Identifier(name) if name.starts_with('$')) {
                        continue;
                    }
                    // Compared with null, it may be null: that is how a
                    // statement makes a filter one that can be left out.
                    if matches!(other, Expression::Literal(Literal::Null)) {
                        self.uses.borrow_mut().note(parameter, MAY_BE_NULL.to_string());
                        continue;
                    }
                    let field = self.expression(at, other);
                    let field = required(&field);
                    // Compared with something of no known type, it is
                    // told nothing about itself.
                    if field == ANY {
                        continue;
                    }
                    let each = element(field);
                    let declared = match operator {
                        ComparisonOperator::StartsWith | ComparisonOperator::EndsWith => "String".to_string(),
                        // A list contains one of its elements; text contains text.
                        ComparisonOperator::Contains => each.unwrap_or("String").to_string(),
                        ComparisonOperator::In if on_the_right => format!("List({field})"),
                        ComparisonOperator::In => each.unwrap_or(ANY).to_string(),
                        _ => field.to_string(),
                    };
                    self.uses.borrow_mut().note(parameter, declared);
                }
            }
        }
    }
}

/// Whether a condition holds a row to one `id`: `.id == ..`, alone or
/// with more conditions that must also hold.
fn by_id(condition: &Condition) -> bool {
    match condition {
        Condition::And(left, right) => by_id(left) || by_id(right),
        Condition::Comparison {
            left,
            operator: ComparisonOperator::Equal,
            right,
        } => [left, right]
            .iter()
            .any(|side| Shapes::names(side).is_some_and(|names| names == ["id"])),
        _ => false,
    }
}

/// Check one statement without running it.
///
/// It is parsed, and then given the checks every statement gets before it
/// runs: its collection, the names it reads, the functions it calls, and
/// comparisons between kinds that could never be equal. Nothing is read
/// and nothing is written, so the cost does not depend on the data.
///
/// A statement that passes can still fail when run, on a value: a division
/// by zero, a constraint, a budget.
pub fn check<S: DocumentStore>(executor: &QueryExecutor<S>, text: &str) -> Result<Checked, Problem> {
    let query = crate::parser::parse_oql(text).map_err(|error| Problem::of_parse(text, error.to_string()))?;
    executor.check_query(&query).map_err(|error| {
        // Only a refusal pays for the catalogue.
        let known = catalogue(executor).unwrap_or_default();
        Problem::of_error(&error, &known)
    })?;
    let parameters: Vec<String> = crate::parser::query_parameters(&query).into_iter().collect();
    let known = catalogue(executor).unwrap_or_default();
    if let Some(error) = written_to_no_field(&query, &known) {
        return Err(Problem::of_error(&error, &known));
    }
    let stored = executor
        .functions()
        .oql_functions()
        .into_iter()
        .filter(|function| !function.library)
        .map(|function| (function.definition.name.clone(), function.definition.clone()))
        .collect();
    let shapes = Shapes {
        known: &known,
        stored,
        uses: Default::default(),
        inside: Default::default(),
    };
    let (gives, one, takes) = shapes.read(&query, &parameters);
    Ok(Checked {
        collection: query.collection.clone(),
        writes: QueryExecutor::<S>::writes(&query),
        takes,
        parameters,
        gives,
        one,
    })
}

/// A statement that stores a value in a field its collection's schema does
/// not have. The engine refuses such a write when it runs, for every row
/// it is tried on, so it is refused here, in the words a misspelt name
/// that is read is refused in.
fn written_to_no_field(query: &OQLQuery, known: &Catalogue) -> Option<OQLError> {
    let collection = known.collection(&query.collection)?;
    let mut written: Vec<&str> = Vec::new();
    for operation in &query.operations {
        match operation {
            Operation::Insert(block) => written.extend(block.fields.iter().map(|field| field.name.as_str())),
            Operation::Upsert(block) => written.extend(block.fields.iter().map(|field| field.name.as_str())),
            Operation::InsertMany(blocks) => {
                written.extend(blocks.iter().flat_map(|block| &block.fields).map(|field| field.name.as_str()));
            }
            Operation::Update(block) => written.extend(block.fields.iter().map(|field| field.name.as_str())),
            // Past a step to other rows the collection is another one.
            Operation::Step(_) | Operation::Walk { .. } | Operation::Select(_) => break,
            _ => {}
        }
    }
    let name = written
        .into_iter()
        .find(|name| !collection.fields.iter().any(|field| field.name == *name))?;
    let closest = collection
        .fields
        .iter()
        .map(|field| (edit_distance(&field.name, name), &field.name))
        .filter(|(distance, _)| *distance <= 2)
        .min()
        .map(|(_, field)| format!(". Did you mean '{field}'?"))
        .unwrap_or_default();
    Some(OQLError::SchemaValidation {
        message: format!("'{}' has no field '{name}'{closest}", collection.name),
    })
}

/// How many letters must be changed, added or dropped to turn one name
/// into another.
fn edit_distance(left: &str, right: &str) -> usize {
    let (left, right): (Vec<char>, Vec<char>) = (left.chars().collect(), right.chars().collect());
    let mut row: Vec<usize> = (0..=right.len()).collect();
    for (i, from) in left.iter().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, to) in right.iter().enumerate() {
            let next = (before + usize::from(from != to)).min(row[j] + 1).min(row[j + 1] + 1);
            before = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[right.len()]
}

/// What is in a database.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Catalogue {
    pub collections: Vec<Collection>,
    /// Functions written in OQL and kept in this database.
    pub functions: Vec<Function>,
    /// Functions every database has: the engine's own and the standard
    /// library's. Names only; they are the same everywhere.
    pub builtin: Vec<String>,
}

/// One collection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Collection {
    pub name: String,
    /// How many rows it holds, where the store can say without reading
    /// them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    /// Its declared fields, `id` first and the rest by name.
    pub fields: Vec<Field>,
    /// The rows of other collections that refer to a row of this one,
    /// and the name each set is reached by.
    pub relationships: Vec<Relationship>,
    pub indexes: Vec<Index>,
}

impl Collection {
    /// Every name that can follow a `.` on a row of this collection.
    pub fn names(&self) -> Vec<String> {
        self.fields
            .iter()
            .map(|field| field.name.clone())
            .chain(self.relationships.iter().map(|relationship| relationship.name.clone()))
            .collect()
    }
}

/// One field of a collection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Field {
    pub name: String,
    /// The type as a schema declares it: `String`, `Optional(Ref(people))`,
    /// `List({ kind: String, mins: Integer })`.
    #[serde(rename = "type")]
    pub declared: String,
    /// The collection a reference, or each reference in a list, points at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refers_to: Option<String>,
}

/// The rows of `from` whose field `by` refers to a row of this collection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Relationship {
    pub name: String,
    pub from: String,
    pub by: String,
}

/// An index on a collection.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Index {
    pub fields: Vec<String>,
    /// `unique`, `ordered`, or the metric of an index for `nearest`.
    pub kind: String,
}

/// A function written in OQL.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Function {
    pub name: String,
    /// As it is called: `discount(price, rate: Float)`.
    pub signature: String,
}

/// Read the catalogue of the database `executor` is on. It reads schemas,
/// index definitions and row counts, and no rows.
pub fn catalogue<S: DocumentStore>(executor: &QueryExecutor<S>) -> Result<Catalogue, OQLError> {
    let store = executor.store();
    let mut names = store.list_schemas()?;
    names.retain(|name| !name.starts_with('$') && !name.starts_with('_'));
    names.sort();
    let mut schemas = Vec::new();
    for name in &names {
        if let Some(schema) = store.get_schema(name)? {
            schemas.push(schema);
        }
    }
    let scalar = store.list_scalar_indexes(None)?;
    let vector = store.list_vector_indexes(None)?;

    let mut collections = Vec::new();
    for schema in &schemas {
        let mut fields: Vec<Field> = schema
            .fields
            .iter()
            .map(|(name, declared)| Field {
                name: name.clone(),
                declared: declared_type(schema, name, declared),
                refers_to: target_of(declared).map(str::to_string),
            })
            .collect();
        fields.sort_by(|left, right| (left.name != "id", &left.name).cmp(&(right.name != "id", &right.name)));

        // Named with `as` where the reference was declared; otherwise the
        // referring collection's own name, when that is not a field here.
        let mut relationships = Vec::new();
        for source in &schemas {
            let mut referring: Vec<(&String, &FieldType)> = source
                .fields
                .iter()
                .filter(|(_, declared)| target_of(declared) == Some(schema.name.as_str()))
                .collect();
            referring.sort_by_key(|(field, _)| field.as_str());
            let mut by_collection_name = false;
            for (field, _) in &referring {
                match source.reverse_name(field) {
                    Some(name) => relationships.push(Relationship {
                        name: name.to_string(),
                        from: source.name.clone(),
                        by: (*field).clone(),
                    }),
                    None => by_collection_name = true,
                }
            }
            if by_collection_name && !schema.fields.contains_key(&source.name) {
                let by: Vec<&str> = referring
                    .iter()
                    .filter(|(field, _)| source.reverse_name(field).is_none())
                    .map(|(field, _)| field.as_str())
                    .collect();
                relationships.push(Relationship {
                    name: source.name.clone(),
                    from: source.name.clone(),
                    by: by.join(" or "),
                });
            }
        }
        relationships.sort_by(|left, right| left.name.cmp(&right.name));

        let mut indexes: Vec<Index> = scalar
            .iter()
            .filter(|index| index.schema == schema.name)
            .map(|index| Index {
                fields: index.fields.clone(),
                kind: if index.unique { "unique" } else { "ordered" }.to_string(),
            })
            .chain(vector.iter().filter(|index| index.schema == schema.name).map(|index| Index {
                fields: vec![index.field.clone()],
                kind: format!("{:?}", index.metric).to_lowercase(),
            }))
            .collect();
        indexes.sort_by(|left, right| left.fields.cmp(&right.fields));

        collections.push(Collection {
            name: schema.name.clone(),
            rows: store.collection_len(&schema.name)?,
            fields,
            relationships,
            indexes,
        });
    }

    let registry = executor.functions();
    let mut functions = Vec::new();
    let mut builtin = registry.builtin_names();
    for function in registry.oql_functions() {
        if function.library {
            builtin.push(function.definition.name.clone());
            continue;
        }
        let parameters: Vec<String> = function
            .definition
            .parameters
            .iter()
            .map(|parameter| match parameter.param_type.as_str() {
                "Any" => parameter.name.clone(),
                declared => format!("{}: {declared}", parameter.name),
            })
            .collect();
        functions.push(Function {
            name: function.definition.name.clone(),
            signature: format!("{}({})", function.definition.name, parameters.join(", ")),
        });
    }
    builtin.sort();
    builtin.dedup();
    Ok(Catalogue { collections, functions, builtin })
}

/// The collection a field refers to, through `Optional` and `List`.
fn target_of(declared: &FieldType) -> Option<&str> {
    match declared {
        FieldType::Reference(reference) => Some(&reference.target_schema),
        FieldType::Optional(inner) | FieldType::List(inner) => target_of(inner),
        _ => None,
    }
}

/// A field's type as a schema would declare it, with the shape of an
/// embedded object where one was declared.
fn declared_type(schema: &Schema, path: &str, declared: &FieldType) -> String {
    match declared {
        FieldType::Optional(inner) => format!("Optional({})", declared_type(schema, path, inner)),
        FieldType::List(inner) => format!("List({})", declared_type(schema, &format!("{path}[]"), inner)),
        FieldType::Reference(reference) => format!("Ref({})", reference.target_schema),
        FieldType::Vector { dim } => format!("Vector({dim})"),
        FieldType::Object => match schema.shape(path) {
            Some(fields) => {
                let inside: Vec<String> = fields
                    .iter()
                    .map(|(name, field)| format!("{name}: {}", declared_type(schema, &format!("{path}.{name}"), field)))
                    .collect();
                format!("{{ {} }}", inside.join(", "))
            }
            None => "Object".to_string(),
        },
        other => other.type_name().to_string(),
    }
}

impl Catalogue {
    /// The collection of that name.
    pub fn collection(&self, name: &str) -> Option<&Collection> {
        self.collections.iter().find(|collection| collection.name == name)
    }

    /// The catalogue as text short enough to sit in a prompt: a schema for
    /// each collection, with what a schema does not say written as
    /// comments.
    pub fn as_text(&self) -> String {
        let mut text = String::new();
        for collection in &self.collections {
            let rows = match collection.rows {
                Some(1) => "  // 1 row".to_string(),
                Some(rows) => format!("  // {rows} rows"),
                None => String::new(),
            };
            text.push_str(&format!("schema {} {{{rows}\n", collection.name));
            for field in &collection.fields {
                text.push_str(&format!("  {}: {}\n", field.name, field.declared));
            }
            for relationship in &collection.relationships {
                text.push_str(&format!(
                    "  // .{}: the {} whose .{} is this row\n",
                    relationship.name, relationship.from, relationship.by
                ));
            }
            for index in &collection.indexes {
                text.push_str(&format!("  // index, {}: {}\n", index.kind, index.fields.join(", ")));
            }
            text.push_str("}\n");
        }
        if !self.functions.is_empty() {
            let signatures: Vec<&str> = self.functions.iter().map(|function| function.signature.as_str()).collect();
            text.push_str(&format!("// functions defined here: {}\n", signatures.join(", ")));
        }
        text
    }
}
