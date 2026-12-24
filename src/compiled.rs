//! Conditions turned into closures once, and called for each row.
//!
//! A compiled condition answers only what it is certain of. `None` means the
//! row holds something it was not compiled for, and the caller gives the
//! whole condition to the evaluator, which answers it or says why not. So a
//! compiled condition never raises an error and never decides an odd case:
//! it can only be faster. See `docs/COMPILED_QUERIES_DESIGN.md`.

use crate::document::Value;
use crate::fields::{FieldReader, Fields};
use crate::parser::{ComparisonOperator, Condition, Expression, Literal, Operation};
use crate::DocumentSystemField;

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

/// A condition on an item of a list: its fields against constants, joined
/// by `&&`, `||` and `!`.
fn item_test(condition: &Condition, scope: &Scope) -> Option<Test> {
    Some(match condition {
        Condition::Comparison {
            left,
            operator,
            right: Expression::Literal(literal),
        } => {
            let reader = FieldReader::new(own_field(left)?);
            let operator = operator.clone();
            let wanted = (scope.literal)(literal);
            // A field an item does not hold may mean more than null.
            Box::new(move |fields| compare(reader.read(fields)?, &operator, &wanted))
        }
        Condition::Comparison { .. } => return None,
        Condition::And(left, right) => {
            let (left, right) = (item_test(left, scope)?, item_test(right, scope)?);
            Box::new(move |fields| match left(fields)? {
                true => right(fields),
                false => Some(false),
            })
        }
        Condition::Or(left, right) => {
            let (left, right) = (item_test(left, scope)?, item_test(right, scope)?);
            Box::new(move |fields| match left(fields)? {
                true => Some(true),
                false => right(fields),
            })
        }
        Condition::Not(inner) => {
            let inner = item_test(inner, scope)?;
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
                tests.push(item_test(&block.condition, scope)?)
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
