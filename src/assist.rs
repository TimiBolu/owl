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
}

impl Shapes<'_> {
    /// The type at the end of a path of names from a row of `collection`,
    /// following references from one collection to the next.
    fn path(&self, collection: Option<&str>, path: &[String]) -> String {
        let Some(mut collection) = collection.and_then(|name| self.known.collection(name)) else {
            return ANY.to_string();
        };
        let mut may_be_absent = false;
        for (index, name) in path.iter().enumerate() {
            let Some(field) = collection.fields.iter().find(|field| &field.name == name) else {
                return ANY.to_string();
            };
            if index + 1 == path.len() {
                return match may_be_absent {
                    true => optional(field.declared.clone()),
                    false => field.declared.clone(),
                };
            }
            // Only a single reference is followed: a list of them, or an
            // object, leads to something this does not type.
            let inner = required(&field.declared);
            may_be_absent |= inner != field.declared;
            let next = inner
                .starts_with("Ref(")
                .then(|| field.refers_to.as_deref())
                .flatten()
                .and_then(|target| self.known.collection(target));
            match next {
                Some(next) => collection = next,
                None => return ANY.to_string(),
            }
        }
        ANY.to_string()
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

    fn expression(&self, collection: Option<&str>, expression: &Expression) -> String {
        if let Some(names) = Self::names(expression) {
            return self.path(collection, &names);
        }
        let of = |operations: &[Operation]| match operations.last() {
            Some(Operation::Count) => "Integer",
            Some(Operation::Exists) => "Boolean",
            _ => ANY,
        };
        match expression {
            Expression::Literal(Literal::String(_)) => "String".to_string(),
            Expression::Literal(Literal::Integer(_)) => "Integer".to_string(),
            Expression::Literal(Literal::Float(_)) => "Float".to_string(),
            Expression::Literal(Literal::Boolean(_)) => "Boolean".to_string(),
            Expression::Literal(Literal::Timestamp(_)) => "DateTime".to_string(),
            Expression::CollectionExpression { operations, .. } => of(operations).to_string(),
            Expression::QueryExpression { query } => of(&query.operations).to_string(),
            Expression::ConditionExpr(_)
            | Expression::LogicalAnd(..)
            | Expression::LogicalOr(..)
            | Expression::LogicalNot(_) => "Boolean".to_string(),
            // Whole numbers added, taken away or multiplied are a whole
            // number. Division, and anything with a fraction in it, is
            // left unsaid.
            Expression::BinaryOp { left, operator, right }
                if !matches!(operator, crate::parser::BinaryOperator::Divide)
                    && self.expression(collection, left) == "Integer"
                    && self.expression(collection, right) == "Integer" =>
            {
                "Integer".to_string()
            }
            Expression::IfThenElse {
                then_expr, else_expr, ..
            } => {
                let then = self.expression(collection, then_expr);
                match then == self.expression(collection, else_expr) {
                    true => then,
                    false => ANY.to_string(),
                }
            }
            _ => ANY.to_string(),
        }
    }

    /// The whole row of a collection: its declared fields, `id` first.
    fn row(&self, collection: Option<&str>) -> Option<Vec<Typed>> {
        let collection = self.known.collection(collection?)?;
        Some(
            collection
                .fields
                .iter()
                .map(|field| typed(&field.name, field.declared.clone()))
                .collect(),
        )
    }

    /// The collection a path of names from a row of `collection` leads
    /// to: through references, or back along a relationship.
    fn leads_to(&self, collection: Option<&str>, path: &[String]) -> Option<String> {
        let mut at = self.known.collection(collection?)?;
        for name in path {
            let next = match at.fields.iter().find(|field| &field.name == name) {
                Some(field) => field.refers_to.clone()?,
                None => at.relationships.iter().find(|back| &back.name == name)?.from.clone(),
            };
            at = self.known.collection(&next)?;
        }
        Some(at.name.clone())
    }

    /// The rows a statement gives, and whether there is one at most.
    fn gives(&self, query: &OQLQuery) -> (Option<Vec<Typed>>, bool) {
        let mut collection = Some(query.collection.clone());
        let mut gives = self.row(collection.as_deref());
        let mut one = false;
        for operation in &query.operations {
            match operation {
                Operation::Where(block) => one |= by_id(&block.condition),
                Operation::Sort(_)
                | Operation::Limit(_)
                | Operation::Offset(_)
                | Operation::LimitExpr(_)
                | Operation::OffsetExpr(_)
                | Operation::Distinct
                | Operation::Having(_)
                | Operation::PartitionBy(_) => {}
                Operation::First => one = true,
                Operation::Insert(_) | Operation::Upsert(_) => one = true,
                Operation::InsertMany(_) | Operation::Update(_) | Operation::Delete => {}
                Operation::Select(block) => {
                    let mut fields: Option<Vec<Typed>> = Some(Vec::new());
                    for field in &block.fields {
                        let names = Self::names(&field.expression);
                        // `*` is every field of the row; a field named
                        // again after it takes the place of that one.
                        let all = field.alias.is_none() && names.as_deref().is_some_and(|names| names == ["*"]);
                        let made = match all {
                            true => self.row(collection.as_deref()),
                            false => field
                                .alias
                                .clone()
                                .or_else(|| names.and_then(|mut names| names.pop()))
                                .map(|name| {
                                    vec![typed(&name, self.expression(collection.as_deref(), &field.expression))]
                                }),
                        };
                        let (Some(fields), Some(made)) = (fields.as_mut(), made) else {
                            fields = None;
                            break;
                        };
                        for one in made {
                            match fields.iter_mut().find(|field| field.name == one.name) {
                                Some(field) => *field = one,
                                None => fields.push(one),
                            }
                        }
                    }
                    gives = fields;
                    // What follows reads the rows the select made, whose
                    // names are not a collection's.
                    collection = None;
                }
                Operation::Step(access) => {
                    collection = self.leads_to(collection.as_deref(), &access.path);
                    gives = self.row(collection.as_deref());
                    one = false;
                }
                // A count is one row with the one field.
                Operation::Count => {
                    gives = Some(vec![typed("count", "Integer")]);
                    one = true;
                    collection = None;
                }
                // A grouping, a walk, rows from a function: rows this
                // does not describe.
                _ => return (None, false),
            }
        }
        (gives, one)
    }

    /// The type each parameter is used as. One used as two is `Any`.
    fn takes(&self, query: &OQLQuery, names: &[String]) -> Vec<Typed> {
        let mut found: HashMap<String, String> = HashMap::new();
        let mut nullable: Vec<String> = Vec::new();
        let mut note = |parameter: &Expression, declared: String| {
            let Expression::Identifier(name) = parameter else { return };
            let Some(name) = name.strip_prefix('$') else { return };
            if declared == MAY_BE_NULL {
                nullable.push(name.to_string());
                return;
            }
            found
                .entry(name.to_string())
                .and_modify(|was| {
                    if *was != declared {
                        *was = ANY.to_string();
                    }
                })
                .or_insert(declared);
        };
        let mut collection = Some(query.collection.clone());
        for operation in &query.operations {
            let at = collection.as_deref();
            match operation {
                Operation::Where(block) => self.compared(at, &block.condition, &mut note),
                Operation::Insert(block) => {
                    for field in &block.fields {
                        self.stored(at, &field.name, &field.value, &mut note);
                    }
                }
                Operation::InsertMany(blocks) => {
                    for field in blocks.iter().flat_map(|block| &block.fields) {
                        self.stored(at, &field.name, &field.value, &mut note);
                    }
                }
                Operation::Upsert(block) => {
                    for field in &block.fields {
                        self.stored(at, &field.name, &field.value, &mut note);
                    }
                }
                Operation::Update(block) => {
                    for field in &block.fields {
                        self.stored(at, &field.name, &field.value, &mut note);
                    }
                }
                Operation::LimitExpr(count) | Operation::OffsetExpr(count) | Operation::Last(count) => {
                    note(count, "Integer".to_string());
                }
                Operation::Step(access) => collection = self.leads_to(at, &access.path),
                Operation::Select(_) => collection = None,
                _ => {}
            }
        }
        names
            .iter()
            .map(|name| {
                let declared = found.get(name).cloned().unwrap_or_else(|| ANY.to_string());
                match nullable.contains(name) {
                    true => typed(name, optional(declared)),
                    false => typed(name, declared),
                }
            })
            .collect()
    }

    /// Note the type of a parameter stored in a field: the field's own,
    /// or, where the parameter is the first choice of a `coalesce`, that
    /// type or nothing, since the next choice is there for when it is null.
    fn stored(
        &self,
        collection: Option<&str>,
        field: &str,
        value: &Expression,
        note: &mut impl FnMut(&Expression, String),
    ) {
        let declared = self.path(collection, &[field.to_string()]);
        if declared == ANY {
            return;
        }
        match value {
            Expression::FunctionCall { name, args } if name == "coalesce" => {
                for choice in args {
                    note(choice, optional(declared.clone()));
                }
            }
            _ => note(value, declared),
        }
    }

    /// Note the type of every parameter a condition compares with a field.
    fn compared(&self, collection: Option<&str>, condition: &Condition, note: &mut impl FnMut(&Expression, String)) {
        match condition {
            Condition::And(left, right) | Condition::Or(left, right) => {
                self.compared(collection, left, note);
                self.compared(collection, right, note);
            }
            Condition::Not(inner) => self.compared(collection, inner, note),
            Condition::Comparison { left, operator, right } => {
                for (parameter, other, on_the_right) in [(right, left, true), (left, right, false)] {
                    if !matches!(parameter, Expression::Identifier(name) if name.starts_with('$')) {
                        continue;
                    }
                    // Compared with null, it may be null: that is how a
                    // statement makes a filter one that can be left out.
                    if matches!(other, Expression::Literal(Literal::Null)) {
                        note(parameter, MAY_BE_NULL.to_string());
                        continue;
                    }
                    let field = self.expression(collection, other);
                    let field = required(&field);
                    let element = field.strip_prefix("List(").and_then(|rest| rest.strip_suffix(')'));
                    // Compared with something of no known type, such
                    // as `null`, it is told nothing about itself.
                    if field == ANY {
                        continue;
                    }
                    let declared = match operator {
                        ComparisonOperator::StartsWith | ComparisonOperator::EndsWith => "String".to_string(),
                        // A list contains one of its elements; text contains text.
                        ComparisonOperator::Contains => element.unwrap_or("String").to_string(),
                        ComparisonOperator::In if on_the_right => format!("List({field})"),
                        ComparisonOperator::In => element.unwrap_or(ANY).to_string(),
                        _ => field.to_string(),
                    };
                    note(parameter, declared);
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
    let shapes = Shapes { known: &known };
    let (gives, one) = shapes.gives(&query);
    Ok(Checked {
        collection: query.collection.clone(),
        writes: QueryExecutor::<S>::writes(&query),
        takes: shapes.takes(&query, &parameters),
        parameters,
        gives,
        one,
    })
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
