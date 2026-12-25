//! Conditions turned into closures once, and called for each row.
//!
//! A compiled condition answers only what it is certain of. `None` means the
//! row holds something it was not compiled for, and the caller gives the
//! whole condition to the evaluator, which answers it or says why not. So a
//! compiled condition never raises an error and never decides an odd case:
//! it can only be faster. See `docs/COMPILED_QUERIES_DESIGN.md`.

use crate::document::{Document, ObjRef, Value};
use crate::fields::{FieldReader, Fields};
use crate::parser::{ComparisonOperator, Condition, Expression, Literal, Operation};
use crate::schema::{FieldType, Schema};
use crate::storage_engine::ByObjRef;
use crate::DocumentSystemField;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// Whether a set of fields passes, or `None` to leave it to the evaluator.
pub(crate) type Test = Box<dyn Fn(&Fields) -> Option<bool>>;

/// What compiling asks of the query around the condition.
pub(crate) struct Scope<'a> {
    /// The value a literal stands for.
    pub literal: &'a dyn Fn(&Literal) -> Value,
    /// Whether an operation names the row it is asked of, and so cannot be
    /// read from the items alone.
    pub names_row: &'a dyn Fn(&Operation) -> bool,
}

/// `value operator wanted`, for the kinds that are compared where they lie.
pub(crate) fn compare(
    value: &Value,
    operator: &ComparisonOperator,
    wanted: &Value,
) -> Option<bool> {
    match (value, wanted) {
        (Value::String(text), Value::String(wanted)) => {
            crate::executor::text_matches(text, operator, wanted)
        }
        (
            Value::String(_)
            | Value::Integer(_)
            | Value::Float(_)
            | Value::Boolean(_)
            | Value::DateTime(_)
            | Value::Null,
            wanted,
        ) => Some(crate::value_semantics::matches(value, operator, wanted)),
        (Value::Reference(_), Value::Null) => {
            Some(crate::value_semantics::matches(value, operator, wanted))
        }
        _ => None,
    }
}

/// A plain field of the row's own, not a system field and not a path.
fn own_field(expression: &Expression) -> Option<&str> {
    match expression {
        Expression::FieldAccess(access) => match access.path.as_slice() {
            [name] if DocumentSystemField::from_name(name).is_none() => Some(name),
            _ => None,
        },
        _ => None,
    }
}

/// A condition on a set of fields: each against a constant, joined by `&&`,
/// `||` and `!`. `declared` is the schema of the rows, where they are rows of
/// one: a field it declares that a row does not hold is null. Otherwise a
/// missing field may mean more than that, and the row is left alone.
pub(crate) fn fields_test(
    condition: &Condition,
    declared: Option<&Arc<Schema>>,
    literal: &dyn Fn(&Literal) -> Value,
) -> Option<Test> {
    Some(match condition {
        Condition::Comparison {
            left,
            operator,
            right: Expression::Literal(wanted),
        } => {
            let name = own_field(left)?;
            let null = declared.is_some_and(|schema| schema.fields.contains_key(name));
            let reader = FieldReader::new(name);
            let operator = operator.clone();
            let wanted = literal(wanted);
            Box::new(move |fields| {
                let value = match reader.read(fields) {
                    Some(value) => value,
                    None if null => &Value::Null,
                    None => return None,
                };
                match (value, &operator, &wanted) {
                    // Whether a list of text holds a text.
                    (Value::List(items), ComparisonOperator::Contains, Value::String(_))
                        if items.iter().all(|item| matches!(item, Value::String(_))) =>
                    {
                        Some(crate::value_semantics::matches(value, &operator, &wanted))
                    }
                    _ => compare(value, &operator, &wanted),
                }
            })
        }
        Condition::Comparison { .. } => return None,
        Condition::And(left, right) => {
            let left = fields_test(left, declared, literal)?;
            let right = fields_test(right, declared, literal)?;
            Box::new(move |fields| match left(fields)? {
                true => right(fields),
                false => Some(false),
            })
        }
        Condition::Or(left, right) => {
            let left = fields_test(left, declared, literal)?;
            let right = fields_test(right, declared, literal)?;
            Box::new(move |fields| match left(fields)? {
                true => Some(true),
                false => right(fields),
            })
        }
        Condition::Not(inner) => {
            let inner = fields_test(inner, declared, literal)?;
            Box::new(move |fields| inner(fields).map(|passed| !passed))
        }
    })
}

/// `.list.where { .. }.count()` or `.exists()` compared with a constant,
/// where `list` is a list of objects the row holds. The items are tested
/// where they lie.
pub(crate) fn list_count_test(condition: &Condition, scope: &Scope) -> Option<Test> {
    let Condition::Comparison {
        left: Expression::CollectionExpression { source, operations },
        operator,
        right: Expression::Literal(literal),
    } = condition
    else {
        return None;
    };
    let list = FieldReader::new(own_field(source)?);
    let (last, filters) = operations.split_last()?;
    let exists = match last {
        Operation::Count => false,
        Operation::Exists => true,
        _ => return None,
    };
    let mut tests = Vec::with_capacity(filters.len());
    for operation in filters {
        match operation {
            Operation::Where(block) if !(scope.names_row)(operation) => {
                tests.push(fields_test(&block.condition, None, scope.literal)?)
            }
            _ => return None,
        }
    }
    let operator = operator.clone();
    let wanted = (scope.literal)(literal);
    Some(Box::new(move |fields| {
        let Value::List(items) = list.read(fields)? else {
            return None;
        };
        let mut count = 0i64;
        'items: for item in items {
            let Value::Object(item) = item else {
                return None;
            };
            for test in &tests {
                if !test(item)? {
                    continue 'items;
                }
            }
            count += 1;
            // The rest still have to be items the tests understand, as the
            // evaluator would find out.
        }
        let answer = match exists {
            true => Value::Boolean(count > 0),
            false => Value::Integer(count),
        };
        compare(&answer, &operator, &wanted)
    }))
}

/// What a condition on stored rows asks of the database. `None` from any of
/// these leaves the row to the evaluator.
pub(crate) trait Stored {
    fn schema(&self, name: &str) -> Option<Arc<Schema>>;
    /// The collection and field behind a name that is read backwards.
    fn relationship(&self, schema: &str, name: &str) -> Option<(String, Option<String>)>;
    fn object_ref(&self, row: &Document) -> Option<ObjRef>;
    /// Where the row with this id is.
    fn place(&self, collection: &str, id: &str) -> Option<ObjRef>;
    fn row(&self, at: ObjRef) -> Option<Arc<Document>>;
    /// The rows of `source` that refer to `target` through `field`.
    fn referrers(&self, target: ObjRef, source: &str, field: Option<&str>) -> Option<Vec<ObjRef>>;
    fn literal(&self, literal: &Literal) -> Value;
    fn names_row(&self, operation: &Operation, collection: &str) -> bool;
}

/// Whether a stored row passes. The row's place is given when it is known,
/// so that it need not be looked up.
pub(crate) type RowTest<'a> = Box<dyn Fn(&Document, Option<ObjRef>) -> Option<bool> + 'a>;

/// The collection a field refers to, when it is one plain reference.
fn referred(field_type: &FieldType) -> Option<&str> {
    match field_type {
        FieldType::Reference(reference) => Some(&reference.target_schema),
        FieldType::Optional(inner) => referred(inner),
        _ => None,
    }
}

/// A condition on the rows of `collection`: fields against constants, at the
/// end of a path of references, and counts of the rows that refer back,
/// joined by `&&`, `||` and `!`. The counts are compiled only when
/// `counts` asks for them: that is worth it where every referring row is in
/// hand anyway, and otherwise the evaluator, which knows other ways to
/// count, is left to it.
pub(crate) fn row_test<'a>(
    condition: &Condition,
    collection: &str,
    counts: bool,
    stored: &'a dyn Stored,
) -> Option<RowTest<'a>> {
    Some(match condition {
        Condition::And(left, right) => {
            let left = row_test(left, collection, counts, stored)?;
            let right = row_test(right, collection, counts, stored)?;
            Box::new(move |row, at| match left(row, at)? {
                true => right(row, at),
                false => Some(false),
            })
        }
        Condition::Or(left, right) => {
            let left = row_test(left, collection, counts, stored)?;
            let right = row_test(right, collection, counts, stored)?;
            Box::new(move |row, at| match left(row, at)? {
                true => Some(true),
                false => right(row, at),
            })
        }
        Condition::Not(inner) => {
            let inner = row_test(inner, collection, counts, stored)?;
            Box::new(move |row, at| inner(row, at).map(|passed| !passed))
        }
        Condition::Comparison {
            left,
            operator,
            right: Expression::Literal(literal),
        } => {
            let wanted = stored.literal(literal);
            match left {
                Expression::FieldAccess(access) => {
                    field_test(&access.path, collection, operator.clone(), wanted, stored)?
                }
                Expression::CollectionExpression { source, operations } if counts => {
                    let Expression::FieldAccess(access) = source.as_ref() else {
                        return None;
                    };
                    count_test(
                        &access.path,
                        operations,
                        collection,
                        operator.clone(),
                        wanted,
                        stored,
                    )?
                }
                _ => return None,
            }
        }
        Condition::Comparison { .. } => return None,
    })
}

/// Adds the fields of a row that the test compiled from `condition` reads of
/// it: where each path starts.
pub(crate) fn fields_tested(condition: &Condition, fields: &mut Vec<String>) {
    match condition {
        Condition::And(left, right) | Condition::Or(left, right) => {
            fields_tested(left, fields);
            fields_tested(right, fields);
        }
        Condition::Not(inner) => fields_tested(inner, fields),
        Condition::Comparison { left, .. } => {
            let access = match left {
                Expression::FieldAccess(access) => Some(access),
                Expression::CollectionExpression { source, .. } => match source.as_ref() {
                    Expression::FieldAccess(access) => Some(access),
                    _ => None,
                },
                _ => None,
            };
            if let Some(name) = access.and_then(|access| access.path.first()) {
                if !fields.contains(name) {
                    fields.push(name.clone());
                }
            }
        }
    }
}

/// Follow the reference held in `name`, and ask `rest` of the row there.
/// What it answers is remembered, as many rows refer to the same one.
fn through<'a>(name: &str, rest: RowTest<'a>, stored: &'a dyn Stored) -> RowTest<'a> {
    let reader = FieldReader::new(name);
    let known = RefCell::new(ByObjRef::<Option<bool>>::default());
    Box::new(move |row, _| {
        let Value::Reference(target) = reader.read(&row.fields)? else {
            return None;
        };
        if let Some(answer) = known.borrow().get(target) {
            return *answer;
        }
        let answer = rest(stored.row(*target)?.as_ref(), Some(*target));
        known.borrow_mut().insert(*target, answer);
        answer
    })
}

/// `.a.b.c == constant`, where `a` and `b` are references.
fn field_test<'a>(
    path: &[String],
    collection: &str,
    operator: ComparisonOperator,
    wanted: Value,
    stored: &'a dyn Stored,
) -> Option<RowTest<'a>> {
    let (name, rest) = path.split_first()?;
    let system = DocumentSystemField::from_name(name);
    if rest.is_empty() && system.is_some() {
        let is_id = name == "id";
        return match (is_id, wanted) {
            (true, Value::String(wanted)) => Some(Box::new(move |row, _| {
                crate::executor::text_matches(&row.id, &operator, &wanted)
            })),
            _ => None,
        };
    }
    let schema = stored.schema(collection)?;
    let declared = schema.fields.get(name)?;
    if !rest.is_empty() {
        let rest = field_test(rest, referred(declared)?, operator, wanted, stored)?;
        return Some(through(name, rest, stored));
    }
    let reader = FieldReader::new(name);
    // A reference is compared with text as the id it refers to. Where that
    // id is, is found once; a reference is then it or is not.
    let named = match (referred(declared), &wanted) {
        (Some(target), Value::String(wanted)) => Some(stored.place(target, wanted)?),
        _ => None,
    };
    // A declared field a row does not hold is null.
    Some(Box::new(move |row, _| {
        let value = reader.read(&row.fields).unwrap_or(&Value::Null);
        match (value, named, &operator) {
            (Value::Reference(target), Some(named), ComparisonOperator::Equal)
                if !target.is_null() =>
            {
                Some(*target == named)
            }
            (Value::Reference(target), Some(named), ComparisonOperator::NotEqual)
                if !target.is_null() =>
            {
                Some(*target != named)
            }
            _ => compare(value, &operator, &wanted),
        }
    }))
}

/// `.a.b.where { .. }.count() >= constant` or `.exists()`, where `a` is a
/// reference and `b` is read backwards.
fn count_test<'a>(
    path: &[String],
    operations: &[Operation],
    collection: &str,
    operator: ComparisonOperator,
    wanted: Value,
    stored: &'a dyn Stored,
) -> Option<RowTest<'a>> {
    let (name, rest) = path.split_first()?;
    if DocumentSystemField::from_name(name).is_some() {
        return None;
    }
    let schema = stored.schema(collection)?;
    if !rest.is_empty() {
        let target = referred(schema.fields.get(name)?)?;
        let rest = count_test(rest, operations, target, operator, wanted, stored)?;
        return Some(through(name, rest, stored));
    }
    if schema.fields.contains_key(name) {
        return None;
    }
    let (source, field) = stored.relationship(collection, name)?;
    let (last, filters) = operations.split_last()?;
    let exists = match last {
        Operation::Count => false,
        Operation::Exists => true,
        _ => return None,
    };
    let mut tests = Vec::with_capacity(filters.len());
    for operation in filters {
        match operation {
            Operation::Where(block) if !stored.names_row(operation, collection) => {
                tests.push(row_test(&block.condition, &source, true, stored)?)
            }
            _ => return None,
        }
    }
    let name = name.clone();
    Some(Box::new(move |row, at| {
        // A row that holds a value under the name is read as that value.
        if row.fields.contains_key(&name) {
            return None;
        }
        let at = match at {
            Some(at) => at,
            None => stored.object_ref(row)?,
        };
        let referrers = stored.referrers(at, &source, field.as_deref())?;
        let mut count = 0i64;
        if tests.is_empty() {
            count = referrers.len() as i64;
        } else {
            'rows: for at in referrers {
                let related = stored.row(at)?;
                for test in &tests {
                    if !test(related.as_ref(), Some(at))? {
                        continue 'rows;
                    }
                }
                count += 1;
                // Whether there is one is settled by the first.
                if exists {
                    break;
                }
            }
        }
        let answer = match exists {
            true => Value::Boolean(count > 0),
            false => Value::Integer(count),
        };
        compare(&answer, &operator, &wanted)
    }))
}

/// The rows of a select that follows `sort` and `partition_by`, by where
/// they are among them.
pub(crate) trait Window {
    fn row(&self, at: usize) -> &Document;
    /// The row's partition, and its place within it.
    fn place(&self, at: usize) -> (usize, usize);
    /// A partition's rows, in order.
    fn members(&self, partition: usize) -> &[usize];
}

/// What compiling a window's select asks of the query around it.
pub(crate) struct WindowScope<'a> {
    /// The schema of the rows.
    pub schema: Option<Arc<Schema>>,
    pub literal: &'a dyn Fn(&Literal) -> Value,
    /// The id of the row a reference leads to, when it leads to one.
    pub id_of: &'a dyn Fn(&ObjRef) -> Option<Value>,
    /// Whether an operation names the row it is asked of.
    pub names_row: &'a dyn Fn(&Operation) -> bool,
    /// Whether the user has a function of this name.
    pub user_defined: &'a dyn Fn(&str) -> bool,
}

/// What an expression gives for the row at a position, or `None` to leave
/// it to the evaluator. The rows are lent, so a value that is only compared
/// is not copied.
pub(crate) type WindowValue<'a> =
    Box<dyn for<'r> Fn(&'r dyn Window, usize) -> Option<Cow<'r, Value>> + 'a>;

type WindowTest<'a> = Box<dyn Fn(&dyn Window, usize) -> Option<bool> + 'a>;

fn owned<'r>(value: Value) -> Option<Cow<'r, Value>> {
    Some(Cow::Owned(value))
}

/// Whether a value is one that two sides are compared by as they are.
fn scalar(value: &Value) -> bool {
    matches!(
        value,
        Value::String(_)
            | Value::Integer(_)
            | Value::Float(_)
            | Value::Boolean(_)
            | Value::DateTime(_)
            | Value::Null
    )
}

/// An expression of a window's select: fields of the row and of its
/// neighbours, the id a reference leads to, `seconds_until`, `row_number`,
/// comparisons, and counts of the rows so far.
pub(crate) fn window_value<'a>(
    expression: &Expression,
    scope: &WindowScope<'a>,
) -> Option<WindowValue<'a>> {
    Some(match expression {
        Expression::Literal(literal) => {
            let value = (scope.literal)(literal);
            Box::new(move |_, _| owned(value.clone()))
        }
        Expression::FieldAccess(access) => window_field(&access.path, scope)?,
        Expression::ConditionExpr(condition) => {
            let test = window_test(condition, scope)?;
            Box::new(move |window, at| owned(Value::Boolean(test(window, at)?)))
        }
        Expression::FunctionCall { name, args } => match (name.as_str(), args.as_slice()) {
            ("prev" | "next", [of]) if !(scope.user_defined)(name) => {
                let of = window_value(of, scope)?;
                let back = name == "prev";
                Box::new(move |window, at| {
                    let (partition, place) = window.place(at);
                    let target = if back { place.checked_sub(1) } else { place.checked_add(1) };
                    match target.and_then(|target| window.members(partition).get(target)) {
                        Some(row) => of(window, *row),
                        None => owned(Value::Null),
                    }
                })
            }
            ("row_number", []) if !(scope.user_defined)(name) => {
                Box::new(|window, at| owned(Value::Integer(window.place(at).1 as i64 + 1)))
            }
            // A built-in of this name comes before one of the user's.
            ("seconds_until", [from, to]) => {
                let from = window_value(from, scope)?;
                let to = window_value(to, scope)?;
                Box::new(move |window, at| {
                    let from = from(window, at)?;
                    let to = to(window, at)?;
                    match (&*from, &*to) {
                        (Value::DateTime(from), Value::DateTime(to)) => {
                            owned(Value::Integer((*to - *from).num_seconds()))
                        }
                        (Value::Null, _) | (_, Value::Null) => owned(Value::Null),
                        _ => None,
                    }
                })
            }
            _ => return None,
        },
        Expression::CollectionExpression { source, operations } => {
            if !matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR)
            {
                return None;
            }
            count_so_far(operations, scope)?
        }
        _ => return None,
    })
}

/// `.field`, `.id`, or `.reference.id`.
fn window_field<'a>(path: &[String], scope: &WindowScope<'a>) -> Option<WindowValue<'a>> {
    match path {
        [name] if name == "id" => Some(Box::new(|window, at| {
            owned(Value::String(window.row(at).id.clone().into()))
        })),
        [name] if DocumentSystemField::from_name(name).is_none() => {
            let declared = scope
                .schema
                .as_ref()
                .is_some_and(|schema| schema.fields.contains_key(name));
            let reader = FieldReader::new(name);
            Some(Box::new(move |window, at| match reader.read(&window.row(at).fields) {
                Some(value) => Some(Cow::Borrowed(value)),
                None if declared => owned(Value::Null),
                None => None,
            }))
        }
        [name, id] if id == "id" && DocumentSystemField::from_name(name).is_none() => {
            let reader = FieldReader::new(name);
            let id_of = scope.id_of;
            // Many rows refer to the same one.
            let known = RefCell::new(ByObjRef::<Value>::default());
            Some(Box::new(move |window, at| {
                let Value::Reference(target) = reader.read(&window.row(at).fields)? else {
                    return None;
                };
                if let Some(id) = known.borrow().get(target) {
                    return owned(id.clone());
                }
                let id = id_of(target)?;
                known.borrow_mut().insert(*target, id.clone());
                owned(id)
            }))
        }
        _ => None,
    }
}

fn window_test<'a>(condition: &Condition, scope: &WindowScope<'a>) -> Option<WindowTest<'a>> {
    Some(match condition {
        Condition::Comparison {
            left,
            operator,
            right,
        } => {
            let left = window_value(left, scope)?;
            let right = window_value(right, scope)?;
            let operator = operator.clone();
            Box::new(move |window, at| {
                let left = left(window, at)?;
                let right = right(window, at)?;
                (scalar(&left) && scalar(&right))
                    .then(|| crate::value_semantics::matches(&left, &operator, &right))
            })
        }
        Condition::And(left, right) => {
            let left = window_test(left, scope)?;
            let right = window_test(right, scope)?;
            Box::new(move |window, at| match left(window, at)? {
                true => right(window, at),
                false => Some(false),
            })
        }
        Condition::Or(left, right) => {
            let left = window_test(left, scope)?;
            let right = window_test(right, scope)?;
            Box::new(move |window, at| match left(window, at)? {
                true => Some(true),
                false => right(window, at),
            })
        }
        Condition::Not(inner) => {
            let inner = window_test(inner, scope)?;
            Box::new(move |window, at| inner(window, at).map(|passed| !passed))
        }
    })
}

/// `so_far().where { .. }.count()`, carried from row to row.
fn count_so_far<'a>(operations: &[Operation], scope: &WindowScope<'a>) -> Option<WindowValue<'a>> {
    let (Operation::Count, filters) = operations.split_last()? else {
        return None;
    };
    let mut tests = Vec::with_capacity(filters.len());
    for operation in filters {
        match operation {
            Operation::Where(block) if !(scope.names_row)(operation) => {
                tests.push(window_test(&block.condition, scope)?)
            }
            _ => return None,
        }
    }
    // For each partition, how many of its rows have been taken in and how
    // many of those passed.
    let running = RefCell::new(HashMap::<usize, (usize, i64)>::new());
    Some(Box::new(move |window, at| {
        let (partition, place) = window.place(at);
        let mut running = running.borrow_mut();
        let state = running.entry(partition).or_default();
        // A partition's first row starts it, whatever was counted before.
        if place == 0 || state.0 > place + 1 {
            *state = (0, 0);
        }
        let members = window.members(partition);
        'rows: while state.0 <= place {
            for test in &tests {
                if !test(window, members[state.0])? {
                    state.0 += 1;
                    continue 'rows;
                }
            }
            state.0 += 1;
            state.1 += 1;
        }
        owned(Value::Integer(state.1))
    }))
}
