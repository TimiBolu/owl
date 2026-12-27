//! Using a plan made for one query to answer another that differs only in
//! the values it compares with.
//!
//! The planner looks at a value in two ways: what kind it is, with a string
//! that reads as a time told apart from one that does not, and whether two
//! conditions are the same, which it drops one of. Two queries that agree in
//! both, and in everything else, are given plans that differ only in the
//! values, so the plan of one becomes the plan of the other by putting its
//! values in.

use crate::parser::{Condition, Expression, Literal, OQLQuery, Operation};
use crate::planner::operators::PhysicalOperator;
use crate::planner::types::FilterCondition;

/// The values of a query's filters, each beside the value in the same place
/// in a query like it.
pub type Values = Vec<(Literal, Literal)>;

/// The values of `remembered` paired with those of `asked`, when a plan for
/// the one can be made into a plan for the other; `None` when it cannot.
pub fn values_of(remembered: &OQLQuery, asked: &OQLQuery) -> Option<Values> {
    if remembered.collection != asked.collection
        || remembered.parameters != asked.parameters
        || remembered.operations.len() != asked.operations.len()
    {
        return None;
    }
    let mut values = Values::new();
    for pair in remembered.operations.iter().zip(&asked.operations) {
        match pair {
            (Operation::Where(left), Operation::Where(right)) => {
                pair_conditions(&left.condition, &right.condition, &mut values)?
            }
            (left, right) if left == right => {}
            _ => return None,
        }
    }
    // Values that are equal in one must be equal in the other, and only
    // those: conditions that are the same are planned as one.
    let alike = values.iter().enumerate().all(|(at, (old, new))| {
        values[..at]
            .iter()
            .all(|(other_old, other_new)| (old == other_old) == (new == other_new))
    });
    alike.then_some(values)
}

fn pair_conditions(left: &Condition, right: &Condition, values: &mut Values) -> Option<()> {
    match (left, right) {
        (
            Condition::Comparison {
                left: field,
                operator,
                right: Expression::Literal(old),
            },
            Condition::Comparison {
                left: other_field,
                operator: other_operator,
                right: Expression::Literal(new),
            },
        ) if field == other_field && operator == other_operator && same_kind(old, new) => {
            values.push((old.clone(), new.clone()));
            Some(())
        }
        (Condition::And(a, b), Condition::And(c, d))
        | (Condition::Or(a, b), Condition::Or(c, d)) => {
            pair_conditions(a, c, values)?;
            pair_conditions(b, d, values)
        }
        _ => None,
    }
}

fn same_kind(old: &Literal, new: &Literal) -> bool {
    let time = |text: &str| crate::value_semantics::parse_timestamp(text).is_some();
    match (old, new) {
        (Literal::String(old), Literal::String(new)) => time(old) == time(new),
        _ => std::mem::discriminant(old) == std::mem::discriminant(new),
    }
}

/// `plan` with each value replaced by its partner in `values`. `None` when
/// the plan holds something this does not know how to carry over.
pub fn with_values(plan: &PhysicalOperator, values: &Values) -> Option<PhysicalOperator> {
    let mut plan = plan.clone();
    put(&mut plan, values)?;
    Some(plan)
}

fn put(operator: &mut PhysicalOperator, values: &Values) -> Option<()> {
    match operator {
        PhysicalOperator::SeqScan(_) => Some(()),
        PhysicalOperator::StorageScan(scan) => put_all(&mut scan.filters, values),
        PhysicalOperator::IndexScan(scan) => put_all(&mut scan.key_conditions, values),
        PhysicalOperator::IndexUnion(union) => union
            .inputs
            .iter_mut()
            .try_for_each(|input| put(input, values)),
        PhysicalOperator::Filter(filter) => {
            put_one(&mut filter.condition, values)?;
            put(&mut filter.input, values)
        }
        PhysicalOperator::Project(project) => put(&mut project.input, values),
        PhysicalOperator::Sort(sort) => put(&mut sort.input, values),
        PhysicalOperator::Limit(limit) => put(&mut limit.input, values),
        PhysicalOperator::Offset(offset) => put(&mut offset.input, values),
        _ => None,
    }
}

fn put_all(conditions: &mut [FilterCondition], values: &Values) -> Option<()> {
    conditions
        .iter_mut()
        .try_for_each(|condition| put_one(condition, values))
}

fn put_one(condition: &mut FilterCondition, values: &Values) -> Option<()> {
    match condition {
        FilterCondition::Comparison {
            right: Expression::Literal(literal),
            ..
        } => {
            let (_, new) = values.iter().find(|(old, _)| old == literal)?;
            *literal = new.clone();
            Some(())
        }
        FilterCondition::And(left, right) | FilterCondition::Or(left, right) => {
            put_one(left, values)?;
            put_one(right, values)
        }
        _ => None,
    }
}
