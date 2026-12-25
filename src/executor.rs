// OQL Query Executor - Document scanning and filtering

use crate::distributed::GlobalObjRef;
use crate::document::{Document, ObjRef, Value};
use crate::error::{OQLError, OQLResult};
use crate::execution::{
    build_profiled_read_executor, build_read_executor, DataChunk, OperatorExecutionStats,
    PhysicalOperatorCollect,
};
use crate::functions::FunctionRegistry;
use crate::profile_call;
// use crate::optimizer::QueryOptimizer; // TODO: Re-enable after optimizer module
use crate::parser::{
    ComparisonOperator, Condition, Expression, FieldAccess, GroupByBlock, HavingBlock, InsertBlock,
    Literal, NearestBlock, OQLQuery, Operation, SelectBlock, SortBlock, UpdateBlock, UpsertBlock,
    VectorMetric, WhereBlock,
};
use crate::planner::operators::{IndexAccessKind, PhysicalOperator};
use crate::planner::{LogicalPlanner, PhysicalPlan, PhysicalPlanner};
use crate::schema::DocumentSystemField;
use crate::schema::SchemaRegistry;
use crate::schema::{CheckOperator, FieldType, Schema, SchemaConstraint};
use crate::simulation::Clock;
use crate::storage::{DocumentStore, ProjectedRowRef, ProjectedValueRef, ScanPredicate};
use crate::streaming::{
    PaginatedResult, QueryStream, StreamConfig, StreamCursor, StreamingExecutor,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use web_time::{Duration, Instant};

/// Query execution engine for OQL with dependency injection
#[allow(dead_code)]
pub struct QueryExecutor<S: DocumentStore> {
    store: Arc<S>,
    clock: Arc<dyn Clock>,
    functions: FunctionRegistry,
    // optimizer: QueryOptimizer, // TODO: Re-enable after optimizer module
    streaming_executor: StreamingExecutor<S>,
    /// Plans made lately for reading rows in index order, each good for as
    /// long as nothing it was made from has changed.
    plans: Mutex<Vec<RememberedPlan>>,
}

/// A plan with everything the planner read to make it: the query, the
/// schema, and the indexes there were. It answers the same query when none
/// of them has changed.
struct RememberedPlan {
    query: OQLQuery,
    schema: Arc<Schema>,
    indexes: Vec<crate::storage::ScalarIndexDefinition>,
    /// `None` when the planner had no plan for the query.
    plan: Option<Arc<PhysicalPlan>>,
    /// Whether the plan sorts the rows itself rather than reading them in
    /// order from an index.
    sorts_itself: bool,
}

/// Plans remembered for reading in index order.
const PLANS_REMEMBERED: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReverseReferenceClause {
    target_schema: String,
    target_id: String,
    steps: Vec<ReverseReferenceStep>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReverseReferenceStep {
    source_schema: String,
    field_path: String,
}

#[derive(Debug, Clone, PartialEq)]
enum PathState {
    Present(Value),
    Null,
    Missing,
    BrokenReference,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReverseReferenceExplainStep {
    pub source_schema: String,
    pub field_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReverseReferenceExplainPlan {
    pub collection: String,
    pub target_schema: String,
    pub target_id_literal: String,
    pub steps: Vec<ReverseReferenceExplainStep>,
}

/// Documents returned by a query together with the physical plan that was
/// actually executed. A missing plan means the general OQL executor handled
/// the query.
#[derive(Debug)]
pub struct QueryExecution {
    pub documents: Vec<Document>,
    pub physical_plan: Option<String>,
    pub operator_profile: Option<OperatorExecutionStats>,
    pub planning_elapsed: Duration,
    /// Time spent in storage and physical operators, excluding conversion of
    /// column-major result batches into public `Document` values.
    pub execution_elapsed: Duration,
    pub materialization_elapsed: Duration,
}

/// Batch-native query output.
///
/// Safe physical reads preserve projected storage batches here instead of
/// constructing one `HashMap`-backed public document per row. Call
/// [`BatchQueryExecution::into_documents`] only at compatibility boundaries
/// that explicitly require the legacy document representation.
#[derive(Debug)]
pub struct BatchQueryExecution {
    pub chunks: Vec<DataChunk>,
    pub physical_plan: Option<String>,
    pub planning_elapsed: Duration,
    pub execution_elapsed: Duration,
}

impl BatchQueryExecution {
    pub fn len(&self) -> usize {
        self.chunks.iter().map(DataChunk::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.iter().all(DataChunk::is_empty)
    }

    pub fn projected_chunk_count(&self) -> usize {
        self.chunks
            .iter()
            .filter(|chunk| chunk.is_projected())
            .count()
    }

    pub fn into_documents(self) -> Vec<Document> {
        let capacity = self.len();
        let mut documents = Vec::with_capacity(capacity);
        for chunk in self.chunks {
            documents.extend(chunk.into_documents());
        }
        documents
    }
}

impl<S: DocumentStore> QueryExecutor<S> {
    pub fn evaluate_script_expression(&self, expression: &Expression) -> OQLResult<Value> {
        self.evaluate_expression(
            &Document::with_id("$script".to_string(), "$script".to_string(), crate::document::Fields::default()),
            expression,
        )
    }
    /// Create a new query executor with dependency injection
    pub fn new(store: Arc<S>, clock: Arc<dyn Clock>) -> Self {
        let streaming_executor = StreamingExecutor::new_with_clock(store.clone(), clock.clone());
        let mut executor = Self {
            store: store.clone(),
            clock,
            functions: FunctionRegistry::new(),
            // optimizer: QueryOptimizer::new(), // TODO: Re-enable after optimizer module
            streaming_executor,
            plans: Mutex::new(Vec::new()),
        };
        executor.load_stored_functions();
        executor
    }

    /// Take up the functions the database holds, so that a function
    /// defined before a restart is still there after it.
    fn load_stored_functions(&mut self) {
        let Ok(stored) = self
            .store
            .scan_documents(crate::functions::STORED_FUNCTIONS)
        else {
            return;
        };
        for document in stored {
            let read = crate::functions::function_of_stored(&document).and_then(|definition| {
                self.functions
                    .register_user_function(definition)
                    .map_err(|error| error.to_string())
            });
            if let Err(reason) = read {
                self.functions.note_unreadable(&document.id, reason);
            }
        }
    }

    /// The error for a call to a function that is not there.
    fn unknown_function(&self, name: &str) -> OQLError {
        match self.functions.why_unreadable(name) {
            Some(reason) => OQLError::Generic {
                message: format!(
                    "Function '{name}' is stored in this database but cannot be used: {reason}. Define it again."
                ),
            },
            // A function of values, written where only a function of rows
            // can stand: at the end of a chain.
            None if self.functions.get_function(name).is_some() => OQLError::Generic {
                message: format!(
                    "{name}() is given its values in brackets and cannot end a chain: write {name}(..), \
                     as in {name}(.field) or {name}(collection.field)"
                ),
            },
            None => {
                let closest = self
                    .functions
                    .function_names()
                    .into_iter()
                    .map(|known| (Self::edit_distance(&known, name), known))
                    .filter(|(distance, _)| *distance <= 2)
                    .min()
                    .map(|(_, known)| format!(". Did you mean '{known}'?"))
                    .unwrap_or_default();
                OQLError::Generic {
                    message: format!("Unknown function: {name}{closest}"),
                }
            }
        }
    }

    /// Create a new query executor with production clock (for backward compatibility)
    pub fn new_with_real_clock(store: Arc<S>) -> Self {
        use crate::simulation::RealClock;
        Self::new(store, Arc::new(RealClock::new()))
    }

    pub fn explain_reverse_reference_prefilter(
        &self,
        query: &OQLQuery,
    ) -> OQLResult<Vec<ReverseReferenceExplainPlan>> {
        let Some(Operation::Where(where_block)) = query.operations.first() else {
            return Ok(Vec::new());
        };

        let clauses =
            self.collect_reverse_reference_clauses(&query.collection, &where_block.condition)?;
        Ok(clauses
            .into_iter()
            .map(|clause| ReverseReferenceExplainPlan {
                collection: query.collection.clone(),
                target_schema: clause.target_schema,
                target_id_literal: clause.target_id,
                steps: clause
                    .steps
                    .into_iter()
                    .map(|step| ReverseReferenceExplainStep {
                        source_schema: step.source_schema,
                        field_path: step.field_path,
                    })
                    .collect(),
            })
            .collect())
    }

    /// Define a function, here and in the database: it is written as any
    /// document is, so it is there after a restart, and a transaction that
    /// is rolled back does not keep it.
    pub fn register_user_function(
        &mut self,
        func_def: crate::parser::FunctionDefinition,
    ) -> OQLResult<()> {
        let stored = crate::functions::stored_function(&func_def)?;
        let name = func_def.name.clone();
        self.functions.register_user_function(func_def)?;
        if let Err(error) = self.store.put_document(&stored) {
            self.unregister_user_function(&name);
            return Err(error);
        }
        Ok(())
    }

    /// See and define the same OQL functions as `other` from now on. A
    /// script runs on an executor of its own, and this is what makes a
    /// function it defines outlast it.
    pub fn share_functions_with(&mut self, other: &Self) {
        self.functions.share_user_functions(&other.functions);
    }

    /// Undo a definition that did not last, for example when the
    /// transaction that made it is rolled back: the function is again what
    /// the database holds, or what the standard library ships, or nothing.
    pub fn unregister_user_function(&mut self, name: &str) {
        let stored = self
            .store
            .get_document(crate::functions::STORED_FUNCTIONS, &name.to_string())
            .ok()
            .flatten()
            .and_then(|document| crate::functions::function_of_stored(&document).ok());
        self.functions.restore_user_function(name, stored);
    }

    /// Get access to the underlying store (for testing)
    pub fn store(&self) -> &Arc<S> {
        &self.store
    }

    /// Whether a statement changes the database: it inserts, updates,
    /// deletes or defines a function, or it calls a function, which may.
    pub fn writes(query: &OQLQuery) -> bool {
        query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::Update(_)
                    | Operation::Delete
                    | Operation::FunctionDef(_)
            )
        })
    }

    /// Check a statement without running it: that its collection exists,
    /// that every name it reads is one the schemas declare, that every
    /// function it calls is defined, and that no comparison is between
    /// kinds that could never be equal. Nothing is read and nothing is
    /// written.
    ///
    /// These are the checks a statement gets before it runs, so a
    /// statement this refuses would have been refused when run. One it
    /// passes can still fail on a value, as `1 / 0` does.
    pub fn check_query(&self, query: &OQLQuery) -> OQLResult<()> {
        let _statement = StatementGuard::enter();
        let described = match query.operations.split_last() {
            Some((Operation::Explain, described)) => Some(OQLQuery {
                collection: query.collection.clone(),
                operations: described.to_vec(), ..Default::default()
            }),
            _ => None,
        };
        let query = described.as_ref().unwrap_or(query);
        self.check_functions(query)?;
        if matches!(query.operations.first(), Some(Operation::Call(_))) {
            return Ok(());
        }
        let makes = query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::FunctionDef(_)
            )
        });
        if !makes && self.schema_of(&query.collection)?.is_none() {
            self.check_collection_is_known(&query.collection)?;
        }
        self.validate_declared_paths(query)?;
        if query
            .operations
            .iter()
            .any(|operation| matches!(operation, Operation::Capture { .. }))
        {
            self.plan_captures(query)?;
        }
        Ok(())
    }

    /// Every function a statement calls, anywhere in it, must be defined.
    fn check_functions(&self, query: &OQLQuery) -> OQLResult<()> {
        fn calls(node: &serde_json::Value, found: &mut Vec<String>) {
            match node {
                serde_json::Value::Object(fields) => {
                    if let Some(name) = fields
                        .get("FunctionCall")
                        .and_then(|call| call.get("name"))
                        .and_then(|name| name.as_str())
                    {
                        found.push(name.to_string());
                    }
                    // A function a statement defines is checked when called.
                    for (key, value) in fields {
                        if key != "FunctionDef" {
                            calls(value, found);
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|item| calls(item, found)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        if let Ok(tree) = serde_json::to_value(query) {
            calls(&tree, &mut found);
        }
        for name in found {
            if !self.function_is_known(&name) {
                return Err(self.unknown_function(&name));
            }
        }
        Ok(())
    }

    /// Whether `name` can be called: a function, an aggregate, a position
    /// in a window, or one of the forms the language itself gives.
    fn function_is_known(&self, name: &str) -> bool {
        matches!(name, "exists" | "is_null" | "is_missing" | "is_broken_ref")
            || name.starts_with('$')
            || name.starts_with('_')
            || name == crate::parser::LOCAL_VALUE
            || Self::is_aggregate_name(name)
            || WindowFrame::is_position_function(name)
            || self.functions.get_function(name).is_some()
            || self.functions.get_user_function(name).is_some()
    }

    /// The functions that can be called, for a catalogue.
    pub fn functions(&self) -> &FunctionRegistry {
        &self.functions
    }

    /// Get function names (for testing)
    pub fn function_names(&self) -> Vec<String> {
        self.functions.function_names()
    }

    // TODO: Re-enable after optimizer module
    // /// Get access to the query optimizer
    // pub fn optimizer(&self) -> &QueryOptimizer {
    //     &self.optimizer
    // }
    //
    // /// Get query execution statistics
    // pub fn get_query_stats(&self) -> OQLResult<HashMap<String, crate::optimizer::QueryStats>> {
    //     self.optimizer.get_query_stats()
    // }
    //
    // /// Get index recommendations
    // pub fn get_index_recommendations(&self) -> OQLResult<Vec<crate::optimizer::IndexRecommendation>> {
    //     self.optimizer.get_index_recommendations()
    // }

    /// Clear query result cache
    /// TODO: Re-enable after optimizer module
    pub fn clear_query_cache(&self) -> OQLResult<()> {
        // self.optimizer.clear_cache()
        Ok(())
    }

    /// Execute a query as a stream for memory-efficient processing
    pub fn execute_query_stream(
        &self,
        query: &OQLQuery,
        config: StreamConfig,
    ) -> OQLResult<QueryStream<S>> {
        self.streaming_executor
            .execute_stream(query.clone(), config)
    }

    /// Execute a paginated query
    pub fn execute_paginated_query(
        &self,
        query: &OQLQuery,
        page_size: usize,
        cursor: Option<StreamCursor>,
    ) -> OQLResult<PaginatedResult> {
        self.streaming_executor
            .execute_paginated(query.clone(), page_size, cursor)
    }

    /// Count total documents for a query
    pub fn count_query_results(&self, query: &OQLQuery) -> OQLResult<usize> {
        self.streaming_executor.count_documents(query)
    }

    /// Execute an OQL query and return matching documents
    pub fn execute_query(&self, query: &OQLQuery) -> OQLResult<Vec<Document>> {
        let outermost = !StatementGuard::active();
        let _parameters = (!query.parameters.is_empty())
            .then(|| QueryParametersGuard::enter(query.parameters.clone()));
        let mut rows = self.atomically(query, || self.execute_statement(query))?;
        if outermost {
            Self::name_plain_values(query, &mut rows);
        }
        Ok(rows)
    }

    /// The rows of `customers.city.distinct()` are plain values. In the
    /// answer each is a row with one field, named for the path that gave
    /// it, as `customers.select { city }.distinct()` would name it.
    fn name_plain_values(query: &OQLQuery, rows: &mut [Document]) {
        if !rows.iter().any(|row| row.fields.contains_key(SCALAR_ROW_FIELD)) {
            return;
        }
        let name = query
            .operations
            .iter()
            .rev()
            .find_map(|operation| match operation {
                Operation::Step(path) => path.path.last().cloned(),
                _ => None,
            })
            .unwrap_or_else(|| "value".to_string());
        for row in rows {
            if row.fields.len() == 1 {
                if let Some(value) = row.fields.remove(SCALAR_ROW_FIELD) {
                    row.fields.insert(name.clone(), value);
                }
            }
        }
    }

    /// Run a statement so that, if it writes, it is one indivisible step.
    ///
    /// A statement that writes reads first: the rows to update, the id that
    /// must be free, the value to add one to. Run on its own it takes
    /// effect only if nobody else changed what it wrote in the meantime,
    /// and is otherwise run again, so `update { stock: .stock - 1 }` from
    /// two callers takes two off and `where { .version == 3 }.update { .. }`
    /// is a compare-and-set. Inside a transaction, or inside another
    /// statement, it is part of that instead.
    fn atomically<T>(
        &self,
        query: &OQLQuery,
        mut statement: impl FnMut() -> OQLResult<T>,
    ) -> OQLResult<T> {
        let writes = query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::Update(_)
                    | Operation::Delete
            )
        });
        if !writes || StatementGuard::active() {
            return statement();
        }
        let mut outcome = None;
        self.store.run_atomically(&mut || {
            outcome = Some(statement()?);
            Ok(())
        })?;
        outcome.ok_or_else(|| OQLError::Generic {
            message: "the statement did not run".to_string(),
        })
    }

    fn execute_statement(&self, query: &OQLQuery) -> OQLResult<Vec<Document>> {
        let _statement = StatementGuard::enter();
        for operation in &query.operations {
            if let Operation::Sort(sort) = operation {
                self.check_sort_functions(sort)?;
            }
        }
        if let Some(Operation::Call(arguments)) = query.operations.first() {
            return self.execute_call_query(query, arguments);
        }
        // A read of a collection that has no schema and has never held a
        // row is far more often a misspelt name than an empty collection.
        let writes = query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::FunctionDef(_)
            )
        });
        if !writes && self.schema_of(&query.collection)?.is_none() {
            self.check_collection_is_known(&query.collection)?;
        }
        profile_call!("execute_query", {
            if let Some(documents) = self.tie_broken_top_k(query)? {
                self.validate_declared_paths(query)?;
                return Ok(documents);
            }
            if let Some((plan, by_id)) = self.try_plan_ordered_read(query)? {
                self.validate_declared_paths(query)?;
                let mut rows = self.execute_read_plan(&plan)?;
                if by_id {
                    rows.sort_by(|left, right| left.id.cmp(&right.id));
                }
                Self::name_absent_selected_fields(query, &mut rows);
                return Ok(rows);
            }

            self.execute_general_query(query)
        })
    }

    /// A `select` names its fields in every row: one a row has no value for
    /// is `null` there, not missing. Rows fetched through an index carry
    /// only the values their records hold, so the rest are named here, as
    /// they already are in rows read by a scan.
    fn name_absent_selected_fields(query: &OQLQuery, rows: &mut [Document]) {
        // Only when the `select` is what shapes the result: nothing after it
        // but filters, a sort or a limit.
        let Some(at) = query
            .operations
            .iter()
            .rposition(|operation| matches!(operation, Operation::Select(_)))
        else {
            return;
        };
        let shaped_later = query.operations[at + 1..].iter().any(|operation| {
            !matches!(operation, Operation::Where(_) | Operation::Sort(_) | Operation::Limit(_))
        });
        let Operation::Select(select) = &query.operations[at] else {
            return;
        };
        if shaped_later {
            return;
        }
        let names: Vec<&String> = select
            .fields
            .iter()
            .filter_map(|field| match &field.expression {
                Expression::FieldAccess(access) if access.path.len() == 1 && access.path[0] != "*" => {
                    Some(field.alias.as_ref().unwrap_or(&access.path[0]))
                }
                _ => None,
            })
            .collect();
        for row in rows {
            for name in &names {
                if !row.fields.contains_key(*name) {
                    row.fields.insert((*name).clone(), Value::Null);
                }
            }
        }
    }

    /// Execute a read while retaining Owl's batch-native result representation.
    ///
    /// This is the preferred boundary for broad projections and streaming
    /// consumers. Queries outside the safe physical-read subset remain fully
    /// supported by wrapping their established document output in chunks.
    pub fn execute_query_batches(&self, query: &OQLQuery) -> OQLResult<BatchQueryExecution> {
        self.atomically(query, || self.execute_statement_batches(query))
    }

    fn execute_statement_batches(&self, query: &OQLQuery) -> OQLResult<BatchQueryExecution> {
        let _statement = StatementGuard::enter();
        let planning_started = Instant::now();
        // Batches are handed on as they are read, so a plan whose rows
        // must be put back in order afterwards is not used for them.
        let plan = self
            .try_plan_ordered_read(query)?
            .and_then(|(plan, by_id)| (!by_id).then_some(plan));
        let planning_elapsed = planning_started.elapsed();

        if let Some(plan) = plan {
            let physical_plan = plan.root.explain();
            let execution_started = Instant::now();
            let chunks = self.execute_read_plan_batches(&plan)?;
            return Ok(BatchQueryExecution {
                chunks,
                physical_plan: Some(physical_plan),
                planning_elapsed,
                execution_elapsed: execution_started.elapsed(),
            });
        }

        let execution_started = Instant::now();
        let documents = self.execute_general_query(query)?;
        Ok(BatchQueryExecution {
            chunks: (!documents.is_empty())
                .then(|| DataChunk::new(documents))
                .into_iter()
                .collect(),
            physical_plan: None,
            planning_elapsed,
            execution_elapsed: execution_started.elapsed(),
        })
    }

    /// Execute a query and report the physical plan that was actually used.
    /// Planning and execution share one plan, so observability does not cause
    /// a second planner pass or risk describing a different execution.
    pub fn execute_query_with_plan(&self, query: &OQLQuery) -> OQLResult<QueryExecution> {
        self.atomically(query, || self.execute_statement_with_plan(query))
    }

    fn execute_statement_with_plan(&self, query: &OQLQuery) -> OQLResult<QueryExecution> {
        let _statement = StatementGuard::enter();
        profile_call!("execute_query_with_plan", {
            let planning_started = Instant::now();
            let plan = self.try_plan_ordered_read(query)?;
            let planning_elapsed = planning_started.elapsed();

            if let Some((plan, by_id)) = plan {
                let physical_plan = plan.root.explain();
                let execution_started = Instant::now();
                let (mut documents, operator_profile, materialization_elapsed) =
                    self.execute_read_plan_profiled(&plan)?;
                if by_id {
                    documents.sort_by(|left, right| left.id.cmp(&right.id));
                }
                let total_execution = execution_started.elapsed();
                return Ok(QueryExecution {
                    documents,
                    physical_plan: Some(physical_plan),
                    operator_profile: Some(operator_profile),
                    planning_elapsed,
                    execution_elapsed: total_execution.saturating_sub(materialization_elapsed),
                    materialization_elapsed,
                });
            }

            let execution_started = Instant::now();
            Ok(QueryExecution {
                documents: self.execute_general_query(query)?,
                physical_plan: None,
                operator_profile: None,
                planning_elapsed,
                execution_elapsed: execution_started.elapsed(),
                materialization_elapsed: Duration::ZERO,
            })
        })
    }

    fn execute_general_query(&self, query: &OQLQuery) -> OQLResult<Vec<Document>> {
        if let Some((Operation::Explain, described)) = query.operations.split_last() {
            return self.explain_query(&OQLQuery {
                collection: query.collection.clone(),
                operations: described.to_vec(), ..Default::default()
            });
        }
        self.validate_declared_paths(query)?;
        // The elements of a list each row holds, grouped, are folded as
        // they are read; no row is made of an element.
        let unwinds = {
            let leading = query
                .operations
                .iter()
                .take_while(|operation| matches!(operation, Operation::Where(_)))
                .count();
            matches!(
                &query.operations[leading..],
                [Operation::Step(step), Operation::GroupBy(_), Operation::Select(_) | Operation::Having(_), ..]
                    if step.path.len() == 1
            )
        };
        if unwinds {
            if let Some(documents) = self.aggregate_from_columns(query, true)? {
                return Ok(documents);
            }
        }
        // Everything before the first operation that only this route knows
        // runs as a query of its own, with every shortcut open to it; the
        // rest is applied to its rows one operation at a time.
        let limited = Self::limit_before_select(query);
        let query = limited.as_ref().unwrap_or(query);
        let named = self.reduction_named(query)?;
        let query = named.as_ref().unwrap_or(query);
        let filtered = Self::combined_as_one_filter(query);
        let query = filtered.as_ref().unwrap_or(query);
        // A name read of a captured row is checked against the block as
        // it was written, wherever its conditions then run.
        let written = query;
        let planned = self.plan_captures(query)?;
        let query = planned.as_ref().unwrap_or(query);
        let origin = Self::step_keeping_origin(query);
        let plain = query.operations.iter().position(Self::runs_plainly);
        let split = match (plain, &origin) {
            (Some(plain), Some((step, _))) => Some(plain.min(*step)),
            (plain, origin) => plain.or(origin.as_ref().map(|(step, _)| *step)),
        };
        if let Some(at) = split {
            let (before, after) = query.operations.split_at(at);
            // A function called for each row of a whole collection reads
            // the rows where they are; it may not need them all.
            let mut whole = match after.first() {
                Some(Operation::AggregateExpr { function, .. })
                    if before.is_empty() && !Self::is_aggregate_name(function) =>
                {
                    self.store.scan_documents_shared(&query.collection)?
                }
                _ => None,
            };
            // A walk that does not keep the way reads only two things of
            // the rows it starts from: which rows they are, and the field
            // it leaves them by when that is one they hold.
            let mut before = before.to_vec();
            // Not when what follows names the rows it starts from: then
            // any of their fields may be read.
            if let (Some(Operation::Walk { path, paths: false, .. }), None) = (after.first(), &origin) {
                let narrowed = before.iter().all(|operation| {
                    matches!(
                        operation,
                        Operation::Where(_) | Operation::Sort(_) | Operation::Limit(_) | Operation::Offset(_)
                    )
                });
                if let (true, Some(schema)) = (narrowed, self.schema_of(&query.collection)?) {
                    let mut names = vec!["id".to_string()];
                    names.extend(path.path.first().filter(|name| schema.fields.contains_key(*name)).cloned());
                    before.push(Operation::Select(SelectBlock {
                        fields: names
                            .into_iter()
                            .map(|name| crate::parser::SelectField {
                                alias: None,
                                expression: Expression::FieldAccess(FieldAccess { path: vec![name] }),
                            })
                            .collect(),
                    }));
                }
            }
            // A query that is run in two parts reads the first part's rows
            // for what the whole of it reads: when every field that is read
            // is one the schema declares, the rest are not decoded.
            if whole.is_none()
                && !matches!(before.last(), Some(Operation::Select(_)))
                && before.iter().all(|operation| {
                    matches!(
                        operation,
                        Operation::Where(_) | Operation::Sort(_) | Operation::Limit(_) | Operation::Offset(_)
                    )
                })
            {
                if let (Some(read), Some(schema)) = (self.fields_read_by(query), self.schema_of(&query.collection)?) {
                    // A name the schema does not declare is not held by any row (a
                    // row may not hold what the schema does not declare), so it reads
                    // as absent with the other fields decoded or not.
                    let stored: Vec<String> = read
                        .iter()
                        .filter(|name| schema.fields.contains_key(*name))
                        .cloned()
                        .collect();
                    if !stored.is_empty() && stored.len() < schema.fields.len() {
                        let mut stored = stored;
                        stored.sort();
                        before.push(Operation::Select(SelectBlock {
                            fields: stored
                                .into_iter()
                                .map(|name| crate::parser::SelectField {
                                    alias: None,
                                    expression: Expression::FieldAccess(FieldAccess { path: vec![name] }),
                                })
                                .collect(),
                        }));
                    }
                }
            }
            // For `explain()`: the steps as they are taken. Taken out
            // while this query runs, so a query nested in it notes nothing.
            let mut recording = EXPLAIN_STEPS.with(|steps| steps.borrow_mut().take());
            let read_started = Instant::now();
            let reached_back = match after.first() {
                Some(Operation::Capture { .. }) => self.rows_reached_back(query, at)?,
                _ => None,
            };
            if let Some(recorded) = &mut recording {
                recorded.before = query.operations[..at].to_vec();
                recorded.reached_back = reached_back
                    .as_ref()
                    .map(|reached| (reached.name.clone(), reached.reads.clone()));
                recorded.expected = reached_back.as_ref().and_then(|reached| reached.expected);
            }
            // Sorted, partitioned and shaped without a copy of the rows in
            // between.
            let in_place = match (&query.operations[..at], after) {
                ([Operation::Sort(sort)], [Operation::PartitionBy(partition), Operation::Select(select), ..])
                    if recording.is_none()
                        && reached_back.is_none()
                        && whole.is_none()
                        && !Self::starts_in_scan_order(written, query)
                        && COLUMN_AGGREGATION.with(|enabled| enabled.get())
                        && Self::plan_select(select).is_some()
                        && !select.fields.iter().any(|field| {
                            Self::expression_contains_aggregate(&field.expression)
                        }) =>
                {
                    self.select_over_stored(&query.collection, sort, partition, select)?
                }
                _ => None,
            };
            let mut taken = if in_place.is_some() { 2 } else { 0 };
            let mut documents = match (reached_back, &whole) {
                _ if in_place.is_some() => in_place.unwrap_or_default(),
                (Some(reached), _) => reached.rows,
                (None, Some(_)) => Vec::new(),
                (None, None) => {
                    let mut rows = self.execute_general_query(&OQLQuery {
                        collection: query.collection.clone(),
                        operations: before.clone(), ..Default::default()
                    })?;
                    if Self::starts_in_scan_order(written, query) {
                        rows.sort_by(|left, right| left.id.cmp(&right.id));
                    }
                    rows
                }
            };
            if let Some(recorded) = &mut recording {
                let from = match &recorded.reached_back {
                    Some((name, _)) => format!(", reached back from {name}"),
                    None => String::new(),
                };
                let name = match at {
                    0 => format!("{}{from}", query.collection),
                    entries => {
                        format!("{}, {entries} entr{}{from}", query.collection, if entries == 1 { "y" } else { "ies" })
                    }
                };
                recorded.steps.push(Self::explained_step(name, None, &documents, read_started));
            }
            let mut grouped = before
                .iter()
                .any(|operation| matches!(operation, Operation::GroupBy(_)));
            for (position, operation) in after.iter().enumerate() {
                if taken > 0 {
                    taken -= 1;
                    continue;
                }
                let rows_in = documents.len();
                within_budget(rows_in)?;
                let step_started = Instant::now();
                if origin.is_none() && recording.is_none() {
                    if let Some((answer, used)) =
                        self.walk_ahead(&documents, &after[position..], &query.collection)?
                    {
                        documents = answer;
                        taken = used;
                        continue;
                    }
                }
                if grouped
                    && documents.is_empty()
                    && matches!(operation, Operation::Select(_) | Operation::Having(_))
                {
                    if let Some(recorded) = &mut recording {
                        recorded.steps.push(Self::explained_step(
                            Self::entry_as_written(operation),
                            Some(rows_in),
                            &documents,
                            step_started,
                        ));
                    }
                    continue;
                }
                documents = match operation {
                    Operation::Sort(sort) => self.sort_keeping(
                        documents,
                        sort,
                        Self::rows_kept_after_sort(after, position),
                    )?,
                    Operation::Combine { how, other } => {
                        let whole = |operations: &[Operation]| {
                            operations.iter().all(|operation| {
                                matches!(
                                    operation,
                                    Operation::Where(_)
                                        | Operation::Sort(_)
                                        | Operation::Limit(_)
                                        | Operation::Offset(_)
                                        | Operation::Distinct
                                        | Operation::Combine { .. }
                                )
                            })
                        };
                        let same_rows = whole(&query.operations[..at + position])
                            && match other {
                                Expression::QueryExpression { query: theirs } => {
                                    theirs.collection == query.collection
                                        && whole(&theirs.operations)
                                        && !theirs.operations.iter().any(|operation| {
                                            matches!(operation, Operation::Combine { .. })
                                        })
                                }
                                Expression::Identifier(name) => *name == query.collection,
                                _ => false,
                            };
                        // An earlier combination with shaped rows would have
                        // left rows that are not this collection's.
                        let same_rows = same_rows
                            && query.operations[..at + position].iter().all(|operation| {
                                match operation {
                                    Operation::Combine { other, .. } => match other {
                                        Expression::QueryExpression { query: theirs } => {
                                            theirs.collection == query.collection
                                                && whole(&theirs.operations)
                                        }
                                        Expression::Identifier(name) => *name == query.collection,
                                        _ => false,
                                    },
                                    _ => true,
                                }
                            });
                        self.apply_combine(documents, how, other, &query.collection, same_rows)?
                    }
                    Operation::AggregateExpr { function, input }
                        if !Self::is_aggregate_name(function) =>
                    {
                        self.apply_function_to(
                            match whole.take() {
                                Some(rows) => RowsIn::Shared(rows),
                                None => RowsIn::Owned(documents),
                            },
                            function,
                            input,
                            &query.collection,
                            &after[position + 1..],
                        )?
                    }
                    Operation::Step(path) if origin.is_some() => {
                        // What follows may name the rows in hand, whose
                        // collection is the one the query starts from or
                        // one an earlier step reached; or a collection
                        // this step's own path passes through.
                        let following = &after[position + 1..];
                        let in_hand = documents.first().map(|row| row.schema.clone());
                        let wanted = in_hand
                            .as_deref()
                            .map(|collection| Self::anchored_paths(following, collection))
                            .filter(|paths| !paths.is_empty());
                        match (in_hand, wanted) {
                            (Some(collection), Some(wanted)) => {
                                self.step_from_origin(documents, path, &collection, Some(&wanted))?
                            }
                            _ => {
                                let mut reached = Vec::new();
                                for document in documents {
                                    match self.path_keeping_origin(&document, &path.path, following)? {
                                        Some(rows) => reached.extend(rows),
                                        None => reached.extend(self.step_from_origin(
                                            vec![document],
                                            path,
                                            &query.collection,
                                            None,
                                        )?),
                                    }
                                }
                                reached
                            }
                        }
                    }
                    Operation::Walk { path, depth, every, paths } if origin.is_some() => {
                        // What follows may name the rows the walk starts
                        // from, or a row an earlier step kept. Each row
                        // reached answers for the one it was reached from.
                        let following = &after[position + 1..];
                        let in_hand = documents.first().map(|row| row.schema.clone());
                        let wanted = in_hand
                            .as_deref()
                            .map(|collection| Self::anchored_paths(following, collection))
                            .filter(|paths| !paths.is_empty());
                        let collection = in_hand.unwrap_or_default();
                        for document in &mut documents {
                            if let Some(origin) = self.origin_of(document, &collection, wanted.as_deref())? {
                                document.fields.insert(ORIGIN_FIELD.to_string(), origin);
                            }
                        }
                        if documents.iter().any(|row| row.fields.contains_key(ORIGIN_FIELD)) {
                            // A row reached from two starting rows has two
                            // rows to answer for, so each start is walked
                            // on its own.
                            let mut reached = Vec::new();
                            for document in documents {
                                reached.extend(self.apply_walk(
                                    vec![document],
                                    path,
                                    depth.as_ref(),
                                    None,
                                    *every,
                                    *paths,
                                )?);
                            }
                            reached
                        } else {
                            self.apply_walk(documents, path, depth.as_ref(), None, *every, *paths)?
                        }
                    }
                    Operation::Capture { name, source, optional } => {
                        let stored = Self::rows_are_stored(&query.operations[..at + position]);
                        let rows = self.apply_capture(documents, name, source, *optional, stored)?;
                        self.check_captured_names(&rows, name, Self::written_after(written, name))?;
                        rows
                    }
                    // Not while the steps are being recorded: each is shown.
                    Operation::GroupBy(group) if recording.is_none() => {
                        match self.fold_group_in_hand(&documents, group, &after[position + 1..])? {
                            Some((rows, used)) => {
                                taken = used;
                                rows
                            }
                            None => self.apply_operation(documents, operation, &query.collection)?,
                        }
                    }
                    _ => self.apply_operation(documents, operation, &query.collection)?,
                };
                if let Some(recorded) = &mut recording {
                    let mut step = Self::explained_step(
                        Self::entry_as_written(operation),
                        Some(rows_in),
                        &documents,
                        step_started,
                    );
                    // A walk: how many rows each depth reached.
                    if matches!(operation, Operation::Walk { .. }) {
                        let mut depths: Vec<i64> = Vec::new();
                        for row in &documents {
                            if let Some(Value::Integer(depth)) = row.fields.get(WALK_DEPTH_FIELD) {
                                let at = (*depth).max(1) as usize - 1;
                                if depths.len() <= at {
                                    depths.resize(at + 1, 0);
                                }
                                depths[at] += 1;
                            }
                        }
                        step.insert("depths".to_string(), Value::List(depths.into_iter().map(Value::Integer).collect()));
                    }
                    recorded.steps.push(step);
                }
                grouped |= matches!(operation, Operation::GroupBy(_));
            }
            EXPLAIN_STEPS.with(|steps| *steps.borrow_mut() = recording);
            // Rows that were not reshaped still hold the rows captured for
            // them, which are not theirs to show.
            if after.iter().any(|operation| matches!(operation, Operation::Capture { .. })) {
                for document in &mut documents {
                    document
                        .fields
                        .retain(|name, _| !name.starts_with(crate::parser::CAPTURE_PREFIX));
                }
            }
            return Ok(documents);
        }
        let ranged = self.pattern_ranges(query)?;
        let query = ranged.as_ref().unwrap_or(query);
        let schema = self.schema_of(&query.collection)?;
        let reordered = Self::storage_filter_first(query, schema.as_deref());
        let query = reordered.as_ref().unwrap_or(query);
        if let Some(documents) = self.aggregate_from_columns(query, false)? {
            return Ok(documents);
        }
        // How many values a followed path takes is how many groups it
        // makes, which the columns can answer. Only they are asked: by
        // rows, the query as written is no worse.
        if let Some(grouped) = Self::distinct_path_as_groups(query) {
            if let Some(documents) = self.aggregate_from_columns(&grouped, false)? {
                return Ok(documents);
            }
        }
        let mut documents = Vec::new();
        let mut is_insert_only = false;
        let mut filters_applied = 0;

        // Check if this is an INSERT-only operation
        if query.operations.len() == 1 {
            match &query.operations[0] {
                Operation::Insert(_) | Operation::InsertMany(_) | Operation::InsertFrom(_) => {
                    is_insert_only = true;
                }
                _ => {}
            }
        }

        // For non-INSERT operations, start by scanning the collection
        if !is_insert_only {
            let scanned_docs =
                if let Some((rows, applied)) = self.nearest_from_column(query)? {
                    // The filters and the search are done: only the rows
                    // found were read.
                    filters_applied = applied;
                    rows
                } else if let Some((rows, applied)) = self.sort_as_search(query)? {
                    filters_applied = applied;
                    rows
                } else if let Some((rows, applied)) = self.first_rows_by_id(query)? {
                    filters_applied = applied;
                    rows
                } else if let Some(prefiltered) = self.prefilter_documents_for_query(query)? {
                    prefiltered
                } else if let Some(rows) = self.rows_through_reference(query)? {
                    // Only rows that can pass the filter; it still runs.
                    rows
                } else if let Some(rows) = self.count_from_columns(query)? {
                    // Whole columns answer a filter on plain fields without
                    // reaching into a single row.
                    return Ok(rows);
                } else if let Some(rows) = self.count_by_tallies(query)? {
                    return Ok(rows);
                } else if let Some(rows) = self.count_of_held_rows(query)? {
                    // Rows the store holds decoded are judged where they
                    // are, which costs less than reading their columns.
                    return Ok(rows);
                } else if let Some(documents) = self.aggregate_from_columns(query, true)? {
                    // Nothing narrows the read, so every row is visited
                    // once and none is kept.
                    return Ok(documents);
                } else if let Some((plan, applied)) = self.pipeline_prefix(query)? {
                    // An index that narrows the read beats visiting every
                    // row; without one, shaping rows as they are read does.
                    let mut lent = None;
                    if !Self::contains_native_index_scan(&plan.root) {
                        if let Some(documents) = self.select_from_columns(query)? {
                            return Ok(documents);
                        }
                        // Every row is visited either way. Filtering the
                        // rows the store holds copies only those that pass.
                        lent = self.rows_by_reference(query)?;
                    }
                    match lent {
                        Some((rows, done)) => {
                            filters_applied = done;
                            rows
                        }
                        None => {
                            // Storage already applied the leading filters.
                            filters_applied = applied;
                            let mut rows = self.execute_read_plan(&plan)?;
                            // An index gives rows in its own order. A
                            // filter does not reorder rows, so they are
                            // put back as a scan gives them: by id.
                            if Self::contains_native_index_scan(&plan.root) {
                                rows.sort_by(|left, right| left.id.cmp(&right.id));
                            }
                            rows
                        }
                    }
                } else if let Some(documents) = self.select_from_columns(query)? {
                    return Ok(documents);
                } else if let Some((rows, applied)) = self.rows_by_reference(query)? {
                    filters_applied = applied;
                    rows
                } else if let Some(fields) = self.fields_read_by(query) {
                    // The query shapes its own output and names every field
                    // it reads, so the rest need not be decoded.
                    match self.store.scan_documents_filtered_projection(
                        &query.collection,
                        &[],
                        Some(&fields),
                    )? {
                        Some(documents) => documents,
                        None => self
                            .store
                            .scan_documents_projection(&query.collection, &fields)?,
                    }
                } else {
                    self.scan_collection(&query.collection)?
                };
            documents.extend(scanned_docs);
        }

        // Apply operations in sequence
        let mut grouped = false;
        let mut taken = 0;
        for (position, operation) in query.operations.iter().enumerate().skip(filters_applied) {
            // Operations a fold has already answered.
            if taken > 0 {
                taken -= 1;
                continue;
            }
            // Grouping an empty collection yields no groups, so there is no
            // group row to project or filter. Without this, an aggregate
            // `select` would see no rows and summarise the whole (empty)
            // collection into one phantom result.
            if grouped
                && documents.is_empty()
                && matches!(operation, Operation::Select(_) | Operation::Having(_))
            {
                continue;
            }
            if let Some((answer, used)) =
                self.walk_ahead(&documents, &query.operations[position..], &query.collection)?
            {
                documents = answer;
                taken = used;
                continue;
            }
            let temp_docs = std::mem::take(&mut documents);
            documents = match operation {
                // Only the rows the following `limit` keeps are put in order.
                Operation::Sort(sort) => self.sort_keeping(
                    temp_docs,
                    sort,
                    Self::rows_kept_after_sort(&query.operations, position),
                )?,
                Operation::GroupBy(group) => {
                    match self.fold_group_in_hand(&temp_docs, group, &query.operations[position + 1..])? {
                        Some((rows, used)) => {
                            taken = used;
                            rows
                        }
                        None => self.apply_operation(temp_docs, operation, &query.collection)?,
                    }
                }
                _ => self.apply_operation(temp_docs, operation, &query.collection)?,
            };
            grouped |= matches!(operation, Operation::GroupBy(_));
        }

        Ok(documents)
    }

    /// The first path step of a query whose later operations name the
    /// collection to read the row an element came from, as in
    /// `tasks.worklog.group_by { .state, task: tasks.state }`, with the
    /// paths they read.
    fn step_keeping_origin(query: &OQLQuery) -> Option<(usize, Vec<Vec<String>>)> {
        let step = query
            .operations
            .iter()
            .position(|operation| matches!(operation, Operation::Step(_) | Operation::Walk { .. }))?;
        // Any `name.field` after the step may name the collection the
        // query starts from, or one the steps pass through.
        let after = &query.operations[step + 1..];
        let named = serde_json::to_value(after).map_or(true, |tree| Self::reads_by_name(&tree));
        named.then(|| (step, Self::anchored_paths(after, &query.collection)))
    }

    /// Whether anything in a query's operations is read as `name.field`.
    fn reads_by_name(node: &serde_json::Value) -> bool {
        match node {
            serde_json::Value::Object(fields) => {
                fields.contains_key("ChainedAccess") || fields.values().any(Self::reads_by_name)
            }
            serde_json::Value::Array(items) => items.iter().any(Self::reads_by_name),
            _ => false,
        }
    }

    /// `.where { .. }.select { c: .a.b }.distinct().count()` as the count of
    /// the groups `.a.b` makes. `None` for any other query.
    fn distinct_path_as_groups(query: &OQLQuery) -> Option<OQLQuery> {
        let leading = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        let [Operation::Select(select), Operation::Distinct, Operation::Count] =
            &query.operations[leading..]
        else {
            return None;
        };
        let [crate::parser::SelectField {
            expression: Expression::FieldAccess(path),
            ..
        }] = select.fields.as_slice()
        else {
            return None;
        };
        // One step is a field of the row itself, which may hold a list.
        if path.path.len() < 2 {
            return None;
        }
        let mut operations = query.operations[..leading].to_vec();
        operations.push(Operation::GroupBy(GroupByBlock {
            fields: vec![path.clone()],
            computed: Vec::new(),
        }));
        operations.push(Operation::Select(crate::parser::SelectBlock {
            fields: vec![crate::parser::SelectField {
                alias: Some("n".to_string()),
                expression: Expression::FunctionCall {
                    name: "count".to_string(),
                    args: Vec::new(),
                },
            }],
        }));
        operations.push(Operation::Count);
        Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        })
    }

    /// Whole rows of one collection combined as sets are the rows that pass
    /// one filter: `a.where { x }.intersect(a.where { y })` is
    /// `a.where { x && y }`, `except` is `x && !y`, and `union` is `x || y`.
    /// One filter is read once and every way of reading less is open to it.
    ///
    /// `intersect` and `except` keep the order of the rows before them, as
    /// the filter does. `union` puts the other query's rows after, so it is
    /// rewritten only when what follows makes the order immaterial: a
    /// count, or a sort by `id`. `None` when the query is not of this kind.
    fn combined_as_one_filter(query: &OQLQuery) -> Option<OQLQuery> {
        fn all(conditions: Vec<Condition>) -> Option<Condition> {
            conditions
                .into_iter()
                .reduce(|left, right| Condition::And(Box::new(left), Box::new(right)))
        }
        let filters_of = |operations: &[Operation]| -> Option<Vec<Condition>> {
            operations
                .iter()
                .map(|operation| match operation {
                    Operation::Where(block) => Some(block.condition.clone()),
                    _ => None,
                })
                .collect()
        };
        let first = query
            .operations
            .iter()
            .position(|operation| matches!(operation, Operation::Combine { .. }))?;
        let combined = query.operations[first..]
            .iter()
            .take_while(|operation| matches!(operation, Operation::Combine { .. }))
            .count();
        let rest = &query.operations[first + combined..];
        let mut condition = all(filters_of(&query.operations[..first])?)?;
        for operation in &query.operations[first..first + combined] {
            let Operation::Combine { how, other } = operation else {
                return None;
            };
            let Expression::QueryExpression { query: theirs } = other else {
                return None;
            };
            if theirs.collection != query.collection {
                return None;
            }
            let other = all(filters_of(&theirs.operations)?)?;
            condition = match how.as_str() {
                "intersect" => Condition::And(Box::new(condition), Box::new(other)),
                "except" => Condition::And(
                    Box::new(condition),
                    Box::new(Condition::Not(Box::new(other))),
                ),
                "union" => {
                    let unordered = match rest.first() {
                        Some(Operation::Count) => rest.len() == 1,
                        Some(Operation::Sort(sort)) => sort.fields.iter().any(|field| {
                            matches!(&field.expression, Expression::FieldAccess(access) if access.path == ["id"])
                        }),
                        _ => false,
                    };
                    if !unordered {
                        return None;
                    }
                    Condition::Or(Box::new(condition), Box::new(other))
                }
                _ => return None,
            };
        }
        let mut operations = vec![Operation::Where(WhereBlock { condition })];
        operations.extend(rest.iter().cloned());
        Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        })
    }

    /// What reducing the values of a field means when written the other
    /// way round: `.salary.median()` is `median(.salary)`, and
    /// `.customer.distinct().count()` is a count of the distinct values of
    /// `customer`. The second form is the one every shortcut knows. `None` when the
    /// operations are not such a reduction.
    fn reduction_naming(field: &str, operations: &[Operation]) -> Option<Vec<Operation>> {
        let named = || FieldAccess { path: vec![field.to_string()] };
        let itself = |expression: &Expression| {
            matches!(expression, Expression::FieldAccess(access) if access.path.is_empty())
        };
        Some(vec![match operations {
            [Operation::Distinct, Operation::Count] => Operation::AggregateExpr {
                function: DISTINCT_COUNT.to_string(),
                input: Expression::FieldAccess(named()),
            },
            [Operation::AggregateExpr { function, input }]
                if itself(input) && Self::is_aggregate_name(function) =>
            {
                match function.as_str() {
                    "sum" => Operation::Sum(named()),
                    "avg" => Operation::Avg(named()),
                    "min" => Operation::Min(named()),
                    "max" => Operation::Max(named()),
                    _ => Operation::AggregateExpr {
                        function: function.clone(),
                        input: Expression::FieldAccess(named()),
                    },
                }
            }
            [Operation::AggregateExpr { function, input: Expression::ArrayLiteral(pair) }]
                if function == "percentile" && pair.len() == 2 && itself(&pair[0]) =>
            {
                Operation::AggregateExpr {
                    function: function.clone(),
                    input: Expression::ArrayLiteral(vec![
                        Expression::FieldAccess(named()),
                        pair[1].clone(),
                    ]),
                }
            }
            _ => return None,
        }])
    }

    /// `people.where { .. }.salary.median()` as `people.where { .. }.median(.salary)`:
    /// a step into one plain field, then a reduction of its values, is the
    /// aggregate of that field over the rows. `None` when the query does
    /// not end that way.
    fn reduction_named(&self, query: &OQLQuery) -> OQLResult<Option<OQLQuery>> {
        let Some(step) = query
            .operations
            .iter()
            .position(|operation| matches!(operation, Operation::Step(_)))
        else {
            return Ok(None);
        };
        let Operation::Step(FieldAccess { path }) = &query.operations[step] else {
            return Ok(None);
        };
        let [field] = path.as_slice() else {
            return Ok(None);
        };
        // The rows stepped from must still be rows of the collection.
        let whole = query.operations[..step].iter().all(|operation| {
            matches!(
                operation,
                Operation::Where(_) | Operation::Sort(_) | Operation::Limit(_) | Operation::Offset(_)
            )
        });
        let Some(named) = Self::reduction_naming(field, &query.operations[step + 1..]) else {
            return Ok(None);
        };
        // A query's result is named after its last operation, and
        // `.distinct().count()` is a `count`, so it is left as written.
        if matches!(query.operations.last(), Some(Operation::Count)) {
            return Ok(None);
        }
        if !whole || !self.holds_one_value(&query.collection, field)? {
            return Ok(None);
        }
        let mut operations = query.operations[..step].to_vec();
        operations.extend(named);
        Ok(Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        }))
    }

    /// Whether `field` of a row of `collection` holds one plain value, so
    /// that reducing "the values of the field" and reducing the rows by
    /// that field are the same thing. A list or an embedded object is not:
    /// a path through one has a value for each element.
    fn holds_one_value(&self, collection: &str, field: &str) -> OQLResult<bool> {
        let Some(schema) = self.schema_of(collection)? else {
            return Ok(false);
        };
        let mut declared = schema.fields.get(field);
        while let Some(FieldType::Optional(inner)) = declared {
            declared = Some(inner);
        }
        Ok(matches!(
            declared,
            Some(
                FieldType::String
                    | FieldType::Integer
                    | FieldType::Float
                    | FieldType::Boolean
                    | FieldType::DateTime
                    | FieldType::Reference(_)
            )
        ))
    }

    /// The rows a path reaches when the operations applied to them name a
    /// collection the path passes through on the way. `None` when they name
    /// none, which is nearly always.
    fn path_keeping_origin(
        &self,
        scope_document: &Document,
        path: &[String],
        operations: &[Operation],
    ) -> OQLResult<Option<Vec<Document>>> {
        // Almost no operations read anything as `name.field`, and only
        // those can name a collection on the way. Without one there is
        // nothing to keep and the rows on the way are not looked at.
        let place = (operations.as_ptr() as usize, operations.len());
        let known = STATEMENT.with(|scope| {
            scope
                .borrow()
                .names_rows
                .get(&place)
                .filter(|(remembered, _)| remembered.as_slice() == operations)
                .map(|(_, names)| *names)
        });
        let names = match known {
            Some(names) => names,
            None => {
                let names = serde_json::to_value(operations).map_or(true, |tree| Self::reads_by_name(&tree));
                if StatementGuard::active() {
                    STATEMENT.with(|scope| {
                        scope
                            .borrow_mut()
                            .names_rows
                            .insert(place, (operations.to_vec(), names))
                    });
                }
                names
            }
        };
        if !names {
            return Ok(None);
        }
        let mut rows = vec![scope_document.clone()];
        for (position, segment) in path[..path.len() - 1].iter().enumerate() {
            let mut next = Vec::new();
            for row in &rows {
                next.extend(self.path_source_rows(row, std::slice::from_ref(segment))?.0);
            }
            rows = next;
            let Some(collection) = rows.first().map(|row| row.schema.clone()) else {
                return Ok(None);
            };
            // The enclosing row's own collection means the enclosing row.
            if collection == scope_document.schema {
                continue;
            }
            let wanted = Self::anchored_paths(operations, &collection);
            if wanted.is_empty() {
                continue;
            }
            let mut reached = rows;
            let rest = &path[position + 1..];
            for (hop, segment) in rest.iter().enumerate() {
                reached = self.step_from_origin(
                    reached,
                    &FieldAccess { path: vec![segment.clone()] },
                    &collection,
                    (hop == 0).then_some(wanted.as_slice()),
                )?;
            }
            return Ok(Some(reached));
        }
        Ok(None)
    }

    /// The paths that `operations` read from a row of `collection` by naming
    /// the collection, as `tasks.state` does.
    fn anchored_paths(operations: &[Operation], collection: &str) -> Vec<Vec<String>> {
        // `collection.a.b` is a chain of accesses that bottoms out in the
        // collection's name.
        fn collect(node: &serde_json::Value, collection: &str, paths: &mut Vec<Vec<String>>) {
            let mut path = Vec::new();
            let mut current = node;
            while let Some(access) = current.get("ChainedAccess") {
                path.extend(access.get("field").and_then(|field| field.as_str()).map(str::to_string));
                current = access.get("base").unwrap_or(&serde_json::Value::Null);
            }
            if !path.is_empty()
                && current.get("Identifier").and_then(|name| name.as_str()) == Some(collection)
            {
                path.reverse();
                if !paths.contains(&path) {
                    paths.push(path);
                }
                return;
            }
            match node {
                serde_json::Value::Object(fields) => {
                    fields.values().for_each(|value| collect(value, collection, paths))
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|value| collect(value, collection, paths))
                }
                _ => {}
            }
        }
        let mut paths = Vec::new();
        if let Ok(tree) = serde_json::to_value(operations) {
            collect(&tree, collection, &mut paths);
        }
        paths
    }

    /// What the rows reached from `document` keep of the row they answer
    /// for. `wanted` are the paths read of a row of `collection`, which
    /// `document` is one of; without it, what an earlier step kept is
    /// passed on.
    ///
    /// A row that already answers for a row of the same collection keeps
    /// doing so: in `staff.boss.walk(.boss)`, `staff` is the row the query
    /// began at, not the boss the walk left from.
    fn origin_of(
        &self,
        document: &Document,
        collection: &str,
        wanted: Option<&[Vec<String>]>,
    ) -> OQLResult<Option<Value>> {
        let carried = document.fields.get(ORIGIN_FIELD);
        let same = matches!(
            carried,
            Some(Value::Object(origin))
                if matches!(origin.get(ORIGIN_NAME), Some(Value::String(name)) if name == collection)
        );
        let Some(paths) = wanted.filter(|_| !same) else {
            return Ok(carried.cloned());
        };
        let mut kept = crate::document::Fields::with_capacity_and_hasher(paths.len() + 1, Default::default());
        kept.insert(ORIGIN_NAME.to_string(), Value::String(collection.to_string().into()));
        for path in paths {
            kept.insert(
                path.join("."),
                self.get_field_value(document, &FieldAccess { path: path.clone() })?,
            );
        }
        Ok(Some(Value::Object(kept)))
    }

    /// A path step that lets the rows it reaches still answer for the row
    /// they came from. `wanted` are the paths to keep from each row of
    /// `collection`; without it, what an earlier step kept is passed on.
    fn step_from_origin(
        &self,
        documents: Vec<Document>,
        path: &FieldAccess,
        collection: &str,
        wanted: Option<&[Vec<String>]>,
    ) -> OQLResult<Vec<Document>> {
        let mut reached = Vec::new();
        for document in &documents {
            let origin = self.origin_of(document, collection, wanted)?;
            for mut row in self.path_source_rows(document, &path.path)?.0 {
                if let Some(origin) = &origin {
                    row.fields.insert(ORIGIN_FIELD.to_string(), origin.clone());
                }
                reached.push(row);
            }
        }
        Ok(reached)
    }

    /// The columns of `fields` for a fold, with the rows `filters` leave
    /// when there are filters. `None` when the store has no such columns or
    /// a filter is not one the columns can decide.
    fn fold_columns(
        &self,
        collection: &str,
        fields: &[String],
        filters: &[ScanPredicate],
    ) -> OQLResult<Option<(crate::storage::ColumnBatch, Option<Vec<u32>>)>> {
        // A count reads no field, but its filters still name the columns
        // that decide it.
        if fields.is_empty() && filters.is_empty()
            || !COLUMN_AGGREGATION.with(|enabled| enabled.get())
        {
            return Ok(None);
        }
        // The filters as parts that must all hold.
        let mut parts: Vec<(&String, &ComparisonOperator, &Value)> = Vec::new();
        let mut pending: Vec<&ScanPredicate> = filters.iter().collect();
        while let Some(next) = pending.pop() {
            match next {
                ScanPredicate::And(left, right) => {
                    pending.push(right);
                    pending.push(left);
                }
                ScanPredicate::Comparison { field, operator, value } => parts.push((field, operator, value)),
                ScanPredicate::Or(..) => return Ok(None),
            }
        }
        let mut names = fields.to_vec();
        for (field, _, _) in &parts {
            if DocumentSystemField::from_name(field).is_some() {
                return Ok(None);
            }
            if !names.contains(*field) {
                names.push((*field).clone());
            }
        }
        let Some(mut batches) = self.store.scan_columns(collection, &names)? else {
            return Ok(None);
        };
        let (Some(batch), true) = (batches.pop(), batches.is_empty()) else {
            return Ok(None);
        };
        if parts.is_empty() {
            return Ok(Some((batch, None)));
        }
        let mut chosen = Vec::new();
        let mut whole = true;
        for (field, operator, wanted) in parts {
            let at = names.iter().position(|name| name == field).unwrap_or(0);
            if !Self::narrow_by_column(batch.column(at), operator, wanted, batch.rows(), whole, &mut chosen) {
                return Ok(None);
            }
            whole = false;
        }
        Ok(Some((batch, Some(chosen))))
    }

    /// `collection.where { .a == 1 && .b != null }.count()` over the store's
    /// columns. Each part of the filter is a field against a constant, and
    /// each is one pass over one column that narrows the rows still in the
    /// running. `None` when the filter has any other part, or the store
    /// does not hold the fields as columns.
    ///
    /// The answer is what [`Self::count_of_held_rows`] gives; it is reached
    /// without reading a row.
    fn count_from_columns(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            return Ok(None);
        }
        let Some((Operation::Count, filters)) = query.operations.split_last() else {
            return Ok(None);
        };
        if filters.is_empty() {
            return Ok(None);
        }
        let mut pending: Vec<&Condition> = Vec::new();
        for operation in filters.iter().rev() {
            match operation {
                Operation::Where(block) => pending.push(&block.condition),
                _ => return Ok(None),
            }
        }
        // Each part: which field asked for, the comparison, the constant.
        let mut names: Vec<String> = Vec::new();
        let mut parts: Vec<(usize, &ComparisonOperator, Value)> = Vec::new();
        while let Some(next) = pending.pop() {
            match next {
                Condition::And(left, right) => {
                    pending.push(right);
                    pending.push(left);
                }
                Condition::Comparison {
                    left: Expression::FieldAccess(access),
                    operator,
                    right: Expression::Literal(literal),
                } => {
                    let [name] = access.path.as_slice() else {
                        return Ok(None);
                    };
                    if DocumentSystemField::from_name(name).is_some() {
                        return Ok(None);
                    }
                    let field = match names.iter().position(|known| known == name) {
                        Some(field) => field,
                        None => {
                            names.push(name.clone());
                            names.len() - 1
                        }
                    };
                    parts.push((field, operator, self.literal_to_value(literal)));
                }
                _ => return Ok(None),
            }
        }
        let Some(batches) = self.store.scan_columns(&query.collection, &names)? else {
            return Ok(None);
        };
        let mut count = 0usize;
        let mut chosen: Vec<u32> = Vec::new();
        for batch in &batches {
            let mut whole = true;
            for (field, operator, wanted) in &parts {
                if !Self::narrow_by_column(batch.column(*field), operator, wanted, batch.rows(), whole, &mut chosen)
                {
                    return Ok(None);
                }
                whole = false;
                if chosen.is_empty() {
                    break;
                }
            }
            count += chosen.len();
        }
        COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
        Ok(Some(self.apply_count_operation(Vec::new()).map(|mut rows| {
            rows[0]
                .fields
                .insert("count".to_string(), Value::Integer(count as i64));
            rows
        })?))
    }

    /// Keep in `chosen` the rows whose value in `column` is `operator`
    /// `wanted`: of all `rows` when `whole`, and of those already chosen
    /// otherwise. Decided exactly as a comparison of the row's field is.
    /// `false` when this cannot decide it, and the rows must be asked.
    fn narrow_by_column(
        column: crate::storage::Column<'_>,
        operator: &ComparisonOperator,
        wanted: &Value,
        rows: usize,
        whole: bool,
        chosen: &mut Vec<u32>,
    ) -> bool {
        use crate::storage::{Column, ColumnData};
        use crate::value_semantics::matches;
        // A row with no value there is null.
        let without = matches(&Value::Null, operator, wanted);
        // Against null, any value answers alike, whatever its kind.
        let against_null = wanted.is_null().then(|| matches(&Value::Boolean(true), operator, wanted));
        let mut keep = |passes: &dyn Fn(usize) -> bool| {
            let judge = |row: usize| match column.has_value(row) {
                false => without,
                true => against_null.unwrap_or_else(|| passes(row)),
            };
            if whole {
                chosen.clear();
                chosen.extend((0..rows as u32).filter(|row| judge(*row as usize)));
            } else {
                chosen.retain(|row| judge(*row as usize));
            }
        };
        match column.data() {
            ColumnData::Integers(values) => match wanted {
                // The commonest case gets a loop with nothing in it but
                // the comparison.
                Value::Integer(wanted) => {
                    let wanted = *wanted;
                    match operator {
                        ComparisonOperator::Equal => keep(&|row| values[row] == wanted),
                        ComparisonOperator::NotEqual => keep(&|row| values[row] != wanted),
                        ComparisonOperator::LessThan => keep(&|row| values[row] < wanted),
                        ComparisonOperator::LessEqual => keep(&|row| values[row] <= wanted),
                        ComparisonOperator::GreaterThan => keep(&|row| values[row] > wanted),
                        ComparisonOperator::GreaterEqual => keep(&|row| values[row] >= wanted),
                        _ => keep(&|row| matches(&Value::Integer(values[row]), operator, &Value::Integer(wanted))),
                    }
                }
                _ => keep(&|row| matches(&Value::Integer(values[row]), operator, wanted)),
            },
            ColumnData::Floats(values) => keep(&|row| matches(&Value::Float(values[row]), operator, wanted)),
            ColumnData::Booleans(values) => {
                keep(&|row| matches(&Value::Boolean(values[row] != 0), operator, wanted))
            }
            ColumnData::DateTimes(values) => {
                keep(&|row| matches(&Value::DateTime(values[row]), operator, wanted))
            }
            ColumnData::Strings { offsets, bytes } => match wanted {
                Value::String(text) if text_matches("", operator, text).is_some() => keep(&|row| {
                    text_matches(Column::text(offsets, bytes, row), operator, text).unwrap_or(false)
                }),
                _ => keep(&|row| {
                    matches(&Value::String(Column::text(offsets, bytes, row).to_string().into()), operator, wanted)
                }),
            },
            // Which row a reference leads to is not in the column; only
            // whether there is one.
            ColumnData::References(_) => {
                if against_null.is_none() {
                    return false;
                }
                keep(&|_| false)
            }
            // Given only to a search, never to a filter.
            ColumnData::Vectors { .. } => return false,
        }
        true
    }

    /// `collection.where { .. }.count()` whose filter asks whether, or how
    /// many, related rows there are: `.orders.where { .. }.exists()`,
    /// `!.tickets.exists()`, `.reviews.count() > 2`, alone or with tests of
    /// the row's own fields against constants, joined by `&&`, `||` and `!`.
    /// Each related question is answered for every row at once by a tally
    /// of the related rows, each field test from the field's column, and the
    /// rows are counted by their references, none being read. `None` for any
    /// other query.
    fn count_by_tallies(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) || !StatementGuard::active() {
            return Ok(None);
        }
        let Some((Operation::Count, filters)) = query.operations.split_last() else {
            return Ok(None);
        };
        let collection = &query.collection;
        let declared = self.schema_of(collection)?;
        let mut parts = RelatedParts::default();
        let mut tests = Vec::with_capacity(filters.len());
        for operation in filters {
            let Operation::Where(block) = operation else {
                return Ok(None);
            };
            let Some(test) = self.related_test(&block.condition, declared.as_deref(), &mut parts) else {
                return Ok(None);
            };
            tests.push(test);
        }
        if parts.questions.is_empty() {
            return Ok(None);
        }
        let mut sources = Vec::with_capacity(parts.questions.len());
        for question in &parts.questions {
            let ReverseRelationship::Declared { source, .. } =
                self.reverse_relationship(collection, question.relationship)?
            else {
                return Ok(None);
            };
            // The filters a tally of a count may have, as in `related_count`.
            if !question.filters.iter().all(|operation| {
                matches!(operation, Operation::Where(block)
                    if Self::is_pipeline_safe_condition(&block.condition, None)
                        || !Self::operation_names(operation, collection))
            }) {
                return Ok(None);
            }
            sources.push(source);
        }
        // The columns come before the tallies, which would be wasted if the
        // columns turned out not to be had.
        let mut columns = None;
        if !parts.fields.is_empty() {
            let Some(mut batches) = self.store.scan_columns(collection, &parts.fields)? else {
                return Ok(None);
            };
            match (batches.pop(), batches.is_empty()) {
                (Some(batch), true) => columns = Some(batch),
                _ => return Ok(None),
            }
        }
        let Some((stamp, rows)) = self.store.collection_object_refs(collection)? else {
            return Ok(None);
        };
        // Row `n` of the columns has to be row `n` of the references.
        if columns.as_ref().is_some_and(|batch| batch.stamp() != stamp || batch.rows() != rows.len()) {
            return Ok(None);
        }
        // Each field test's answer for every row, a bit for each.
        let words = rows.len().div_ceil(64);
        let mut holds = Vec::with_capacity(parts.comparisons.len());
        if let Some(batch) = &columns {
            let mut chosen = Vec::new();
            for (field, operator, wanted) in &parts.comparisons {
                if !Self::narrow_by_column(batch.column(*field), operator, wanted, rows.len(), true, &mut chosen) {
                    return Ok(None);
                }
                let mut held = vec![0u64; words];
                for row in &chosen {
                    held[*row as usize / 64] |= 1 << (row % 64);
                }
                holds.push(held);
            }
        }
        // The rows the fields alone decide: those that pass whatever is
        // related to them, and those that cannot.
        let (mut passing, mut failing) = (vec![u64::MAX; words], vec![0u64; words]);
        for test in &tests {
            let (yes, no) = test.decided(&parts.leaves, &holds, words);
            passing.iter_mut().zip(yes).for_each(|(all, one)| *all &= one);
            failing.iter_mut().zip(no).for_each(|(any, one)| *any |= one);
        }
        // The last word's bits past the last row stand for no row.
        let real = |word: usize| match rows.len() - word * 64 {
            left if left < 64 => (1u64 << left) - 1,
            _ => u64::MAX,
        };
        let asking: usize = (0..words)
            .map(|word| (!(passing[word] | failing[word]) & real(word)).count_ones() as usize)
            .sum();
        // A tally is a pass over the referring rows, worth it only when as
        // many rows need it as would make it so in `related_count`.
        let mut tallies = Vec::with_capacity(parts.questions.len());
        for (question, source) in parts.questions.iter().zip(&sources) {
            let Some(referring) = self.store.collection_len(source)? else {
                return Ok(None);
            };
            if asking <= (referring / 16).max(ROWS_BEFORE_TALLY) {
                return Ok(None);
            }
            let Some(tally) =
                self.tally_related(collection, question.relationship, question.filters, &Operation::Count)?
            else {
                return Ok(None);
            };
            tallies.push(tally);
        }
        let mut count: i64 = (0..words)
            .map(|word| i64::from((passing[word] & real(word)).count_ones()))
            .sum();
        let mut answers = Vec::with_capacity(parts.leaves.len());
        for (row, object_ref) in rows.iter().enumerate() {
            let (word, bit) = (row / 64, 1u64 << (row % 64));
            if (passing[word] | failing[word]) & bit != 0 {
                continue;
            }
            answers.clear();
            for leaf in &parts.leaves {
                answers.push(match leaf {
                    RelatedLeaf::Comparison(comparison) => holds[*comparison][word] & bit != 0,
                    RelatedLeaf::Question(question) => {
                        let asked = &parts.questions[*question];
                        let related = tallies[*question].get(object_ref).cloned().unwrap_or(Value::Integer(0));
                        let related = match asked.exists {
                            true => Value::Boolean(matches!(related, Value::Integer(count) if count > 0)),
                            false => related,
                        };
                        self.compare_values(&related, asked.operator, &asked.wanted)?
                    }
                });
            }
            if tests.iter().all(|test| test.passes(&answers)) {
                count += 1;
            }
        }
        RELATED_COUNTS_RUN.with(|runs| runs.set(runs.get() + 1));
        let mut result = self.apply_count_operation(Vec::new())?;
        result[0].fields.insert("count".to_string(), Value::Integer(count));
        Ok(Some(result))
    }

    /// `condition` as tests joined by `&&`, `||` and `!`, each a question
    /// about related rows or a comparison of a declared field with a
    /// constant, which are added to `parts`. `None` when it asks anything
    /// else.
    fn related_test<'a>(
        &self,
        condition: &'a Condition,
        declared: Option<&Schema>,
        parts: &mut RelatedParts<'a>,
    ) -> Option<RelatedTest> {
        Some(match condition {
            Condition::And(left, right) => RelatedTest::And(
                Box::new(self.related_test(left, declared, parts)?),
                Box::new(self.related_test(right, declared, parts)?),
            ),
            Condition::Or(left, right) => RelatedTest::Or(
                Box::new(self.related_test(left, declared, parts)?),
                Box::new(self.related_test(right, declared, parts)?),
            ),
            Condition::Not(inner) => {
                RelatedTest::Not(Box::new(self.related_test(inner, declared, parts)?))
            }
            Condition::Comparison {
                left: Expression::CollectionExpression { source, operations },
                operator,
                right: Expression::Literal(literal),
            } => {
                let Expression::FieldAccess(access) = source.as_ref() else {
                    return None;
                };
                let [relationship] = access.path.as_slice() else {
                    return None;
                };
                let (last, filters) = operations.split_last()?;
                let exists = match last {
                    Operation::Exists => true,
                    Operation::Count => false,
                    _ => return None,
                };
                if DocumentSystemField::from_name(relationship).is_some() {
                    return None;
                }
                parts.leaves.push(RelatedLeaf::Question(parts.questions.len()));
                parts.questions.push(RelatedQuestion {
                    relationship,
                    filters,
                    exists,
                    operator,
                    wanted: self.literal_to_value(literal),
                });
                RelatedTest::Leaf(parts.leaves.len() - 1)
            }
            Condition::Comparison {
                left: Expression::FieldAccess(access),
                operator,
                right: Expression::Literal(literal),
            } => {
                let [name] = access.path.as_slice() else {
                    return None;
                };
                if !declared?.fields.contains_key(name) || DocumentSystemField::from_name(name).is_some() {
                    return None;
                }
                let field = match parts.fields.iter().position(|known| known == name) {
                    Some(field) => field,
                    None => {
                        parts.fields.push(name.clone());
                        parts.fields.len() - 1
                    }
                };
                parts.leaves.push(RelatedLeaf::Comparison(parts.comparisons.len()));
                parts.comparisons.push((field, operator, self.literal_to_value(literal)));
                RelatedTest::Leaf(parts.leaves.len() - 1)
            }
            _ => return None,
        })
    }

    /// `collection.where { .. }.count()` over rows the store holds decoded:
    /// each is judged where it is and none is copied. `None` for any other
    /// query, or when the store does not hold every row.
    fn count_of_held_rows(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        let Some((Operation::Count, filters)) = query.operations.split_last() else {
            return Ok(None);
        };
        if filters.is_empty() || !filters.iter().all(|operation| matches!(operation, Operation::Where(_))) {
            return Ok(None);
        }
        Ok(self
            .rows_by_reference(query)?
            .filter(|(_, done)| *done == query.operations.len())
            .map(|(rows, _)| rows))
    }

    /// Run a query's leading filters, and the operation after them when it
    /// is a count, a path step or a sort with a limit, against the stored
    /// rows themselves. Only rows that survive are copied, and for a count
    /// none are. Returns the rows and how many operations they account for.
    fn rows_by_reference(&self, query: &OQLQuery) -> OQLResult<Option<(Vec<Document>, usize)>> {
        let operations = &query.operations;
        let conditions: Vec<&Condition> = operations
            .iter()
            .map_while(|operation| match operation {
                Operation::Where(block) => Some(&block.condition),
                _ => None,
            })
            .collect();
        let filters = conditions.len();
        let next = operations.get(filters);
        // A sort whose result is cut to a few rows: with or without an
        // offset before the limit.
        let cut = match (next, operations.get(filters + 1), operations.get(filters + 2)) {
            (Some(Operation::Sort(sort)), Some(Operation::Limit(limit)), _) => {
                Some((sort, 0usize, *limit as usize, 2))
            }
            (Some(Operation::Sort(sort)), Some(Operation::Offset(offset)), Some(Operation::Limit(limit))) => {
                Some((sort, *offset as usize, *limit as usize, 3))
            }
            _ => None,
        };
        if filters == 0 && cut.is_none() && !matches!(next, Some(Operation::Step(_) | Operation::Sort(_))) {
            return Ok(None);
        }
        // A row that is kept is copied, down to the fields the query reads
        // when it names them all.
        let wanted = self.fields_read_by(query);
        // Where the fields are is found once for rows of one shape, so that
        // copying a row looks up no name.
        let projection = std::cell::RefCell::new(None);
        let keep = |row: &Document| match &wanted {
            Some(names) => row.with_projected_fields(
                row.fields.projected(names, &mut projection.borrow_mut()),
            ),
            None => row.clone(),
        };
        // The filters are the same for every row, so what can be settled
        // about them is settled once: the parts joined by `&&`, and for a
        // field against a constant, the field's name and the constant.
        let mut parts: Vec<&Condition> = Vec::new();
        for condition in &conditions {
            let mut pending = vec![*condition];
            while let Some(next) = pending.pop() {
                match next {
                    Condition::And(left, right) => {
                        pending.push(right);
                        pending.push(left);
                    }
                    other => parts.push(other),
                }
            }
        }
        // A field the schema declares, when a row does not hold it, is null.
        let declared = self.schema_of(&query.collection)?;
        let prepared = parts
            .into_iter()
            .map(|part| {
                let plain = match part {
                    Condition::Comparison {
                        left: Expression::FieldAccess(access),
                        operator,
                        right: Expression::Literal(literal),
                    } => match access.path.as_slice() {
                        [name] if DocumentSystemField::from_name(name).is_none() => Some((
                            crate::fields::FieldReader::new(name),
                            operator,
                            self.literal_to_value(literal),
                        )),
                        _ => None,
                    },
                    _ => None,
                };
                // `.list.where { .. }.count() >= n`, turned into a closure
                // over the row's own fields.
                let compiling = plain.is_none()
                    && COMPILED_FILTERS.with(std::cell::Cell::get)
                    && !CallFrame::any_active();
                // Or a condition that follows references, of the row itself.
                let followed = match compiling {
                    true => crate::compiled::row_test(part, &query.collection, false, self),
                    false => None,
                };
                let compiled = match compiling && followed.is_none() {
                    true => crate::compiled::list_count_test(
                        part,
                        &crate::compiled::Scope {
                            literal: &|literal| self.literal_to_value(literal),
                            names_row: &|operation| {
                                Self::operation_names(operation, &query.collection)
                            },
                        },
                    ),
                    false => None,
                };
                (part, plain, compiled, followed)
            })
            .collect::<Vec<_>>();
        // The parts already decided for the rows in hand, by their columns.
        let decided = std::cell::RefCell::new(vec![false; prepared.len()]);
        let passes = |row: &Document| -> OQLResult<bool> {
            let decided = decided.borrow();
            for ((condition, plain, compiled, followed), _) in
                prepared.iter().zip(decided.iter()).filter(|(_, done)| !**done)
            {
                // The same answers as `evaluate_condition` gives for a
                // field compared where it lies.
                let settled = plain.as_ref().and_then(|(reader, operator, wanted)| {
                    let stored = match reader.read(&row.fields) {
                        Some(stored) => stored,
                        None if declared
                            .as_ref()
                            .is_some_and(|schema| schema.fields.contains_key(reader.name())) =>
                        {
                            &Value::Null
                        }
                        None => return None,
                    };
                    match (stored, wanted) {
                        (Value::String(text), Value::String(wanted)) => {
                            text_matches(text, operator, wanted)
                        }
                        (
                            stored @ (Value::String(_)
                            | Value::Integer(_)
                            | Value::Float(_)
                            | Value::Boolean(_)
                            | Value::DateTime(_)
                            | Value::Null),
                            wanted,
                        ) => Some(crate::value_semantics::matches(stored, operator, wanted)),
                        (stored @ Value::Reference(_), Value::Null) => {
                            Some(crate::value_semantics::matches(stored, operator, wanted))
                        }
                        _ => None,
                    }
                });
                let settled = settled.or_else(|| {
                    let passed = match (compiled, followed) {
                        (Some(test), _) => test(&row.fields)?,
                        (None, Some(test)) => test(row, None)?,
                        (None, None) => return None,
                    };
                    COMPILED_ROWS.with(|rows| rows.set(rows.get() + 1));
                    Some(passed)
                });
                let passed = match settled {
                    Some(passed) => passed,
                    None => self.evaluate_condition(row, condition)?,
                };
                if !passed {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        // The first rows of a sort through a reference are found without
        // reading the collection.
        if let Some((sort, offset, limit, taken)) = cut {
            if let Some(total) = self.store.collection_len(&query.collection)? {
                if let Some(first) = self.first_through_reference(
                    &query.collection,
                    sort,
                    offset.saturating_add(limit),
                    total,
                    &passes,
                )? {
                    let kept = first.iter().skip(offset).map(|row| keep(row)).collect();
                    return Ok(Some((kept, filters + taken)));
                }
            }
        }
        // The parts of the filter that are a field against a constant are
        // decided from the fields' columns, a pass over each, and only the
        // rows they leave are read for anything else.
        let names: Vec<String> = {
            let mut names: Vec<String> = Vec::new();
            for (_, plain, _, _) in &prepared {
                if let Some((reader, _, _)) = plain {
                    if !names.iter().any(|known| known == reader.name()) {
                        names.push(reader.name().to_string());
                    }
                }
            }
            names
        };
        // With no such part, a sort that is cut short still wants the rows
        // listed as its columns are, so that it can sort by them.
        let asked: Vec<String> = match (names.is_empty(), cut) {
            (true, Some((sort, ..))) => Self::plain_sort_fields(sort).unwrap_or_default(),
            _ => names.clone(),
        };
        // The collection's rows as the columns list them; which of them
        // are still in the running; and what the columns were stamped.
        let mut listed: Option<(Option<Arc<Vec<Arc<Document>>>>, u64)> = None;
        let mut origin: Option<Vec<u32>> = None;
        // The columns themselves, when they came without the rows: a sort
        // that is cut short goes by them, and the store may not have kept
        // them to be asked for again.
        let mut alone: Option<crate::storage::ColumnBatch> = None;
        if !asked.is_empty() && COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            // With the rows when the store holds them all; the columns
            // alone when it does not, and then only the rows the columns
            // leave are fetched.
            // A sort cut to a few rows with no filter has no other way
            // than reading every row, so it takes columns the store makes
            // for it alone. A filter may have an index to go by.
            let alone_for_a_cut = names.is_empty() && cut.is_some();
            let columns = match self.store.scan_rows_and_columns(&query.collection, &asked)? {
                Some((rows, batch)) => Some((Some(rows), batch)),
                None => match alone_for_a_cut {
                    true => self.store.scan_columns_for_once(&query.collection, &asked)?,
                    false => self.store.scan_columns(&query.collection, &asked)?,
                }
                .filter(|batches| batches.len() == 1)
                .and_then(|mut batches| batches.pop())
                .map(|batch| (None, batch)),
            };
            if let Some((rows, batch)) = columns {
                let mut chosen: Vec<u32> = Vec::new();
                let mut whole = true;
                for (part, (_, plain, _, _)) in prepared.iter().enumerate() {
                    let Some((reader, operator, wanted)) = plain else {
                        continue;
                    };
                    let Some(field) = names.iter().position(|known| known == reader.name()) else {
                        continue;
                    };
                    if Self::narrow_by_column(batch.column(field), operator, wanted, batch.rows(), whole, &mut chosen)
                    {
                        decided.borrow_mut()[part] = true;
                        whole = false;
                    }
                }
                COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
                if !whole {
                    origin = Some(chosen);
                }
                listed = Some((rows, batch.stamp()));
                if matches!(listed, Some((None, _))) && names.is_empty() {
                    alone = Some(batch);
                }
            }
        }
        // A sort cut to a few rows, with no filter, over a collection the
        // store does not hold whole: only the rows that can be among those
        // kept are read.
        if let (Some((None, stamp)), None, Some((sort, offset, limit, taken)), true) =
            (&listed, &origin, cut, conditions.is_empty())
        {
            let wanted_rows = offset.saturating_add(limit);
            if let Some(candidates) =
                self.cut_sort_by_columns(&query.collection, sort, *stamp, wanted_rows, alone.as_ref())?
            {
                self.check_sort_functions(sort)?;
                let lent: Vec<&Arc<Document>> = candidates.iter().collect();
                let kept = self
                    .sorted_positions_of_stored(&lent, sort, Some(wanted_rows))
                    .into_iter()
                    .skip(offset)
                    .map(|position| keep(lent[position]))
                    .collect();
                return Ok(Some((kept, filters + taken)));
            }
        }
        // The rows to go on with: those the columns left, or every row.
        let narrowed: Vec<Arc<Document>>;
        let stored: &[Arc<Document>] = match (&listed, &origin) {
            (Some((Some(rows), _)), Some(origin)) => {
                narrowed = origin.iter().map(|row| rows[*row as usize].clone()).collect();
                &narrowed
            }
            (Some((Some(rows), _)), None) => rows.as_slice(),
            // The store does not hold every row. The rows the columns left
            // are fetched; if the columns are no longer the collection's,
            // another way answers, with the whole filter.
            (Some((None, stamp)), Some(origin)) => {
                match self.store.rows_of_columns(&query.collection, *stamp, origin)? {
                    Some(rows) => {
                        narrowed = rows;
                        &narrowed
                    }
                    None => return Ok(None),
                }
            }
            (Some((None, _)), None) | (None, _) => {
                // Every row is wanted, and listed afresh: where each is in
                // the columns is then not known.
                listed = None;
                match self.store.scan_documents_shared(&query.collection)? {
                    Some(rows) => {
                        narrowed = rows;
                        &narrowed
                    }
                    // The store does not hold every row. A count needs
                    // none of them kept: they are read a bounded number at
                    // a time and counted as they pass.
                    // A sort by id alone that is cut to a few rows: the
                    // rows come in order of id, so they are read a bounded
                    // number at a time and the reading stops once enough
                    // have passed the filter. Without this every row would
                    // be read and judged, however early the first few pass.
                    None if cut.is_some_and(|(sort, ..)| {
                        matches!(
                            sort.fields.as_slice(),
                            [key] if matches!(key.direction, crate::parser::SortDirection::Asc)
                                && matches!(&key.expression, Expression::FieldAccess(field) if field.path == ["id"])
                        )
                    }) =>
                    {
                        let (_, offset, limit, taken) = cut.expect("checked just above");
                        let wanted_rows = offset.saturating_add(limit);
                        let mut kept = Vec::new();
                        let mut passed = 0usize;
                        let shown = self.store.scan_documents_in_chunks(&query.collection, wanted.as_deref(), &mut |rows| {
                            for row in rows {
                                if passed >= wanted_rows {
                                    return Ok(false);
                                }
                                if passes(row)? {
                                    if passed >= offset {
                                        kept.push(keep(row));
                                    }
                                    passed += 1;
                                }
                            }
                            Ok(passed < wanted_rows)
                        })?;
                        if shown.is_none() {
                            return Ok(None);
                        }
                        return Ok(Some((kept, filters + taken)));
                    }
                    None if matches!((next, operations.get(filters + 1)), (Some(Operation::Count), None)) => {
                        let mut count = 0usize;
                        let shown = self.store.scan_documents_in_chunks(&query.collection, wanted.as_deref(), &mut |rows| {
                            for row in rows {
                                count += usize::from(passes(row)?);
                            }
                            Ok(true)
                        })?;
                        if shown != Some(true) {
                            return Ok(None);
                        }
                        return Ok(Some((
                            self.apply_count_operation(Vec::new()).map(|mut rows| {
                                rows[0]
                                    .fields
                                    .insert("count".to_string(), Value::Integer(count as i64));
                                rows
                            })?,
                            operations.len(),
                        )));
                    }
                    None => return Ok(None),
                }
            }
        };
        match (next, operations.get(filters + 1)) {
            (Some(Operation::Count), None) => {
                let mut count = 0usize;
                for row in stored.iter() {
                    count += usize::from(passes(row)?);
                }
                Ok(Some((
                    self.apply_count_operation(Vec::new()).map(|mut rows| {
                        rows[0]
                            .fields
                            .insert("count".to_string(), Value::Integer(count as i64));
                        rows
                    })?,
                    operations.len(),
                )))
            }
            (Some(Operation::Step(path)), _) if Self::step_keeping_origin(query).is_none() => {
                // What follows the step says which fields of the rows it
                // reaches are read.
                let read = self.fields_read_by_operations(&query.collection, &operations[filters + 1..]);
                let mut reached = Vec::new();
                for row in stored.iter() {
                    if passes(row)? {
                        reached.extend(
                            self.path_source_rows_reading(row, &path.path, read.as_deref())?.0,
                        );
                    }
                }
                Ok(Some((reached, filters + 1)))
            }
            // A costly filter ahead of a sort on plain fields and a limit:
            // putting the rows in order first means the filter runs only
            // until enough rows have passed it.
            (Some(Operation::Sort(sort)), Some(Operation::Limit(limit)))
                if sort.fields.iter().all(|field| {
                    matches!(&field.expression, Expression::FieldAccess(access) if access.path.len() == 1)
                }) && conditions.iter().any(|condition| Self::condition_is_nested(condition)) =>
            {
                // The keys are read where the rows hold them; a copy of
                // every row's keys costs more than the sort does.
                let lent: Vec<&Arc<Document>> = stored.iter().collect();
                let mut kept = Vec::new();
                for position in self.sorted_positions_of_stored(&lent, sort, None) {
                    if kept.len() as u64 >= *limit {
                        break;
                    }
                    if passes(&stored[position])? {
                        kept.push(keep(&stored[position]));
                    }
                }
                Ok(Some((kept, filters + 2)))
            }
            // A sort of every row: the rows are put in order by keys read
            // where the rows hold them, and each is copied once, in its
            // place. Copying every row's keys first costs more than the
            // sort does, in time and in memory.
            (Some(Operation::Sort(sort)), _) if cut.is_none() => {
                self.check_sort_functions(sort)?;
                let mut passing = Vec::new();
                for row in stored.iter() {
                    if passes(row)? {
                        passing.push(row);
                    }
                }
                let kept = self
                    .sorted_positions_of_stored(&passing, sort, None)
                    .into_iter()
                    .map(|position| keep(passing[position]))
                    .collect();
                Ok(Some((kept, filters + 1)))
            }
            // Any other sort that is cut short: the rows are put in order
            // by their keys alone, and only those kept are copied.
            _ if cut.is_some() => {
                let (sort, offset, limit, taken) = cut.expect("checked just above");
                let wanted_rows = offset.saturating_add(limit);
                let mut passing = Vec::new();
                // Where each passing row is among the rows as listed.
                let mut places: Vec<u32> = Vec::new();
                for (at, row) in stored.iter().enumerate() {
                    if passes(row)? {
                        passing.push(row);
                        places.push(origin.as_ref().map_or(at as u32, |origin| origin[at]));
                    }
                }
                // By the sort fields' columns when they can be had for
                // these same rows; by the rows otherwise.
                let by_columns = match &listed {
                    Some((_, stamp)) => self.sorted_positions_by_columns(
                        &query.collection,
                        sort,
                        *stamp,
                        &passing,
                        &places,
                        Some(wanted_rows),
                    )?,
                    None => None,
                };
                let order = match by_columns {
                    Some(order) => order,
                    None => self.sorted_positions_of_stored(&passing, sort, Some(wanted_rows)),
                };
                let kept = order
                    .into_iter()
                    .skip(offset)
                    .map(|position| keep(passing[position]))
                    .collect();
                Ok(Some((kept, filters + taken)))
            }
            _ => {
                let mut kept = Vec::new();
                for row in stored.iter() {
                    if passes(row)? {
                        kept.push(keep(row));
                    }
                }
                Ok(Some((kept, filters)))
            }
        }
    }

    /// Whether a condition runs a query or walks a collection for each row
    /// it is asked about, which makes it the costly part of a query.
    fn condition_is_nested(condition: &Condition) -> bool {
        match condition {
            Condition::Comparison { left, right, .. } => {
                Self::expression_is_nested(left) || Self::expression_is_nested(right)
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::condition_is_nested(left) || Self::condition_is_nested(right)
            }
            Condition::Not(inner) => Self::condition_is_nested(inner),
        }
    }

    /// [`Self::condition_is_nested`] for an expression.
    fn expression_is_nested(expression: &Expression) -> bool {
        match expression {
            Expression::QueryExpression { .. } | Expression::CollectionExpression { .. } => true,
            Expression::FunctionCall { args, .. } => args.iter().any(Self::expression_is_nested),
            Expression::IfThenElse { condition, then_expr, else_expr } => {
                Self::condition_is_nested(condition)
                    || Self::expression_is_nested(then_expr)
                    || Self::expression_is_nested(else_expr)
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => {
                Self::expression_is_nested(left) || Self::expression_is_nested(right)
            }
            Expression::LogicalNot(inner) => Self::expression_is_nested(inner),
            Expression::ConditionExpr(condition) => Self::condition_is_nested(condition),
            Expression::ArrayLiteral(items) | Expression::Block(items) => {
                items.iter().any(Self::expression_is_nested)
            }
            Expression::ObjectLiteral(fields) => fields
                .iter()
                .any(|field| Self::expression_is_nested(&field.value)),
            _ => false,
        }
    }

    /// Operations no shortcut understands: they are applied to rows in
    /// hand, in the order written.
    fn runs_plainly(operation: &Operation) -> bool {
        match operation {
            Operation::Combine { .. }
            | Operation::Walk { .. }
            | Operation::PartitionBy(_)
            | Operation::Capture { .. } => true,
            // A function written in OQL, anywhere in the chain.
            Operation::AggregateExpr { function, .. } => !Self::is_aggregate_name(function),
            Operation::Select(block) => block
                .fields
                .iter()
                .any(|field| Self::expression_uses_position(&field.expression)),
            _ => false,
        }
    }

    /// How many nested queries this thread has actually executed, as
    /// opposed to answered from an identical one earlier in the same
    /// statement. Intended for tests and benchmarks.
    pub fn nested_queries_run() -> u64 {
        NESTED_QUERIES_RUN.with(std::cell::Cell::get)
    }

    /// A collection's schema, read once per statement.
    fn schema_of(&self, name: &str) -> OQLResult<Option<Arc<Schema>>> {
        if !StatementGuard::active() {
            return Ok(self.store.get_schema_shared(name)?);
        }
        if let Some(known) = STATEMENT.with(|scope| scope.borrow().schemas.get(name).cloned()) {
            return Ok(known);
        }
        let schema = self.store.get_schema_shared(name)?;
        STATEMENT.with(|scope| {
            scope
                .borrow_mut()
                .schemas
                .insert(name.to_string(), schema.clone())
        });
        Ok(schema)
    }

    /// The names of every collection with a schema, read once per statement.
    fn schema_names(&self) -> OQLResult<Arc<Vec<String>>> {
        if !StatementGuard::active() {
            return Ok(Arc::new(self.store.list_schemas()?));
        }
        if let Some(known) = STATEMENT.with(|scope| scope.borrow().schema_names.clone()) {
            return Ok(known);
        }
        let names = Arc::new(self.store.list_schemas()?);
        STATEMENT.with(|scope| scope.borrow_mut().schema_names = Some(names.clone()));
        Ok(names)
    }

    /// `query.explain()`: one row saying how the query would run, without
    /// running it.
    fn explain_query(&self, query: &OQLQuery) -> OQLResult<Vec<Document>> {
        // A capture or a walk makes rows as it goes, and how many is the
        // thing to know. Asked only of a query that writes nothing, since
        // it is run to count them.
        let makes_rows = query
            .operations
            .iter()
            .any(|operation| matches!(operation, Operation::Capture { .. } | Operation::Walk { .. }));
        let writes = query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::Update(_)
                    | Operation::Delete
                    | Operation::FunctionDef(_)
            )
        });
        if makes_rows && !writes {
            return self.explain_steps(query);
        }
        self.validate_declared_paths(query)?;
        let plan = self.try_plan_ordered_read(query)?.map(|(plan, _)| plan);
        let mut fields = crate::document::Fields::default();
        match &plan {
            Some(plan) => {
                fields.insert(
                    "path".to_string(),
                    Value::String("physical pipeline".into()),
                );
                fields.insert(
                    "uses_index".to_string(),
                    Value::Boolean(Self::contains_native_index_scan(&plan.root)),
                );
                fields.insert("plan".to_string(), Value::String(plan.root.explain().into()));
            }
            None => {
                fields.insert(
                    "path".to_string(),
                    Value::String("general executor".into()),
                );
                // The general executor still reads its rows through an
                // index when its leading filters allow one.
                let ranged = self.pattern_ranges(query)?;
                let sourced = ranged.as_ref().unwrap_or(query);
                let schema = self.schema_of(&sourced.collection)?;
                let reordered = Self::storage_filter_first(sourced, schema.as_deref());
                let sourced = reordered.as_ref().unwrap_or(sourced);
                let by_id = Self::reads_by_id(sourced);
                let index_plan = self
                    .pipeline_prefix(sourced)?
                    .filter(|(plan, _)| !by_id && Self::contains_native_index_scan(&plan.root));
                fields.insert(
                    "uses_index".to_string(),
                    Value::Boolean(by_id || index_plan.is_some()),
                );
                fields.insert(
                    "plan".to_string(),
                    Value::String(match index_plan {
                        None if by_id => format!(
                            "read one row of {} by its id, then apply {} operation(s) in order: {}",
                            query.collection,
                            query.operations.len(),
                            Self::steps_in_words(&query.operations)
                        ).into(),
                        Some((plan, applied)) => format!(
                            "read {} through an index for its first {} filter(s), then apply the \
                             remaining operations in order\n{}",
                            query.collection,
                            applied,
                            plan.root.explain()
                        ).into(),
                        None => format!(
                            "scan {} and apply {} operation(s) in order: {}",
                            query.collection,
                            query.operations.len(),
                            Self::steps_in_words(&query.operations)
                        ).into(),
                    }),
                );
            }
        }
        if !writes && query.operations.iter().any(|op| matches!(op,
            Operation::Where(block) if Self::has_walk_membership(&block.condition)
        )) {
            let before = STATEMENT.with(|s| s.borrow().walk_counts);
            self.execute_general_query(query)?;
            let after = STATEMENT.with(|s| s.borrow().walk_counts);
            fields.insert("walk_evaluations".into(), Value::Integer(after.0 - before.0));
            fields.insert("walk_cache_hits".into(), Value::Integer(after.1 - before.1));
        }
        Ok(vec![Document::with_id(
            "explain".to_string(),
            "explain".to_string(),
            fields,
        )])
    }

    /// `explain()` on a query with a capture or a walk: how its first rows
    /// are read, and then every step from there on with the rows that went
    /// into it and the rows that came out; for a walk, how many rows each
    /// depth reached.
    ///
    /// How many rows a capture or a walk makes is what decides what such a
    /// query costs, and it cannot be known without making them. So unlike
    /// any other `explain()`, this runs the query, which is why it is only
    /// asked of one that writes nothing. The steps are noted by the
    /// executor as it runs, so they are the steps it took.
    fn explain_steps(&self, query: &OQLQuery) -> OQLResult<Vec<Document>> {
        EXPLAIN_STEPS.with(|steps| *steps.borrow_mut() = Some(RecordedSteps::default()));
        let ran = self.execute_general_query(query);
        let recorded = EXPLAIN_STEPS.with(|steps| steps.borrow_mut().take()).unwrap_or_default();
        ran?;

        // How the first rows were read: as the query's own leading
        // operations say, or from a capture's collection and back.
        let start = OQLQuery { collection: query.collection.clone(), operations: recorded.before.clone(), ..Default::default() };
        let mut fields = self.explain_query(&start)?.pop().map(|row| row.fields).unwrap_or_default();
        if let Some((name, reads)) = &recorded.reached_back {
            let read = self.explain_query(reads)?.pop().map(|row| row.fields).unwrap_or_default();
            if let Some(uses_index) = read.get("uses_index") {
                fields.insert("uses_index".to_string(), uses_index.clone());
            }
            let how = match read.get("plan") {
                Some(Value::String(plan)) => plan.trim_end().to_string(),
                _ => String::new(),
            };
            let expected = match recorded.expected {
                Some((expected, all)) => format!(": about {expected} of its {all} rows were expected"),
                None => String::new(),
            };
            fields.insert(
                "plan".to_string(),
                Value::String(format!(
                    "read the rows of {} that {name} may be, and follow the block's path back from them to {}{expected}\n{how}",
                    reads.collection, query.collection
                ).into()),
            );
        }

        let mut plan = match fields.get("plan") {
            Some(Value::String(plan)) => format!("{}\n", plan.trim_end()),
            _ => String::new(),
        };
        for entry in &recorded.steps {
            let text = |name: &str| match entry.get(name) {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Integer(number)) => number.to_string().into(),
                _ => String::new().into(),
            };
            plan.push_str(&match entry.get("rows_in") {
                Some(Value::Integer(_)) => format!("{}: {} rows in, {} out", text("step"), text("rows_in"), text("rows_out")),
                _ => format!("{}: {} rows", text("step"), text("rows_out")),
            });
            if let Some(Value::List(depths)) = entry.get("depths") {
                let each: Vec<String> = depths
                    .iter()
                    .enumerate()
                    .map(|(depth, rows)| match rows {
                        Value::Integer(rows) => format!("depth {}: {rows}", depth + 1),
                        _ => String::new(),
                    })
                    .collect();
                plan.push_str(&format!(" ({})", each.join(", ")));
            }
            plan.push('\n');
        }
        fields.insert("path".to_string(), Value::String("general executor".into()));
        fields.insert("plan".to_string(), Value::String(plan.trim_end().to_string().into()));
        fields.insert(
            "steps".to_string(),
            Value::List(recorded.steps.into_iter().map(Value::Object).collect()),
        );
        Ok(vec![Document::with_id("explain".to_string(), "explain".to_string(), fields)])
    }

    /// One step as `explain()` gives it.
    fn explained_step(name: String, rows_in: Option<usize>, rows: &[Document], started: Instant) -> crate::document::Fields {
        let mut entry = crate::document::Fields::default();
        entry.insert("step".to_string(), Value::String(name.into()));
        entry.insert(
            "rows_in".to_string(),
            rows_in.map_or(Value::Null, |rows| Value::Integer(rows as i64)),
        );
        entry.insert("rows_out".to_string(), Value::Integer(rows.len() as i64));
        entry.insert("ms".to_string(), Value::Float(started.elapsed().as_secs_f64() * 1000.0));
        entry
    }

    /// An entry of a block as it is named in `explain()`: a capture with
    /// its collection, anything else by its word.
    fn entry_as_written(operation: &Operation) -> String {
        // A name kept on the row, as it was written: `$in:b` is `b`.
        fn path(names: &[String]) -> String {
            let mut written = String::new();
            for (position, name) in names.iter().enumerate() {
                match name.strip_prefix(crate::parser::CAPTURE_PREFIX) {
                    Some(capture) if position == 0 => written.push_str(&capture.replacen(':', ".", 1)),
                    _ => {
                        written.push('.');
                        written.push_str(name);
                    }
                }
            }
            written
        }
        fn operations(operations: &[Operation]) -> String {
            operations
                .iter()
                .map(|operation| match operation {
                    Operation::Step(step) => path(&step.path),
                    Operation::Walk { path: along, every, .. } => {
                        format!(".{}({})", if *every { "routes" } else { "walk" }, path(&along.path))
                    }
                    other => format!(".{}", word(other)),
                })
                .collect()
        }
        fn source(expression: &Expression) -> String {
            match expression {
                Expression::FieldAccess(access) => path(&access.path),
                Expression::Identifier(name) => name.clone(),
                Expression::CollectionExpression { source: from, operations: then } => {
                    format!("{}{}", source(from), operations(then))
                }
                Expression::QueryExpression { query } => {
                    format!("{}{}", query.collection, operations(&query.operations))
                }
                _ => "..".to_string(),
            }
        }
        fn word(operation: &Operation) -> String {
            match operation {
                Operation::Where(_) => "where { .. }".to_string(),
                Operation::Select(_) => "select { .. }".to_string(),
                Operation::Sort(_) => "sort { .. }".to_string(),
                Operation::GroupBy(_) => "group_by { .. }".to_string(),
                Operation::Having(_) => "having { .. }".to_string(),
                Operation::Limit(count) => format!("limit({count})"),
                Operation::LimitExpr(_) => "limit(..)".to_string(),
                Operation::Offset(count) => format!("offset({count})"),
                Operation::Count => "count()".to_string(),
                Operation::First => "first()".to_string(),
                Operation::Exists => "exists()".to_string(),
                Operation::Distinct => "distinct()".to_string(),
                Operation::Sum(_) => "sum(..)".to_string(),
                Operation::Avg(_) => "avg(..)".to_string(),
                Operation::Min(_) => "min(..)".to_string(),
                Operation::Max(_) => "max(..)".to_string(),
                Operation::AggregateExpr { function, .. } => format!("{function}(..)"),
                Operation::PartitionBy(_) => "partition_by { .. }".to_string(),
                _ => "..".to_string(),
            }
        }
        match operation {
            Operation::Capture { name, source: from, optional } => {
                format!("{name}{} in {}", if *optional { "?" } else { "" }, source(from))
            }
            Operation::Walk { .. } | Operation::Step(_) => {
                operations(std::slice::from_ref(operation)).trim_start_matches('.').to_string()
            }
            other => word(other),
        }
    }

    /// Reject a path whose first name the collection's schema does not
    /// know. With a declared shape, `.nmae` cannot be a missing value; it is
    /// a mistake, and reading it as null would hide that.
    fn validate_declared_paths(&self, query: &OQLQuery) -> OQLResult<()> {
        // A function's body run for each of many rows was checked once,
        // before the first.
        if PATHS_CHECKED.with(|checked| checked.get()) {
            return Ok(());
        }
        let Some(schema) = self.schema_of(&query.collection)? else {
            return Ok(());
        };
        // Paths are checked up to the first operation that reshapes rows;
        // after it, names refer to what that operation produced.
        let mut checked = Vec::new();
        let mut direct: Vec<String> = Vec::new();
        for operation in &query.operations {
            match operation {
                Operation::Where(_) | Operation::Sort(_) => checked.push(operation),
                // These carry their path directly rather than as an
                // expression.
                Operation::Sum(field)
                | Operation::Avg(field)
                | Operation::Min(field)
                | Operation::Max(field) => {
                    direct.extend(field.path.first().cloned());
                    break;
                }
                Operation::GroupBy(block) => {
                    direct.extend(block.fields.iter().filter_map(|field| field.path.first().cloned()));
                    checked.push(operation);
                    break;
                }
                Operation::Select(_) | Operation::AggregateExpr { .. } => {
                    checked.push(operation);
                    break;
                }
                Operation::Step(path) => {
                    direct.extend(path.path.first().cloned());
                    break;
                }
                // A search names the field it searches. One that is not
                // there is a mistake to report, not a search of nothing.
                Operation::Nearest(block) => {
                    direct.extend(block.field.path.first().cloned());
                    break;
                }
                Operation::Limit(_)
                | Operation::Offset(_)
                | Operation::LimitExpr(_)
                | Operation::OffsetExpr(_)
                | Operation::First
                | Operation::Distinct => {}
                _ => break,
            }
        }

        let mut names = direct;
        for operation in checked {
            Self::each_expression_of(operation, &mut |expression| {
                Self::first_names(expression, &mut names)
            });
        }

        for name in names {
            if name == "*"
                || name.starts_with('_')
                || schema.fields.contains_key(&name)
                || DocumentSystemField::from_name(&name).is_some()
            {
                continue;
            }
            if matches!(
                self.reverse_relationship(&schema.name, &name)?,
                ReverseRelationship::Unknown
            ) {
                let closest = schema
                    .fields
                    .keys()
                    .map(|field| (Self::edit_distance(field, &name), field))
                    .filter(|(distance, _)| *distance <= 2)
                    .min()
                    .map(|(_, field)| format!(". Did you mean '{field}'?"))
                    .unwrap_or_default();
                return Err(OQLError::SchemaValidation {
                    message: format!(
                        "'{}' has no field or relationship '{}'{}",
                        schema.name, name, closest
                    ),
                });
            }
        }
        // The names above are the first of each path in the query's own
        // scope. Every later name, and every name inside a nested filter or
        // projection, is checked by following the schema to where it is
        // read. Once for the statement: a nested query is part of it.
        if STATEMENT.with(|scope| scope.borrow().depth) <= 1 {
            self.check_operations(Place::Rows(schema), &query.operations)?;
        }
        Ok(())
    }

    /// Where one more name of a path leads from `place`, or the error for a
    /// name that the declared shape there does not have.
    fn step_place(&self, place: &Place, name: &str) -> OQLResult<Place> {
        let unknown = |owner: &str, names: Vec<&String>, kind: &str| {
            let closest = names
                .into_iter()
                .map(|field| (Self::edit_distance(field, name), field))
                .filter(|(distance, _)| *distance <= 2)
                .min()
                .map(|(_, field)| format!(". Did you mean '{field}'?"))
                .unwrap_or_default();
            OQLError::SchemaValidation {
                message: format!("'{owner}' has no {kind} '{name}'{closest}"),
            }
        };
        // What a declared type holds: rows of a collection, an object of a
        // declared shape, or something whose inside is not declared.
        let held = |declared: &FieldType, schema: &Arc<Schema>, path: String| -> OQLResult<Place> {
            let mut declared = declared;
            let mut path = path;
            loop {
                match declared {
                    FieldType::Optional(inner) => declared = inner,
                    FieldType::List(inner) => {
                        declared = inner;
                        path.push_str("[]");
                    }
                    FieldType::Reference(reference) => {
                        return Ok(match self.schema_of(&reference.target_schema)? {
                            Some(target) => Place::Rows(target),
                            None => Place::Any,
                        })
                    }
                    FieldType::Object => {
                        return Ok(match schema.shape(&path) {
                            Some(fields) => Place::Shape {
                                schema: schema.clone(),
                                path,
                                fields: fields.to_vec(),
                            },
                            None => Place::Any,
                        })
                    }
                    FieldType::String => return Ok(Place::Value { path, kind: "text" }),
                    FieldType::Integer | FieldType::Float => return Ok(Place::Value { path, kind: "a number" }),
                    FieldType::Boolean => return Ok(Place::Value { path, kind: "a yes or no" }),
                    FieldType::DateTime => return Ok(Place::Value { path, kind: "a timestamp" }),
                    _ => return Ok(Place::Any),
                }
            }
        };
        if name == "*" || name.starts_with('_') || name.starts_with('$') {
            return Ok(Place::Any);
        }
        match place {
            Place::Any => Ok(Place::Any),
            // `.joined.year`: there is nothing inside a timestamp to read.
            // Almost always a function was meant.
            Place::Value { path, kind } => {
                let path = path.trim_end_matches("[]");
                let meant = match self.functions.get_function(name).is_some() {
                    true => format!(" {name} is a function: write .{path}.{name}()"),
                    false => String::new(),
                };
                Err(OQLError::SchemaValidation {
                    message: format!("'.{path}' is {kind}, which has no field '{name}'.{meant}"),
                })
            }
            Place::Rows(schema) => {
                if DocumentSystemField::from_name(name).is_some() {
                    return Ok(Place::Any);
                }
                if let Some(declared) = schema.fields.get(name) {
                    return held(declared, schema, name.to_string());
                }
                match self.reverse_relationship(&schema.name, name)? {
                    ReverseRelationship::Declared { source, .. } => Ok(match self.schema_of(&source)? {
                        Some(source) => Place::Rows(source),
                        None => Place::Any,
                    }),
                    ReverseRelationship::Unknown => Err(unknown(
                        &schema.name,
                        schema.fields.keys().collect(),
                        "field or relationship",
                    )),
                    _ => Ok(Place::Any),
                }
            }
            Place::Shaped { names, rows } => {
                if names.iter().any(|field| field == name)
                    || DocumentSystemField::from_name(name).is_some()
                {
                    return Ok(Place::Any);
                }
                if let Some(schema) = rows {
                    if let ReverseRelationship::Declared { source, .. } =
                        self.reverse_relationship(&schema.name, name)?
                    {
                        return Ok(match self.schema_of(&source)? {
                            Some(source) => Place::Rows(source),
                            None => Place::Any,
                        });
                    }
                }
                Err(unknown("the select before it", names.iter().collect(), "field"))
            }
            Place::Shape { schema, path, fields } => {
                match fields.iter().find(|(field, _)| field == name) {
                    Some((_, declared)) => held(declared, schema, format!("{path}.{name}")),
                    None => Err(unknown(
                        &format!("{}.{}", schema.name, path.trim_end_matches("[]")),
                        fields.iter().map(|(field, _)| field).collect(),
                        "field",
                    )),
                }
            }
        }
    }

    fn path_place(&self, place: &Place, path: &[String]) -> OQLResult<Place> {
        let mut place = place.clone();
        for name in path {
            if matches!(place, Place::Any) {
                break;
            }
            place = self.step_place(&place, name)?;
        }
        Ok(place)
    }

    /// The first name of each path `expression` reads in the query's own
    /// scope, added to `names` in the order written. Paths inside a nested
    /// collection or query belong to its rows, so only a nested
    /// collection's source is in this scope.
    fn first_names(expression: &Expression, names: &mut Vec<String>) {
        match expression {
            Expression::FieldAccess(access) => names.extend(access.path.first().cloned()),
            Expression::CollectionExpression { source, .. } => Self::first_names(source, names),
            other => Self::each_operand(other, &mut |operand| Self::first_names(operand, names)),
        }
    }

    /// The expressions written in one of the operations whose paths
    /// `validate_declared_paths` collects. A grouping's plain keys are paths
    /// and not expressions.
    fn each_expression_of<'a>(operation: &'a Operation, visit: &mut dyn FnMut(&'a Expression)) {
        match operation {
            Operation::Where(block) => Self::each_compared(&block.condition, visit),
            Operation::Sort(block) => block.fields.iter().for_each(|field| visit(&field.expression)),
            Operation::Select(block) => block.fields.iter().for_each(|field| visit(&field.expression)),
            Operation::GroupBy(block) => block.computed.iter().for_each(|key| visit(&key.expression)),
            Operation::AggregateExpr { input, .. } => visit(input),
            _ => {}
        }
    }

    /// The expressions a condition compares, in the order written.
    fn each_compared<'a>(condition: &'a Condition, visit: &mut dyn FnMut(&'a Expression)) {
        match condition {
            Condition::Comparison { left, right, .. } => {
                visit(left);
                visit(right);
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::each_compared(left, visit);
                Self::each_compared(right, visit);
            }
            Condition::Not(inner) => Self::each_compared(inner, visit),
        }
    }

    /// The expressions `expression` is directly made of, in the order
    /// written. A nested collection or query gives none: whether and how to
    /// look inside one is the caller's to say.
    fn each_operand<'a>(expression: &'a Expression, visit: &mut dyn FnMut(&'a Expression)) {
        match expression {
            Expression::Identifier(_)
            | Expression::FieldAccess(_)
            | Expression::Literal(_)
            | Expression::CollectionExpression { .. }
            | Expression::QueryExpression { .. } => {}
            Expression::FunctionCall { args, .. } => args.iter().for_each(visit),
            Expression::IfThenElse { condition, then_expr, else_expr } => {
                Self::each_compared(condition, visit);
                visit(then_expr);
                visit(else_expr);
            }
            Expression::Match { expr, arms } => {
                visit(expr);
                for arm in arms {
                    if let crate::parser::MatchPattern::Guard(condition) = &arm.pattern {
                        Self::each_compared(condition, visit);
                    }
                    if let Some(guard) = &arm.guard {
                        Self::each_compared(guard, visit);
                    }
                    visit(&arm.body);
                }
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => {
                visit(left);
                visit(right);
            }
            Expression::LogicalNot(inner) => visit(inner),
            Expression::ArrayAccess { array, index } => {
                visit(array);
                visit(index);
            }
            Expression::ChainedAccess { base, .. } => visit(base),
            Expression::Block(items) | Expression::ArrayLiteral(items) => items.iter().for_each(visit),
            Expression::ObjectLiteral(fields) => fields.iter().for_each(|field| visit(&field.value)),
            Expression::ConditionExpr(condition) => Self::each_compared(condition, visit),
        }
    }

    /// Whether a condition calls `count()` with nothing to count: written
    /// in the condition itself, not in a collection or a query nested in it.
    fn counts_nothing(condition: &Condition) -> bool {
        let mut any = false;
        Self::each_compared(condition, &mut |expression| any |= Self::calls_bare_count(expression));
        any
    }

    fn calls_bare_count(expression: &Expression) -> bool {
        if matches!(expression, Expression::FunctionCall { name, args } if name == "count" && args.is_empty())
        {
            return true;
        }
        let mut any = false;
        Self::each_operand(expression, &mut |operand| any |= Self::calls_bare_count(operand));
        any
    }

    /// The error for `count()` asked of one row.
    fn count_of_nothing() -> OQLError {
        OQLError::FunctionError {
            message: "count() has no collection to count here; use it in select or having, \
                      or call it on a collection as in .orders.count()"
                .to_string(),
        }
    }

    /// Whether the schemas say a path from a stored row passes through a
    /// collection, and so has a value for each row it reaches: it follows
    /// a relationship, or goes on past a field declared as a list.
    fn passes_a_collection(&self, place: &Place, path: &[String]) -> OQLResult<bool> {
        fn is_list(declared: &FieldType) -> bool {
            match declared {
                FieldType::List(_) => true,
                FieldType::Optional(inner) => is_list(inner),
                _ => false,
            }
        }
        let mut place = place.clone();
        for (position, name) in path.iter().enumerate() {
            let Place::Rows(schema) = &place else {
                return Ok(false);
            };
            match schema.fields.get(name) {
                Some(declared) if is_list(declared) => return Ok(position + 1 < path.len()),
                Some(_) => {}
                None if DocumentSystemField::from_name(name).is_some() => return Ok(false),
                None => {
                    return Ok(matches!(
                        self.reverse_relationship(&schema.name, name)?,
                        ReverseRelationship::Declared { .. }
                    ))
                }
            }
            place = self.step_place(&place, name)?;
        }
        Ok(false)
    }

    /// Check every path of a chain of operations against the declared shape
    /// of the rows each operation is given.
    fn check_operations(&self, place: Place, operations: &[Operation]) -> OQLResult<()> {
        let mut place = place;
        for operation in operations {
            match operation {
                Operation::Where(block) => {
                    // A filter of stored rows is asked of one row at a
                    // time, so `count()` in it has nothing to count.
                    if matches!(place, Place::Rows(_)) && Self::counts_nothing(&block.condition) {
                        return Err(Self::count_of_nothing());
                    }
                    self.check_condition(&place, &block.condition)?
                }
                Operation::Having(block) => self.check_condition(&place, &block.condition)?,
                Operation::Sort(block) => {
                    for field in &block.fields {
                        self.check_expression(&place, &field.expression)?;
                    }
                }
                Operation::AggregateExpr { input, .. } => self.check_expression(&place, input)?,
                Operation::Sum(field)
                | Operation::Avg(field)
                | Operation::Min(field)
                | Operation::Max(field) => {
                    self.path_place(&place, &field.path)?;
                }
                // What a select or a grouping produces is named by the
                // query, not by a schema.
                Operation::Select(block) => {
                    for field in &block.fields {
                        self.check_expression(&place, &field.expression)?;
                    }
                    // What follows reads the fields this select named.
                    // With `*`, or a name that cannot be read off the
                    // text, nothing can be ruled out.
                    let names: Option<Vec<String>> = block
                        .fields
                        .iter()
                        .map(|field| match (&field.alias, &field.expression) {
                            (_, Expression::Identifier(marker))
                                if marker == crate::parser::OMITTED_FIELD =>
                            {
                                None
                            }
                            (Some(alias), _) => Some(alias.clone()),
                            (None, Expression::FieldAccess(access))
                                if !Self::is_all_fields(&field.expression) =>
                            {
                                access.path.last().cloned()
                            }
                            (None, Expression::Identifier(name)) => Some(name.clone()),
                            (None, Expression::FunctionCall { name, .. }) => Some(name.clone()),
                            _ => None,
                        })
                        .collect();
                    let aggregates = block
                        .fields
                        .iter()
                        .any(|field| Self::expression_contains_aggregate(&field.expression));
                    place = match (names, aggregates, &place) {
                        (Some(names), false, Place::Rows(schema)) => Place::Shaped {
                            names,
                            rows: Some(schema.clone()),
                        },
                        (Some(names), _, _) => Place::Shaped { names, rows: None },
                        _ => Place::Any,
                    };
                }
                Operation::GroupBy(block) | Operation::PartitionBy(block) => {
                    for field in &block.fields {
                        self.path_place(&place, &field.path)?;
                    }
                    for key in &block.computed {
                        self.check_expression(&place, &key.expression)?;
                    }
                    if matches!(operation, Operation::GroupBy(_)) {
                        place = Place::Any;
                    }
                }
                Operation::Step(path) | Operation::Walk { path, .. } => {
                    place = self.path_place(&place, &path.path)?;
                }
                Operation::Combine { other, .. } => self.check_expression(&Place::Any, other)?,
                Operation::Subtotals { keys, .. } => {
                    for key in keys {
                        self.check_expression(&place, key)?;
                    }
                }
                Operation::Limit(_)
                | Operation::Offset(_)
                | Operation::LimitExpr(_)
                | Operation::OffsetExpr(_)
                | Operation::Distinct
                | Operation::First
                | Operation::Exists
                | Operation::Count
                | Operation::Explain => {}
                // A write, or anything else, is checked where it is done.
                _ => return Ok(()),
            }
        }
        Ok(())
    }

    fn check_condition(&self, place: &Place, condition: &Condition) -> OQLResult<()> {
        match condition {
            Condition::Comparison { left, operator, right } => {
                self.check_expression(place, left)?;
                self.check_expression(place, right)?;
                // A field declared as a list, compared with one value. It
                // would be false for every row as a mismatch of types, and
                // what was almost certainly meant is `contains`.
                let one_value = |expression: &Expression| {
                    matches!(
                        expression,
                        Expression::Literal(
                            Literal::String(_)
                                | Literal::Integer(_)
                                | Literal::Float(_)
                                | Literal::Boolean(_)
                                | Literal::Timestamp(_)
                        )
                    )
                };
                let compares = matches!(
                    operator,
                    ComparisonOperator::Equal
                        | ComparisonOperator::NotEqual
                        | ComparisonOperator::LessThan
                        | ComparisonOperator::LessEqual
                        | ComparisonOperator::GreaterThan
                        | ComparisonOperator::GreaterEqual
                );
                for (list, value) in [(left, right), (right, left)] {
                    let Expression::FieldAccess(access) = list else {
                        continue;
                    };
                    if compares && one_value(value) && self.declared_a_list(place, &access.path)? {
                        return Err(Self::list_compared_with_one(access, value, operator));
                    }
                    // A path the schemas say passes through a collection,
                    // compared with one value: refused for every row when
                    // run, so refused here, before any is read.
                    if compares && one_value(value) && self.passes_a_collection(place, &access.path)? {
                        return Err(Self::many_compared_with_one(list, value, operator));
                    }
                    if let (true, Expression::Literal(literal)) = (compares, value) {
                        if let Some(kind) = self.declared_kind(place, &access.path) {
                            if let Some(error) = Self::compared_across_kinds(access, kind, literal) {
                                return Err(error);
                            }
                        }
                    }
                }
                Ok(())
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                self.check_condition(place, left)?;
                self.check_condition(place, right)
            }
            Condition::Not(inner) => self.check_condition(place, inner),
        }
    }

    /// Whether a path ends at a field the schema declares as a list.
    fn declared_a_list(&self, place: &Place, path: &[String]) -> OQLResult<bool> {
        let Some((last, before)) = path.split_last() else {
            return Ok(false);
        };
        let is_list = |declared: Option<&FieldType>| {
            let mut declared = declared;
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            matches!(declared, Some(FieldType::List(_)))
        };
        Ok(match self.path_place(place, before)? {
            Place::Rows(schema) => is_list(schema.fields.get(last)),
            Place::Shape { fields, .. } => {
                is_list(fields.iter().find(|(name, _)| name == last).map(|(_, declared)| declared))
            }
            Place::Shaped { .. } | Place::Value { .. } | Place::Any => false,
        })
    }

    /// What a path ends at, when the schema declares it a plain value.
    fn declared_kind(&self, place: &Place, path: &[String]) -> Option<&'static str> {
        // Every row's id is text, declared or not.
        if path.len() == 1 && path[0] == "id" && matches!(place, Place::Rows(_)) {
            return Some("text");
        }
        match self.path_place(place, path) {
            Ok(Place::Value { kind, .. }) => Some(kind),
            _ => None,
        }
    }

    /// A field declared as one kind of value compared with a literal of
    /// another. It could never hold, so it is almost certainly a mistake:
    /// `.total > "50"` for `.total > 50`.
    fn compared_across_kinds(access: &FieldAccess, kind: &str, value: &Literal) -> Option<OQLError> {
        let (written, fits) = match value {
            Literal::String(text) => (
                format!("\"{text}\""),
                // Text may be a timestamp written out.
                kind == "text"
                    || (kind == "a timestamp" && crate::value_semantics::parse_timestamp(text).is_some()),
            ),
            Literal::Integer(number) => (number.to_string(), kind == "a number"),
            Literal::Float(number) => (number.to_string(), kind == "a number"),
            Literal::Boolean(truth) => (truth.to_string(), kind == "a yes or no"),
            Literal::Timestamp(_) | Literal::Null => return None,
        };
        if fits {
            return None;
        }
        let what = match value {
            Literal::String(_) if kind == "a timestamp" => "text that is not a timestamp",
            Literal::String(_) => "text",
            Literal::Integer(_) | Literal::Float(_) => "a number",
            _ => "a yes or no",
        };
        Some(OQLError::SchemaValidation {
            message: format!(
                "'.{}' is {kind} and {written} is {what}, so comparing them could never hold",
                access.path.join(".")
            ),
        })
    }

    /// The error for comparing a field that is a list with one value.
    fn list_compared_with_one(
        list: &FieldAccess,
        value: &Expression,
        operator: &ComparisonOperator,
    ) -> OQLError {
        let written = format!(".{}", list.path.join("."));
        let symbol = match operator {
            ComparisonOperator::Equal => "==",
            ComparisonOperator::NotEqual => "!=",
            ComparisonOperator::LessThan => "<",
            ComparisonOperator::LessEqual => "<=",
            ComparisonOperator::GreaterThan => ">",
            _ => ">=",
        };
        let value = match value {
            Expression::Literal(Literal::String(text)) => format!("\"{text}\""),
            Expression::Literal(Literal::Integer(number)) => number.to_string(),
            Expression::Literal(Literal::Float(number)) => number.to_string(),
            Expression::Literal(Literal::Boolean(flag)) => flag.to_string(),
            _ => "value".to_string(),
        };
        let advice = match operator {
            ComparisonOperator::Equal => format!(
                "To ask whether it holds {value}, write {written} contains {value}. To ask \
                 whether it is exactly that one value, write {written} == [{value}]."
            ),
            ComparisonOperator::NotEqual => format!(
                "To ask whether it lacks {value}, write !({written} contains {value})."
            ),
            _ => format!(
                "To ask whether any element does, write {written}.where {{ . {symbol} {value} }}.exists()."
            ),
        };
        OQLError::FunctionError {
            message: format!(
                "{written} is a list, so {symbol} cannot compare it with one value. {advice}"
            ),
        }
    }

    /// A bare name read as a collection inside a query over a declared
    /// collection must name something: by here every local, script binding
    /// and parameter has been replaced by its expression, so what is left
    /// is a collection. One with no schema and no documents is far more
    /// often a misspelt or never-defined name than an empty collection, and
    /// reading it as empty turns the mistake into a wrong answer.
    fn check_collection_is_known(&self, name: &str) -> OQLResult<()> {
        if name.starts_with('$') || name.starts_with('_') {
            return Ok(());
        }
        let holds_documents = match self.store.collection_len(name)? {
            Some(len) => len > 0,
            None => !self.store.scan_documents(name)?.is_empty(),
        };
        // A collection that was emptied is still a collection.
        if holds_documents || self.store.collection_was_made(name)? {
            return Ok(());
        }
        let names = self.schema_names()?;
        let closest = names
            .iter()
            // Names differ by case: `CUSTOMERS` is not `customers`.
            .map(|known| match known.eq_ignore_ascii_case(name) {
                true => (0, known),
                false => (Self::edit_distance(known, name), known),
            })
            .filter(|(distance, _)| *distance <= 2)
            .min()
            .map(|(_, known)| format!(" Did you mean '{known}'?"))
            .unwrap_or_default();
        Err(OQLError::SchemaValidation {
            message: format!(
                "'{name}' is not defined: no collection, binding or local has that name.{closest}"
            ),
        })
    }

    fn check_expression(&self, place: &Place, expression: &Expression) -> OQLResult<()> {
        let check = |node: &Expression| self.check_expression(place, node);
        match expression {
            Expression::FieldAccess(access) => self.path_place(place, &access.path).map(|_| ()),
            // The operations of a nested collection are given its rows.
            Expression::CollectionExpression { source, operations } => {
                let rows = match source.as_ref() {
                    Expression::FieldAccess(access) => self.path_place(place, &access.path)?,
                    Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR => {
                        place.clone()
                    }
                    other => {
                        check(other)?;
                        Place::Any
                    }
                };
                self.check_operations(rows, operations)
            }
            Expression::QueryExpression { query } => {
                let rows = match self.schema_of(&query.collection)? {
                    Some(schema) => Place::Rows(schema),
                    None => {
                        self.check_collection_is_known(&query.collection)?;
                        Place::Any
                    }
                };
                self.check_operations(rows, &query.operations)
            }
            // The existence tests ask about a path that may not be there.
            Expression::FunctionCall { name, .. }
                if matches!(name.as_str(), "exists" | "is_null" | "is_missing" | "is_broken_ref") =>
            {
                Ok(())
            }
            Expression::FunctionCall { args, .. } => args.iter().try_for_each(check),
            Expression::IfThenElse { condition, then_expr, else_expr } => {
                self.check_condition(place, condition)?;
                check(then_expr)?;
                check(else_expr)
            }
            Expression::Match { expr, arms } => {
                check(expr)?;
                for arm in arms {
                    if let Some(guard) = &arm.guard {
                        self.check_condition(place, guard)?;
                    }
                    check(&arm.body)?;
                }
                Ok(())
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => {
                check(left)?;
                check(right)
            }
            Expression::LogicalNot(inner) => check(inner),
            Expression::ArrayAccess { array, index } => {
                check(array)?;
                check(index)
            }
            Expression::ChainedAccess { base, .. } => check(base),
            Expression::Block(items) | Expression::ArrayLiteral(items) => {
                items.iter().try_for_each(check)
            }
            Expression::ObjectLiteral(fields) => {
                fields.iter().try_for_each(|field| check(&field.value))
            }
            Expression::ConditionExpr(condition) => self.check_condition(place, condition),
            Expression::Identifier(_) | Expression::Literal(_) => Ok(()),
        }
    }

    fn edit_distance(left: &str, right: &str) -> usize {
        let right: Vec<char> = right.chars().collect();
        let mut row: Vec<usize> = (0..=right.len()).collect();
        for (i, a) in left.chars().enumerate() {
            let mut previous = row[0];
            row[0] = i + 1;
            for (j, b) in right.iter().enumerate() {
                let cost = previous + usize::from(a != *b);
                previous = row[j + 1];
                row[j + 1] = cost.min(row[j] + 1).min(previous + 1);
            }
        }
        row[right.len()]
    }

    /// Answer a filter-then-aggregate query by folding storage's column
    /// batches, without building a row object for each input row.
    ///
    /// Covers `count()`, a terminal aggregate, an aggregate-only `select`,
    /// and `group_by` followed by an optional `having` and a `select` of
    /// keys and aggregates. Filters storage can evaluate are pushed into the
    /// scan. Everything else (any other filter, a computed or referenced
    /// group key, an aggregate of an expression, an aggregate over a
    /// filtered group) is evaluated by the general evaluator against one
    /// reused row, and only when `with_row_evaluation` allows it: the caller
    /// first tries the ways of reading fewer rows.
    ///
    /// Anything else returns `None` and takes the general path, which
    /// defines the semantics; this path must produce exactly the same rows.
    fn aggregate_from_columns(
        &self,
        query: &OQLQuery,
        with_row_evaluation: bool,
    ) -> OQLResult<Option<Vec<Document>>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) || Self::reads_by_id(query) {
            return Ok(None);
        }
        let leading = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        // `tasks.worklog.group_by { .. }`: the elements of a list each row
        // holds, grouped. They are read where the rows hold them, and no
        // row is made of an element.
        let unwound: Option<String> = match &query.operations[leading..] {
            [Operation::Step(step), Operation::GroupBy(_), ..] if step.path.len() == 1 => {
                Some(step.path[0].clone())
            }
            _ => None,
        };
        let rest = &query.operations[leading + usize::from(unwound.is_some())..];
        if !matches!(
            rest,
            [Operation::Count
                | Operation::Sum(_)
                | Operation::Avg(_)
                | Operation::Min(_)
                | Operation::Max(_)
                | Operation::AggregateExpr { .. }
                | Operation::Select(_), ..]
                | [Operation::GroupBy(_), Operation::Select(_) | Operation::Having(_), ..]
        ) {
            return Ok(None);
        }
        let Some(schema) = self.schema_of(&query.collection)? else {
            return Ok(None);
        };
        // For elements, the fields are those the schema declares for an
        // element of the list; a list of plain values has none.
        let rows_schema = schema.clone();
        let schema = match &unwound {
            None => schema,
            Some(list) => {
                let mut declared = rows_schema.fields.get(list);
                while let Some(FieldType::Optional(inner)) = declared {
                    declared = Some(inner);
                }
                if !matches!(declared, Some(FieldType::List(_))) {
                    return Ok(None);
                }
                let fields = match self.path_place(&Place::Rows(rows_schema.clone()), std::slice::from_ref(list)) {
                    Ok(Place::Shape { fields, .. }) => fields.into_iter().collect(),
                    Ok(_) => HashMap::new(),
                    Err(_) => return Ok(None),
                };
                Arc::new(Schema::new(list.clone(), fields))
            }
        };
        // What the group keys read of the row an element is in, by the
        // collection's name: worked out once for the row.
        let mut outers: Vec<String> = Vec::new();

        enum Shape {
            Terminal(String),
            Select,
            Grouped,
        }
        let mut plan = FoldPlan::default();
        let (shape, consumed) = match rest {
            [Operation::Count, ..] => {
                plan.aggregates.push(FoldAggregate {
                    kind: AggregateKind::Rows,
                    input: RowInput::Rows,
                    filters: Vec::new(),
                });
                plan.outputs.push(("count".into(), FoldOutput::Aggregate(0)));
                (Shape::Terminal("count".into()), 1)
            }
            [Operation::Sum(field) | Operation::Avg(field) | Operation::Min(field) | Operation::Max(field), ..] =>
            {
                let (name, kind) = match &rest[0] {
                    Operation::Sum(_) => ("sum", AggregateKind::Sum),
                    Operation::Avg(_) => ("avg", AggregateKind::Avg),
                    Operation::Min(_) => ("min", AggregateKind::Min),
                    _ => ("max", AggregateKind::Max),
                };
                let Some(input) = plan.input(&schema, &field.path) else {
                    return Ok(None);
                };
                plan.aggregates.push(FoldAggregate {
                    kind,
                    input,
                    filters: Vec::new(),
                });
                plan.outputs.push((name.into(), FoldOutput::Aggregate(0)));
                (Shape::Terminal(name.into()), 1)
            }
            [Operation::AggregateExpr { function, input }, ..] => {
                let Some(kind) = AggregateKind::named(function, false) else {
                    return Ok(None);
                };
                if Self::expression_contains_aggregate(input) {
                    return Ok(None);
                }
                plan.aggregates.push(FoldAggregate {
                    kind,
                    input: RowInput::Expression(input.clone()),
                    filters: Vec::new(),
                });
                plan.outputs.push((function.clone(), FoldOutput::Aggregate(0)));
                (Shape::Terminal(function.clone()), 1)
            }
            [Operation::GroupBy(group), after @ ..] => {
                plan.statistics = STATISTICS
                    .iter()
                    .map(|(name, _, _)| *name)
                    .filter(|name| {
                        self.functions.get_user_function(name).is_some_and(|function| function.library)
                    })
                    .collect();
                // The names a group row answers to, as `group_by` assigns
                // them: later assignments of a name win, except that a
                // path's last segment never displaces an earlier name.
                for field in &group.fields {
                    let Some(input) = plan.input(&schema, &field.path) else {
                        return Ok(None);
                    };
                    let position = plan.keys.len();
                    plan.keys.push(input);
                    plan.name_key(field.path.join("_"), position, true);
                    if let Some(last) = field.path.last() {
                        plan.name_key(last.clone(), position, false);
                    }
                }
                for key in &group.computed {
                    if Self::expression_contains_aggregate(&key.expression) {
                        return Ok(None);
                    }
                    let position = plan.keys.len();
                    // `entry_state: .state` names a stored field, or one
                    // reached through a reference, as `group_by { .state }`
                    // does: it needs no evaluator.
                    let direct = match &key.expression {
                        Expression::FieldAccess(access)
                            if !access.path.is_empty()
                                && access.path[0] != "*"
                                && !(unwound.is_some() && Self::expression_names(&key.expression, &query.collection)) =>
                        {
                            plan.input(&schema, &access.path)
                        }
                        _ => None,
                    };
                    let input = match (&unwound, &key.expression) {
                        _ if direct.is_some() => direct.unwrap(),
                        // `label: .`: the element itself.
                        (Some(_), Expression::FieldAccess(access)) if access.path.is_empty() => RowInput::Itself,
                        // `task_state: tasks.state`: a field of the row the
                        // element is in.
                        (Some(_), Expression::ChainedAccess { base, field })
                            if matches!(base.as_ref(), Expression::Identifier(name) if *name == query.collection) =>
                        {
                            let at = outers.iter().position(|known| known == field).unwrap_or_else(|| {
                                outers.push(field.clone());
                                outers.len() - 1
                            });
                            RowInput::Outer(at)
                        }
                        // Anything else that names the row the element is
                        // in is for the general way.
                        (Some(_), expression) if Self::expression_names(expression, &query.collection) => {
                            return Ok(None)
                        }
                        _ => RowInput::Expression(key.expression.clone()),
                    };
                    plan.keys.push(input);
                    plan.name_key(key.name.clone(), position, true);
                }
                plan.key_names.retain(|(name, _)| {
                    !matches!(name.as_str(), "group_count" | "_group_schema" | "_group_rows")
                        && DocumentSystemField::from_name(name).is_none()
                });
                let (select, consumed) = match after {
                    [Operation::Select(select), ..] => (select, 2),
                    [Operation::Having(having), Operation::Select(select), ..] => {
                        let Some(condition) =
                            self.fold_condition(&mut plan, &schema, &having.condition)
                        else {
                            return Ok(None);
                        };
                        plan.having = Some(condition);
                        (select, 3)
                    }
                    _ => return Ok(None),
                };
                for entry in &select.fields {
                    let Some(output) = Self::fold_output(&mut plan, &schema, entry, true) else {
                        return Ok(None);
                    };
                    plan.outputs.push(output);
                }
                (Shape::Grouped, consumed)
            }
            [Operation::Select(select), ..] => {
                for entry in &select.fields {
                    let Some(output) = Self::fold_output(&mut plan, &schema, entry, false) else {
                        return Ok(None);
                    };
                    plan.outputs.push(output);
                }
                (Shape::Select, 1)
            }
            _ => return Ok(None),
        };

        // Filters before the step are asked of the rows that hold the
        // lists, not of the elements.
        let (filters, residual) = match &unwound {
            Some(_) => (Vec::new(), Vec::new()),
            None => Self::split_storage_filters(&query.collection, &schema, &query.operations[..leading]),
        };
        plan.residual = residual;
        let of_rows: Vec<&Condition> = match &unwound {
            Some(_) => query.operations[..leading]
                .iter()
                .filter_map(|operation| match operation {
                    Operation::Where(block) => Some(&block.condition),
                    _ => None,
                })
                .collect(),
            None => Vec::new(),
        };

        let needs_row = plan.needs_row();
        if needs_row && unwound.is_some() {
            // An element stands in for a row only as far as its own
            // fields: what else names the row it is in is not here.
            let names_row = |input: &RowInput| match input {
                RowInput::Expression(expression) => Self::expression_names(expression, &query.collection),
                _ => false,
            };
            if plan.keys.iter().any(names_row)
                || plan
                    .aggregates
                    .iter()
                    .any(|aggregate| names_row(&aggregate.input) || !aggregate.filters.is_empty())
                || plan.having.is_some() && plan.aggregates.is_empty()
            {
                return Ok(None);
            }
        }
        // What only computes from stored values, or follows a reference,
        // needs no more of a row than those fields, which columns hold.
        let read_of_row = match needs_row && unwound.is_none() {
            true => self.fields_evaluated(&plan, &schema),
            false => None,
        };
        let from_fields = read_of_row.is_some();
        if needs_row && unwound.is_none() {
            if !with_row_evaluation && !from_fields {
                return Ok(None);
            }
            // The row the evaluator sees carries every field the query
            // reads, exactly as a projected scan would give it.
            let Some(read) = self.fields_read_by(query) else {
                return Ok(None);
            };
            for name in read {
                plan.slot(&schema, &name);
            }
        }
        if self.store.has_pending_writes()? {
            return Ok(None);
        }
        // When nothing asks for the row itself, the fields come from whole
        // columns, and the filters storage would have run are run on the
        // columns first.
        let columns = match (needs_row && !from_fields) || unwound.is_some() {
            false => self.fold_columns(&query.collection, &plan.fields, &filters)?,
            true => None,
        };
        if columns.is_none() && from_fields && !with_row_evaluation {
            return Ok(None);
        }
        let outer_values: std::cell::RefCell<Vec<Value>> = std::cell::RefCell::new(Vec::new());
        let itself: std::cell::RefCell<Value> = std::cell::RefCell::new(Value::Null);
        let batches = match (&columns, &unwound) {
            (Some(_), _) | (_, Some(_)) => Vec::new(),
            (None, None) => match self
                .store
                .scan_projected_batches(&query.collection, &filters, &plan.fields, 4096)?
            {
                Some(batches) => batches,
                None => return Ok(None),
            },
        };

        // One state per group; ungrouped shapes have the single empty key.
        let mut groups: Vec<ColumnGroup> = Vec::new();
        let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
        let new_group = |key: Vec<Value>, atoms: Vec<OwnedKeyAtom>| ColumnGroup {
            key,
            atoms,
            accumulators: plan
                .aggregates
                .iter()
                .map(|aggregate| Accumulator::new(aggregate.kind))
                .collect(),
        };
        if plan.keys.is_empty() {
            groups.push(new_group(Vec::new(), Vec::new()));
        }
        let mut current: Vec<Option<ProjectedValueRef<'_>>> = vec![None; plan.fields.len()];
        let mut scratch =
            Document::with_id(String::new(), query.collection.clone(), crate::document::Fields::default());
        let mut key_values: Vec<Held> = Vec::with_capacity(plan.keys.len());
        let mut memos: Vec<HashMap<ObjRef, usize>> = vec![HashMap::new(); plan.memos];
        let mut remembered: Vec<Value> = Vec::new();
        // The filters that are fields against constants are turned into
        // closures once. The elements of a list are not rows of the schema.
        let declared = match unwound {
            Some(_) => None,
            None => self.schema_of(&query.collection)?,
        };
        let compiling =
            COMPILED_FILTERS.with(std::cell::Cell::get) && !CallFrame::any_active();
        let compile = |condition: &Condition| match compiling {
            true => crate::compiled::fields_test(condition, declared.as_ref(), &|literal| {
                self.literal_to_value(literal)
            }),
            false => None,
        };
        let residual_tests: Vec<_> = plan.residual.iter().map(|condition| compile(condition)).collect();
        let aggregate_tests: Vec<Vec<_>> = plan
            .aggregates
            .iter()
            .map(|aggregate| aggregate.filters.iter().map(|condition| compile(condition)).collect())
            .collect();
        let holds = |test: &Option<crate::compiled::Test>,
                     document: &Document,
                     condition: &Condition|
         -> OQLResult<bool> {
            if let Some(passed) = test.as_ref().and_then(|test| test(&document.fields)) {
                COMPILED_ROWS.with(|rows| rows.set(rows.get() + 1));
                return Ok(passed);
            }
            self.evaluate_condition(document, condition)
        };
        // What is done with each row once its fields are in hand. `false`
        // when this way of answering cannot go on and the general way must.
        let mut each = |current: &[Option<ProjectedValueRef<'_>>], document: &Document| -> OQLResult<bool> {
            for (condition, test) in plan.residual.iter().zip(&residual_tests) {
                if !holds(test, document, condition)? {
                    return Ok(true);
                }
            }
            key_values.clear();
            for key in &plan.keys {
                key_values.push(match key {
                    RowInput::Rows | RowInput::Slot(_) => Held::Owned(Value::Null),
                    RowInput::Outer(at) => Held::Owned(outer_values.borrow()[*at].clone()),
                    RowInput::Itself => Held::Owned(itself.borrow().clone()),
                    evaluated => {
                        self.fold_input(evaluated, document, &current, &mut memos, &mut remembered)?
                    }
                });
            }
            let group = if plan.keys.is_empty() {
                0
            } else {
                let atom = |position: usize| match (&plan.keys[position], &key_values[position]) {
                    (RowInput::Slot(slot), _) => KeyAtom::of(current[*slot]),
                    (_, Held::Owned(value)) => KeyAtom::of(Some(ProjectedValueRef::Value(value))),
                    (_, Held::Remembered(index)) => {
                        KeyAtom::of(Some(ProjectedValueRef::Value(&remembered[*index])))
                    }
                };
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                for position in 0..plan.keys.len() {
                    match atom(position) {
                        Some(atom) => std::hash::Hash::hash(&atom, &mut hasher),
                        // A list or object as a key: leave it to the
                        // general path.
                        None => return Ok(false),
                    }
                }
                let hash = std::hash::Hasher::finish(&hasher);
                let candidates = by_hash.entry(hash).or_default();
                let found = candidates.iter().copied().find(|index| {
                    groups[*index]
                        .atoms
                        .iter()
                        .enumerate()
                        .all(|(position, owned)| {
                            atom(position).is_some_and(|atom| atom.same(owned))
                        })
                });
                match found {
                    Some(index) => index,
                    None => {
                        let index = groups.len();
                        let key = plan
                            .keys
                            .iter()
                            .zip(&key_values)
                            .map(|(key, held)| match (key, held) {
                                (RowInput::Slot(slot), _) => current[*slot]
                                    .map_or(Value::Null, ProjectedValueRef::to_owned),
                                (_, Held::Owned(value)) => value.clone(),
                                (_, Held::Remembered(index)) => remembered[*index].clone(),
                            })
                            .collect();
                        let atoms = (0..plan.keys.len())
                            .filter_map(|position| atom(position).map(|atom| atom.owned()))
                            .collect();
                        groups.push(new_group(key, atoms));
                        candidates.push(index);
                        index
                    }
                }
            };
            let group = &mut groups[group];
            'aggregates: for ((aggregate, tests), accumulator) in plan
                .aggregates
                .iter()
                .zip(&aggregate_tests)
                .zip(&mut group.accumulators)
            {
                for (condition, test) in aggregate.filters.iter().zip(tests) {
                    if !holds(test, document, condition)? {
                        continue 'aggregates;
                    }
                }
                match &aggregate.input {
                    RowInput::Rows => accumulator.count += 1,
                    RowInput::Slot(slot) => accumulator.push(current[*slot])?,
                    evaluated => {
                        match self.fold_input(evaluated, document, &current, &mut memos, &mut remembered)? {
                            Held::Owned(value) => {
                                accumulator.push(Some(ProjectedValueRef::Value(&value)))?
                            }
                            Held::Remembered(index) => accumulator
                                .push(Some(ProjectedValueRef::Value(&remembered[index])))?,
                        }
                    }
                }
            }
            Ok(true)
        };
        if let Some(list) = &unwound {
            let wants_itself = plan.keys.iter().any(|key| matches!(key, RowInput::Itself));
            let fields = plan.fields.len();
            // What is done with one row whose list is read. `false` when
            // this way of answering cannot go on.
            let mut one_holder = |holder: &Document| -> OQLResult<bool> {
                for condition in &of_rows {
                    if !self.evaluate_condition(holder, condition)? {
                        return Ok(true);
                    }
                }
                let Some(Value::List(items)) = holder.fields.get(list) else {
                    return Ok(true);
                };
                if !outers.is_empty() {
                    let mut outer = outer_values.borrow_mut();
                    outer.clear();
                    for name in &outers {
                        outer.push(self.get_field_value(holder, &FieldAccess { path: vec![name.clone()] })?);
                    }
                }
                let mut current: Vec<Option<ProjectedValueRef<'_>>> = vec![None; fields];
                for item in items {
                    match item {
                        Value::Object(fields) => {
                            for (slot, name) in plan.fields.iter().enumerate() {
                                current[slot] = fields.get(name).map(ProjectedValueRef::Value);
                            }
                        }
                        // What a list within a list, or a gap in one, means
                        // is for the general way to say.
                        Value::List(_) | Value::Null => return Ok(false),
                        _ => current.iter_mut().for_each(|value| *value = None),
                    }
                    if wants_itself {
                        *itself.borrow_mut() = item.clone();
                    }
                    if needs_row {
                        // The evaluator is shown the element as a row of
                        // its own: its fields, or the value it is.
                        match item {
                            // Elements of one shape share it, so copying
                            // the fields is a count and one list of values,
                            // not a lookup per field.
                            Value::Object(fields) => scratch.fields.clone_from(fields),
                            value => {
                                scratch.fields.clear();
                                scratch.fields.set(SCALAR_ROW_FIELD, value.clone());
                            }
                        }
                    }
                    if !each(&current, &scratch)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            // The rows as the store holds them, when it holds them all.
            // When it does not, they are read a bounded number at a time,
            // so that the lists of a large collection are folded without
            // the collection ever being in memory.
            match self.store.scan_documents_shared(&query.collection)? {
                Some(holders) => {
                    for holder in &holders {
                        if !one_holder(holder)? {
                            return Ok(None);
                        }
                    }
                }
                None => {
                    let mut went_on = true;
                    // Only the fields the query reads are decoded: the
                    // list itself, and what it asks of the row holding it.
                    // Of the row that holds a list, the fold reads the
                    // list, what the query names of the row beside it, and
                    // what the filters ahead of the step read: as a count
                    // of the rows passing those filters would.
                    let mut asked: Vec<Operation> = query.operations[..leading].to_vec();
                    asked.push(Operation::Count);
                    let read = self
                        .fields_read_by_operations(&query.collection, &asked)
                        .map(|mut read| {
                            for name in std::iter::once(list).chain(outers.iter()) {
                                if !read.contains(name) {
                                    read.push(name.clone());
                                }
                            }
                            read
                        });
                    let shown = self.store.scan_documents_in_chunks(&query.collection, read.as_deref(), &mut |holders| {
                        for holder in holders {
                            if !one_holder(holder)? {
                                went_on = false;
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    })?;
                    if shown != Some(true) || !went_on {
                        return Ok(None);
                    }
                }
            }
            COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
        } else {
        match &columns {
            // From whole columns: no row is read.
            Some((batch, chosen)) => {
                let cell = |field: usize, row: usize| -> Option<ProjectedValueRef<'_>> {
                    use crate::storage::{Column, ColumnData};
                    let column = batch.column(field);
                    if !column.is_present(row) {
                        return None;
                    }
                    if !column.has_value(row) {
                        return Some(ProjectedValueRef::Null);
                    }
                    Some(match column.data() {
                        ColumnData::Integers(values) => ProjectedValueRef::Integer(values[row]),
                        ColumnData::Floats(values) => ProjectedValueRef::Float(values[row]),
                        ColumnData::Booleans(values) => ProjectedValueRef::Boolean(values[row] != 0),
                        ColumnData::DateTimes(values) => ProjectedValueRef::DateTime(values[row]),
                        ColumnData::References(values) => ProjectedValueRef::Reference(values[row]),
                        ColumnData::Strings { offsets, bytes } => {
                            ProjectedValueRef::String(Column::text(offsets, bytes, row))
                        }
                        // Given only to a search, never to a projection.
                        ColumnData::Vectors { .. } => return None,
                    })
                };
                // The fields the evaluator reads of a row, and where their
                // columns are.
                let evaluated: Vec<usize> = read_of_row
                    .iter()
                    .flatten()
                    .filter_map(|name| plan.fields.iter().position(|field| field == name))
                    .collect();
                let mut one = |row: usize| -> OQLResult<bool> {
                    for (field, value) in current.iter_mut().enumerate() {
                        *value = cell(field, row);
                    }
                    for &slot in &evaluated {
                        let held = match current[slot] {
                            None => {
                                scratch.fields.remove(&plan.fields[slot]);
                                continue;
                            }
                            Some(ProjectedValueRef::Null) => Value::Null,
                            Some(ProjectedValueRef::Integer(value)) => Value::Integer(value),
                            Some(ProjectedValueRef::Float(value)) => Value::Float(value),
                            Some(ProjectedValueRef::Boolean(value)) => Value::Boolean(value),
                            Some(ProjectedValueRef::DateTime(value)) => Value::DateTime(value),
                            Some(ProjectedValueRef::Reference(value)) => Value::Reference(value),
                            Some(ProjectedValueRef::String(value)) => Value::String(value.to_string().into()),
                            Some(ProjectedValueRef::Value(value)) => value.clone(),
                        };
                        scratch.fields.insert(plan.fields[slot].clone(), held);
                    }
                    each(&current, &scratch)
                };
                match chosen {
                    Some(chosen) => {
                        for row in chosen {
                            if !one(*row as usize)? {
                                return Ok(None);
                            }
                        }
                    }
                    None => {
                        for row in 0..batch.rows() {
                            if !one(row)? {
                                return Ok(None);
                            }
                        }
                    }
                }
                COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
            }
            None => {
                for batch in &batches {
                    for row in batch.rows() {
                        current.iter_mut().for_each(|value| *value = None);
                        for (name, value) in row.fields() {
                            if let Some(index) = plan.fields.iter().position(|field| field == name) {
                                current[index] = Some(value);
                            }
                        }
                        // The row the evaluator reads: the stored document
                        // when it is in memory, which holds at least the
                        // fields read, and otherwise one filled from the
                        // columns.
                        let document: &Document = match row.document() {
                            Some(document) => document,
                            None => {
                                if needs_row {
                                    Self::fill_scratch_row(&mut scratch, &row, &plan.fields, &current);
                                }
                                &scratch
                            }
                        };
                        if !each(&current, document)? {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        }
        drop(each);

        // Groups come out in the order the general path produces them.
        let mut ordered: Vec<(Vec<u8>, ColumnGroup)> = groups
            .into_iter()
            .map(|group| {
                let canonical: Vec<Value> =
                    group.key.iter().map(Self::canonical_key_value).collect();
                bincode::serialize(&canonical)
                    .map(|encoded| (encoded, group))
                    .map_err(|error| OQLError::Generic {
                        message: format!("Failed to encode group key: {}", error),
                    })
            })
            .collect::<OQLResult<_>>()?;
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        if ordered.iter().any(|(_, group)| group.accumulators.iter().any(|one| one.declined)) {
            return Ok(None);
        }

        let mut documents = Vec::with_capacity(ordered.len());
        for (index, (_, group)) in ordered.into_iter().enumerate() {
            let values: Vec<Value> = group
                .accumulators
                .into_iter()
                .map(Accumulator::finish)
                .collect();
            if let Some(having) = &plan.having {
                if !self.fold_condition_holds(having, &group.key, &values)? {
                    continue;
                }
            }
            let mut row = crate::document::Fields::with_capacity_and_hasher(plan.outputs.len(), Default::default());
            for (name, output) in &plan.outputs {
                let value = match output {
                    FoldOutput::Key(position) => group.key[*position].clone(),
                    FoldOutput::Aggregate(position) => values[*position].clone(),
                };
                row.insert(name.clone(), value);
            }
            documents.push(match &shape {
                Shape::Terminal(function) => Document::with_id(
                    format!("{function}_result"),
                    "aggregate".to_string(),
                    row,
                ),
                Shape::Select => Document::with_id(
                    "aggregation_result".to_string(),
                    "aggregation".to_string(),
                    row,
                ),
                Shape::Grouped => Document::with_id(format!("group_{index}"), "group".to_string(), row),
            });
        }
        COLUMN_FOLDS_RUN.with(|count| count.set(count.get() + 1));
        for operation in &rest[consumed..] {
            // No groups means no group rows to shape or filter; see the
            // same rule in `execute_general_query`.
            if matches!(shape, Shape::Grouped)
                && documents.is_empty()
                && matches!(operation, Operation::Select(_) | Operation::Having(_))
            {
                continue;
            }
            documents = self.apply_operation(documents, operation, &query.collection)?;
        }
        Ok(Some(documents))
    }

    /// Split leading `where` operations into the part storage evaluates and
    /// the part left to the evaluator. Each conjunct goes to storage when
    /// storage gives the same answer as the evaluator, and stays behind
    /// otherwise.
    fn split_storage_filters(
        collection: &str,
        schema: &Schema,
        leading: &[Operation],
    ) -> (Vec<ScanPredicate>, Vec<Condition>) {
        fn conjuncts<'a>(condition: &'a Condition, parts: &mut Vec<&'a Condition>) {
            match condition {
                Condition::And(left, right) => {
                    conjuncts(left, parts);
                    conjuncts(right, parts);
                }
                other => parts.push(other),
            }
        }
        fn predicate(condition: &Condition) -> Option<ScanPredicate> {
            Some(match condition {
                Condition::Comparison {
                    left: Expression::FieldAccess(FieldAccess { path }),
                    operator,
                    right: Expression::Literal(literal),
                } if path.len() == 1 => ScanPredicate::Comparison {
                    field: path[0].clone(),
                    operator: operator.clone(),
                    value: match literal {
                        Literal::String(value) => Value::String(value.clone().into()),
                        Literal::Integer(value) => Value::Integer(*value),
                        Literal::Float(value) => Value::Float(*value),
                        Literal::Boolean(value) => Value::Boolean(*value),
                        Literal::Null => Value::Null,
                        Literal::Timestamp(value) => Value::DateTime(*value),
                    },
                },
                Condition::And(left, right) => {
                    ScanPredicate::And(Box::new(predicate(left)?), Box::new(predicate(right)?))
                }
                Condition::Or(left, right) => {
                    ScanPredicate::Or(Box::new(predicate(left)?), Box::new(predicate(right)?))
                }
                _ => return None,
            })
        }
        // Storage compares stored values with the literal as given, so the
        // two must be of one plain type. A reference compared with an id, or
        // anything compared with null, has meaning only the evaluator knows.
        fn plainly_typed(predicate: &ScanPredicate, schema: &Schema) -> bool {
            match predicate {
                ScanPredicate::Comparison { field, value, .. } => {
                    if DocumentSystemField::from_name(field).is_some() {
                        return false;
                    }
                    let mut declared = schema.fields.get(field);
                    while let Some(FieldType::Optional(inner)) = declared {
                        declared = Some(inner);
                    }
                    matches!(
                        (declared, value),
                        (Some(FieldType::String), Value::String(_))
                            | (Some(FieldType::Integer), Value::Integer(_))
                            | (Some(FieldType::Float), Value::Float(_))
                            | (Some(FieldType::Boolean), Value::Boolean(_))
                            | (Some(FieldType::DateTime), Value::DateTime(_))
                    )
                }
                ScanPredicate::And(left, right) | ScanPredicate::Or(left, right) => {
                    plainly_typed(left, schema) && plainly_typed(right, schema)
                }
            }
        }
        let mut filters = Vec::new();
        let mut residual = Vec::new();
        for operation in leading {
            let Operation::Where(block) = operation else {
                continue;
            };
            let mut parts = Vec::new();
            conjuncts(&block.condition, &mut parts);
            for part in parts {
                let pushed = Self::is_pipeline_safe_condition(part, None)
                    .then(|| {
                        Self::normalize_pipeline_literals(
                            &OQLQuery {
                                collection: collection.to_string(),
                                operations: vec![Operation::Where(WhereBlock {
                                    condition: part.clone(),
                                })], ..Default::default()
                            },
                            schema,
                        )
                    })
                    .flatten()
                    .and_then(|typed| match typed.operations.first() {
                        Some(Operation::Where(block)) => predicate(&block.condition),
                        _ => None,
                    })
                    .filter(|filter| plainly_typed(filter, schema));
                match pushed {
                    Some(filter) => filters.push(filter),
                    None => residual.push(part.clone()),
                }
            }
        }
        (filters, residual)
    }

    /// Answer `where { .. }.select { .. }` by shaping each stored row
    /// straight into its result row, without first building a row of the
    /// fields the query reads.
    ///
    /// The filters are split as in [`Self::aggregate_from_columns`] and the
    /// `select` is evaluated by the general evaluator, so the rows are the
    /// ones the general path returns. `None` leaves the query to it.
    fn select_from_columns(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            return Ok(None);
        }
        let leading = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        let [Operation::Select(select), after @ ..] = &query.operations[leading..] else {
            return Ok(None);
        };
        // A `select` of aggregates summarises its rows; that is a fold.
        if select
            .fields
            .iter()
            .any(|field| Self::expression_contains_aggregate(&field.expression))
        {
            return Ok(None);
        }
        let Some(schema) = self.schema_of(&query.collection)? else {
            return Ok(None);
        };
        // Every field read is named, so a stored document, which holds more
        // than a projected row would, answers alike.
        let Some(read) = self.fields_read_by(query) else {
            return Ok(None);
        };
        if self.store.has_pending_writes()? {
            return Ok(None);
        }
        let (filters, residual) =
            Self::split_storage_filters(&query.collection, &schema, &query.operations[..leading]);
        let fields: Vec<String> = read
            .into_iter()
            .filter(|name| {
                schema.fields.contains_key(name) && DocumentSystemField::from_name(name).is_none()
            })
            .collect();
        let Some(batches) =
            self.store
                .scan_projected_batches(&query.collection, &filters, &fields, 4096)?
        else {
            return Ok(None);
        };

        let mut documents = Vec::new();
        let mut current: Vec<Option<ProjectedValueRef<'_>>> = vec![None; fields.len()];
        let mut scratch =
            Document::with_id(String::new(), query.collection.clone(), crate::document::Fields::default());
        for batch in &batches {
            'rows: for row in batch.rows() {
                let document: &Document = match row.document() {
                    Some(document) => document,
                    None => {
                        current.iter_mut().for_each(|value| *value = None);
                        for (name, value) in row.fields() {
                            if let Some(index) = fields.iter().position(|field| field == name) {
                                current[index] = Some(value);
                            }
                        }
                        Self::fill_scratch_row(&mut scratch, &row, &fields, &current);
                        &scratch
                    }
                };
                for condition in &residual {
                    if !self.evaluate_condition(document, condition)? {
                        continue 'rows;
                    }
                }
                let shaped = self.select_row(document, select)?;
                documents.push(document.with_projected_fields(shaped));
            }
        }
        COLUMN_FOLDS_RUN.with(|count| count.set(count.get() + 1));
        for operation in after {
            documents = self.apply_operation(documents, operation, &query.collection)?;
        }
        Ok(Some(documents))
    }

    /// Compute a group key or an aggregate's input for one row.
    fn fold_input(
        &self,
        input: &RowInput,
        document: &Document,
        current: &[Option<ProjectedValueRef<'_>>],
        memos: &mut [HashMap<ObjRef, usize>],
        remembered: &mut Vec<Value>,
    ) -> OQLResult<Held> {
        match input {
            RowInput::Rows | RowInput::Slot(_) | RowInput::Outer(_) | RowInput::Itself => {
                Ok(Held::Owned(Value::Null))
            }
            RowInput::Path(path) => self.get_field_value(document, path).map(Held::Owned),
            RowInput::Expression(expression) => {
                self.evaluate_expression(document, expression).map(Held::Owned)
            }
            RowInput::Through { slot, memo, path } => {
                let reference = match current[*slot] {
                    Some(ProjectedValueRef::Reference(reference)) => reference,
                    Some(ProjectedValueRef::Value(Value::Reference(reference))) => *reference,
                    _ => return self.get_field_value(document, path).map(Held::Owned),
                };
                if let Some(index) = memos[*memo].get(&reference) {
                    return Ok(Held::Remembered(*index));
                }
                remembered.push(self.get_field_value(document, path)?);
                memos[*memo].insert(reference, remembered.len() - 1);
                Ok(Held::Remembered(remembered.len() - 1))
            }
        }
    }

    /// The fields of a row that the evaluator reads for `plan`, when they
    /// are all it needs of the row: stored values it computes from, and
    /// references it follows. `None` when it may need more.
    fn fields_evaluated(&self, plan: &FoldPlan, schema: &Schema) -> Option<Vec<String>> {
        if !plan.residual.is_empty() {
            return None;
        }
        let mut read = Vec::new();
        for condition in plan.aggregates.iter().flat_map(|aggregate| &aggregate.filters) {
            if !self.tests_fields(condition, schema, &mut read) {
                return None;
            }
        }
        let inputs = plan.keys.iter().chain(plan.aggregates.iter().map(|aggregate| &aggregate.input));
        for input in inputs {
            match input {
                RowInput::Rows | RowInput::Slot(_) | RowInput::Itself => {}
                RowInput::Through { slot, .. } => read.push(plan.fields[*slot].clone()),
                RowInput::Expression(expression) => {
                    if !self.computes_from_fields(expression, schema, &mut read) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        read.sort();
        read.dedup();
        Some(read)
    }

    /// Whether `condition` needs nothing of its row but the values of
    /// fields, which are added to `read`.
    fn tests_fields(&self, condition: &Condition, schema: &Schema, read: &mut Vec<String>) -> bool {
        match condition {
            Condition::Comparison { left, right, .. } => {
                self.computes_from_fields(left, schema, read) && self.computes_from_fields(right, schema, read)
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                self.tests_fields(left, schema, read) && self.tests_fields(right, schema, read)
            }
            Condition::Not(inner) => self.tests_fields(inner, schema, read),
        }
    }

    /// Whether `expression` needs nothing of its row but the values of
    /// fields, which are added to `read`. Only forms and functions known to
    /// work from values alone are allowed: others may ask for the row's id,
    /// or look for what refers to it.
    fn computes_from_fields(&self, expression: &Expression, schema: &Schema, read: &mut Vec<String>) -> bool {
        const FROM_VALUES: &[&str] = &[
            "abs", "add_days", "add_hours", "ceil", "coalesce", "day", "floor", "format_date",
            "hour", "length", "lower", "minute", "month", "round", "second", "substring", "trim",
            "upper", "weekday", "year",
        ];
        match expression {
            Expression::Literal(_) => true,
            Expression::FieldAccess(FieldAccess { path }) => match path.as_slice() {
                [name] if schema.fields.contains_key(name) && DocumentSystemField::from_name(name).is_none() => {
                    read.push(name.clone());
                    true
                }
                _ => false,
            },
            Expression::FunctionCall { name, args } => {
                FROM_VALUES.contains(&name.as_str())
                    && self.functions.get_user_function(name).is_none()
                    && args.iter().all(|argument| self.computes_from_fields(argument, schema, read))
            }
            Expression::BinaryOp { left, right, .. } => {
                self.computes_from_fields(left, schema, read) && self.computes_from_fields(right, schema, read)
            }
            _ => false,
        }
    }

    /// Make `scratch` the row a projected scan would have built for `row`,
    /// reusing its map, its keys and its string buffers.
    fn fill_scratch_row(
        scratch: &mut Document,
        row: &ProjectedRowRef<'_>,
        names: &[String],
        current: &[Option<ProjectedValueRef<'_>>],
    ) {
        scratch.id.clear();
        scratch.id.push_str(row.id());
        scratch.created_at = row.created_at();
        scratch.updated_at = row.updated_at();
        scratch.version = row.version();
        for (name, value) in names.iter().zip(current) {
            match value {
                Some(value) => match scratch.fields.get_mut(name) {
                    Some(held) => match (held, *value) {
                        (Value::String(text), ProjectedValueRef::String(new)) => {
                            *text = new.into();
                        }
                        (held, value) => *held = value.to_owned(),
                    },
                    None => {
                        scratch.fields.insert(name.clone(), ProjectedValueRef::to_owned(*value));
                    }
                },
                None => {
                    scratch.fields.remove(name);
                }
            }
        }
    }

    /// Classify one `select` entry as a group key or an aggregate, with the
    /// name it takes in the result.
    fn fold_output(
        plan: &mut FoldPlan,
        schema: &Schema,
        entry: &crate::parser::SelectField,
        grouped: bool,
    ) -> Option<(String, FoldOutput)> {
        match &entry.expression {
            Expression::FieldAccess(FieldAccess { path }) if path.len() == 1 => {
                if !grouped {
                    return None;
                }
                let position = plan.key_named(&path[0])?;
                Some((
                    entry.alias.clone().unwrap_or_else(|| path[0].clone()),
                    FoldOutput::Key(position),
                ))
            }
            expression => {
                let position = Self::fold_aggregate(plan, schema, expression)?;
                let name = match (&entry.alias, expression) {
                    (Some(alias), _) => alias.clone(),
                    (None, Expression::FunctionCall { name, .. }) => name.clone(),
                    (None, _) => "computed".to_string(),
                };
                Some((name, FoldOutput::Aggregate(position)))
            }
        }
    }

    /// Add `expression` to the plan when it is one aggregate over the rows
    /// in hand: `sum(.total)`, `count()`, `avg(.qty * .price)`, or
    /// `where { .tier == "gold" }.count()`.
    fn fold_aggregate(
        plan: &mut FoldPlan,
        schema: &Schema,
        expression: &Expression,
    ) -> Option<usize> {
        let aggregate = match expression {
            Expression::FunctionCall { name, args } if plan.statistics.contains(&name.as_str()) => {
                // One plain field declared a number: a row holds a number
                // there or nothing, which is all the definition skips.
                let [Expression::FieldAccess(FieldAccess { path })] = args.as_slice() else {
                    return None;
                };
                let [field] = path.as_slice() else {
                    return None;
                };
                let mut declared = schema.fields.get(field);
                while let Some(FieldType::Optional(inner)) = declared {
                    declared = Some(inner);
                }
                if !matches!(declared, Some(FieldType::Integer | FieldType::Float)) {
                    return None;
                }
                let &(_, whole, root) = STATISTICS.iter().find(|(known, _, _)| known == name)?;
                FoldAggregate {
                    kind: AggregateKind::Spread { whole, root },
                    input: plan.input(schema, path)?,
                    filters: Vec::new(),
                }
            }
            Expression::FunctionCall { name, args } => {
                let input = match Self::aggregate_input(name, args).ok()?? {
                    AggregateInput::AllRows => RowInput::Rows,
                    AggregateInput::Path(path) => plan.input(schema, &path)?,
                    AggregateInput::Expression(inner) => {
                        if Self::expression_contains_aggregate(&inner) {
                            return None;
                        }
                        RowInput::Expression(inner)
                    }
                };
                FoldAggregate {
                    kind: AggregateKind::named(name, matches!(input, RowInput::Rows))?,
                    input,
                    filters: Vec::new(),
                }
            }
            Expression::CollectionExpression { source, operations }
                if matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::CURRENT_ROWS) =>
            {
                let (terminal, before) = operations.split_last()?;
                let mut filters = Vec::with_capacity(before.len());
                for operation in before {
                    match operation {
                        Operation::Where(block) if Self::is_fold_filter(&block.condition) => {
                            filters.push(block.condition.clone())
                        }
                        _ => return None,
                    }
                }
                let (kind, input) = match terminal {
                    Operation::Count => (AggregateKind::Rows, RowInput::Rows),
                    Operation::Sum(field) => (AggregateKind::Sum, plan.input(schema, &field.path)?),
                    Operation::Avg(field) => (AggregateKind::Avg, plan.input(schema, &field.path)?),
                    Operation::Min(field) => (AggregateKind::Min, plan.input(schema, &field.path)?),
                    Operation::Max(field) => (AggregateKind::Max, plan.input(schema, &field.path)?),
                    _ => return None,
                };
                FoldAggregate {
                    kind,
                    input,
                    filters,
                }
            }
            _ => return None,
        };
        plan.aggregates.push(aggregate);
        Some(plan.aggregates.len() - 1)
    }

    /// A `having` condition over keys, aggregates and literals.
    fn fold_condition(
        &self,
        plan: &mut FoldPlan,
        schema: &Schema,
        condition: &Condition,
    ) -> Option<FoldCondition> {
        let operand = |expression: &Expression, plan: &mut FoldPlan| match expression {
            Expression::Literal(literal) => Some(FoldOperand::Literal(self.literal_to_value(literal))),
            Expression::FieldAccess(FieldAccess { path }) if path.len() == 1 => {
                plan.key_named(&path[0]).map(FoldOperand::Key)
            }
            other => Self::fold_aggregate(plan, schema, other).map(FoldOperand::Aggregate),
        };
        Some(match condition {
            Condition::Comparison {
                left,
                operator,
                right,
            } => {
                let left = operand(left, plan)?;
                let right = operand(right, plan)?;
                FoldCondition::Compare(left, operator.clone(), right)
            }
            Condition::And(left, right) => FoldCondition::And(
                Box::new(self.fold_condition(plan, schema, left)?),
                Box::new(self.fold_condition(plan, schema, right)?),
            ),
            Condition::Or(left, right) => FoldCondition::Or(
                Box::new(self.fold_condition(plan, schema, left)?),
                Box::new(self.fold_condition(plan, schema, right)?),
            ),
            Condition::Not(inner) => {
                FoldCondition::Not(Box::new(self.fold_condition(plan, schema, inner)?))
            }
        })
    }

    fn fold_condition_holds(
        &self,
        condition: &FoldCondition,
        key: &[Value],
        aggregates: &[Value],
    ) -> OQLResult<bool> {
        let value = |operand: &FoldOperand| match operand {
            FoldOperand::Key(position) => key[*position].clone(),
            FoldOperand::Aggregate(position) => aggregates[*position].clone(),
            FoldOperand::Literal(value) => value.clone(),
        };
        match condition {
            FoldCondition::Compare(left, operator, right) => {
                self.compare_values(&value(left), operator, &value(right))
            }
            FoldCondition::And(left, right) => Ok(self.fold_condition_holds(left, key, aggregates)?
                && self.fold_condition_holds(right, key, aggregates)?),
            FoldCondition::Or(left, right) => Ok(self.fold_condition_holds(left, key, aggregates)?
                || self.fold_condition_holds(right, key, aggregates)?),
            FoldCondition::Not(inner) => Ok(!self.fold_condition_holds(inner, key, aggregates)?),
        }
    }

    /// Source the rows of a query whose leading filter tests a field of a
    /// referenced document, by starting from the documents that pass the
    /// test and following the relationship back.
    ///
    /// `orders.where { .customer.country == "NG" }` reads the customers in
    /// that country and then their orders, instead of every order. The rows
    /// returned are a superset of the filter's answer, in the order a scan
    /// yields them (by id), so the query then runs on them unchanged. `None`
    /// when the shape does not apply or too many documents pass the test for
    /// this to be cheaper than a scan.
    fn rows_through_reference(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        if query.operations.iter().any(|operation| {
            matches!(
                operation,
                Operation::Insert(_)
                    | Operation::InsertMany(_)
                    | Operation::InsertFrom(_)
                    | Operation::Upsert(_)
                    | Operation::Update(_)
                    | Operation::Delete
                    | Operation::FunctionDef(_)
                    | Operation::Explain
            )
        }) {
            return Ok(None);
        }
        // Every conjunct of the leading filters must hold for a row to
        // survive, so any one of them may choose where to start.
        fn conjuncts<'a>(condition: &'a Condition, parts: &mut Vec<&'a Condition>) {
            match condition {
                Condition::And(left, right) => {
                    conjuncts(left, parts);
                    conjuncts(right, parts);
                }
                other => parts.push(other),
            }
        }
        let mut parts = Vec::new();
        for operation in &query.operations {
            let Operation::Where(block) = operation else {
                break;
            };
            conjuncts(&block.condition, &mut parts);
        }
        let Some(schema) = self.schema_of(&query.collection)? else {
            return Ok(None);
        };
        let mut chosen = None;
        for part in parts {
            let Condition::Comparison {
                left: Expression::FieldAccess(FieldAccess { path }),
                operator: ComparisonOperator::Equal,
                right: Expression::Literal(literal),
            } = part
            else {
                continue;
            };
            if path.len() != 2 || matches!(literal, Literal::Null) {
                continue;
            }
            let mut declared = schema.fields.get(&path[0]);
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            let Some(FieldType::Reference(reference)) = declared else {
                continue;
            };
            let Some(target) = self.schema_of(&reference.target_schema)? else {
                continue;
            };
            let mut tested = target.fields.get(&path[1]);
            while let Some(FieldType::Optional(inner)) = tested {
                tested = Some(inner);
            }
            if matches!(
                tested,
                Some(
                    FieldType::String
                        | FieldType::Integer
                        | FieldType::Float
                        | FieldType::Boolean
                        | FieldType::DateTime
                )
            ) && DocumentSystemField::from_name(&path[1]).is_none()
            {
                chosen = Some((path, part, reference.target_schema.clone()));
                break;
            }
        }
        let Some((path, test, target)) = chosen else {
            return Ok(None);
        };
        if self.store.has_pending_writes()? {
            return Ok(None);
        }

        // The documents that pass the test, asked as an ordinary query so the
        // comparison means exactly what it means in the filter.
        let Condition::Comparison { operator, right, .. } = test else {
            return Ok(None);
        };
        let matching = self.execute_query(&OQLQuery {
            collection: target.clone(),
            operations: vec![
                Operation::Where(crate::parser::WhereBlock {
                    condition: Condition::Comparison {
                        left: Expression::FieldAccess(FieldAccess {
                            path: vec![path[1].clone()],
                        }),
                        operator: operator.clone(),
                        right: right.clone(),
                    },
                }),
                Operation::Select(SelectBlock {
                    fields: vec![crate::parser::SelectField {
                        alias: None,
                        expression: Expression::FieldAccess(FieldAccess {
                            path: vec!["id".to_string()],
                        }),
                    }],
                }),
            ], ..Default::default()
        })?;
        // Following the relationship costs more per row than scanning, so it
        // pays only when the test keeps a minority of the documents.
        let total = match self.store.collection_len(&target)? {
            Some(total) => total,
            None => {
                let total = self.execute_query(&OQLQuery {
                    collection: target.clone(),
                    operations: vec![Operation::Count], ..Default::default()
                })?;
                match total.first().and_then(|row| row.get_field("count")) {
                    Some(Value::Integer(count)) => *count as usize,
                    _ => return Ok(None),
                }
            }
        };
        if matching.len().saturating_mul(4) > total {
            return Ok(None);
        }

        let fields = self.fields_read_by(query);
        let mut related = Vec::new();
        for document in &matching {
            let Some(Value::String(id)) = document.get_field("id") else {
                return Ok(None);
            };
            related.extend(self.store.scan_referencing_documents_shared(
                &target,
                &id.clone().into(),
                Some(&query.collection),
                Some(&path[0]),
            )?);
        }
        // A scan yields rows by id, each once.
        related.sort_by(|left, right| left.id.cmp(&right.id));
        related.dedup_by(|left, right| left.id == right.id);
        // The leading filters run again on what is returned. Running them
        // here first, against the stored documents, means only rows that
        // pass are copied.
        let leading: Vec<&Condition> = query
            .operations
            .iter()
            .map_while(|operation| match operation {
                Operation::Where(block) => Some(&block.condition),
                _ => None,
            })
            .collect();
        // The chosen test holds for every row reached through a document
        // that passed it, so it is not asked again here.
        let mut remaining = Vec::new();
        for condition in &leading {
            conjuncts(condition, &mut remaining);
        }
        remaining.retain(|part| !std::ptr::eq(*part, test));
        let mut passing = Vec::with_capacity(related.len());
        'documents: for document in &related {
            for condition in &remaining {
                if !self.evaluate_condition(document, condition)? {
                    continue 'documents;
                }
            }
            passing.push(document);
        }
        // `sort { .. }.limit(n)` straight after the filters keeps `n` of
        // these rows. Choosing them here, by the fields the sort names,
        // means only they are copied. They stay in order of id; the sort
        // itself still runs on them.
        if let (Some(Operation::Sort(sort)), Some(keep)) = (
            query.operations.get(leading.len()),
            Self::rows_kept_after_sort(&query.operations, leading.len()),
        ) {
            let plain = sort.fields.iter().all(|field| {
                matches!(&field.expression, Expression::FieldAccess(access) if access.path.len() == 1)
            });
            if plain && keep < passing.len() && COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
                // Rows are compared where they lie; most pairs are settled
                // by the first key, so nothing is worked out ahead of need.
                let mut kept: Vec<usize> = (0..passing.len()).collect();
                if keep == 0 {
                    kept.clear();
                } else {
                    kept.select_nth_unstable_by(keep - 1, |left, right| {
                        self.compare_stored_rows(sort, passing[*left], passing[*right])
                            .then(left.cmp(right))
                    });
                    kept.truncate(keep);
                }
                kept.sort_unstable();
                passing = kept.into_iter().map(|position| passing[position]).collect();
            }
        }
        let mut rows = Vec::with_capacity(passing.len());
        for document in passing {
            rows.push(match &fields {
                None => document.as_ref().clone(),
                Some(fields) => document.with_projected_fields(
                    fields
                        .iter()
                        .filter_map(|name| {
                            document
                                .fields
                                .get_key_value(name)
                                .map(|(name, value)| (name.clone(), value.clone()))
                        })
                        .collect(),
                ),
            });
        }
        Ok(Some(rows))
    }

    /// Give a leading `matches(.field, "^prefix..")` the range of text it
    /// can match.
    ///
    /// A pattern anchored at the start matches only text beginning with a
    /// known prefix, which is a range of the field: from the prefix up to
    /// the next one. Stating that range beside the pattern changes no
    /// answer, and lets storage or an index on the field leave out every
    /// row outside it. `None` when no leading pattern gives one.
    fn pattern_ranges(&self, query: &OQLQuery) -> OQLResult<Option<OQLQuery>> {
        let Some(Operation::Where(block)) = query.operations.first() else {
            return Ok(None);
        };
        fn conjuncts<'a>(condition: &'a Condition, parts: &mut Vec<&'a Condition>) {
            match condition {
                Condition::And(left, right) => {
                    conjuncts(left, parts);
                    conjuncts(right, parts);
                }
                other => parts.push(other),
            }
        }
        let mut parts = Vec::new();
        conjuncts(&block.condition, &mut parts);
        let mut ranges = Vec::new();
        let mut schema = None;
        for part in &parts {
            let Condition::Comparison {
                left: Expression::FunctionCall { name, args },
                operator: ComparisonOperator::Equal,
                right: Expression::Literal(Literal::Boolean(true)),
            } = part
            else {
                continue;
            };
            let (
                "matches",
                [Expression::FieldAccess(field), Expression::Literal(Literal::String(pattern))],
            ) = (name.as_str(), args.as_slice())
            else {
                continue;
            };
            if field.path.len() != 1 {
                continue;
            }
            if schema.is_none() {
                schema = self.schema_of(&query.collection)?;
            }
            // Only text has a prefix; anything else matches nothing anyway.
            let mut declared = schema
                .as_ref()
                .and_then(|schema| schema.fields.get(&field.path[0]));
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            if !matches!(declared, Some(FieldType::String))
                || DocumentSystemField::from_name(&field.path[0]).is_some()
            {
                continue;
            }
            let Some(prefix) = crate::functions::required_prefix(pattern) else {
                continue;
            };
            let bound = |operator: ComparisonOperator, text: String| Condition::Comparison {
                left: Expression::FieldAccess(field.clone()),
                operator,
                right: Expression::Literal(Literal::String(text)),
            };
            if let Some(after) = crate::functions::after_prefix(&prefix) {
                ranges.push(bound(ComparisonOperator::LessThan, after));
            }
            ranges.push(bound(ComparisonOperator::GreaterEqual, prefix));
        }
        if ranges.is_empty() {
            return Ok(None);
        }
        let condition = ranges
            .into_iter()
            .fold(block.condition.clone(), |rest, range| {
                Condition::And(Box::new(range), Box::new(rest))
            });
        let mut operations = query.operations.clone();
        operations[0] = Operation::Where(WhereBlock { condition });
        Ok(Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        }))
    }

    /// Move a `limit`, an `offset`, or a `sort` on fields the `select`
    /// passes through unchanged, from after a `select` to before it.
    ///
    /// `projects.select { id, team: .assignments.count() }.sort { .id.asc }.limit(10)`
    /// is the same ten rows as sorting and limiting first, and then only
    /// ten rows are shaped instead of all of them. `None` when nothing moves.
    fn limit_before_select(query: &OQLQuery) -> Option<OQLQuery> {
        // Every move below is of a select or a sort past a limit or an
        // offset, so without either there is nothing to copy the query for.
        if CallFrame::any_active()
            || !query
                .operations
                .iter()
                .any(|operation| matches!(operation, Operation::Limit(_) | Operation::Offset(_)))
        {
            return None;
        }
        let mut operations = query.operations.clone();
        let mut moved = false;
        // A select that gives one row per row, in the same order.
        let row_for_row = |operations: &[Operation], at: usize| match &operations[at] {
            Operation::Select(block) => {
                !operations[..at].iter().any(|before| {
                    matches!(before, Operation::GroupBy(_) | Operation::PartitionBy(_))
                }) && !block.fields.iter().any(|field| {
                    Self::expression_contains_aggregate(&field.expression)
                        || Self::expression_uses_position(&field.expression)
                })
                // A select of plain fields is shaped as rows are read, which
                // is cheaper still; only one that asks a question per row
                // is worth shaping late.
                && block
                    .fields
                    .iter()
                    .any(|field| Self::expression_is_nested(&field.expression))
            }
            _ => false,
        };
        // The select hands this field on under its own name, untouched.
        let passes_through = |block: &SelectBlock, name: &str| {
            block.fields.iter().filter(|field| {
                field.alias.as_deref() == Some(name)
                    || matches!(&field.expression,
                        Expression::FieldAccess(access) if access.path.last().map(String::as_str) == Some(name))
                    || matches!(&field.expression, Expression::Identifier(bare) if bare == name)
                    || Self::is_all_fields(&field.expression)
            }).count() == 1
                && block.fields.iter().any(|field| {
                    field.alias.is_none()
                        && match &field.expression {
                            Expression::FieldAccess(access) => access.path.len() == 1 && access.path[0] == name,
                            Expression::Identifier(bare) => bare == name && !bare.starts_with('$'),
                            _ => false,
                        }
                })
        };
        // Position functions that only look back give a row the same
        // values whether or not later rows exist, so a limit can come
        // before the select that uses them, and before the `partition_by`
        // that serves it. That leaves the limit next to the sort.
        let looks_back_only = |operation: &Operation| match operation {
            Operation::PartitionBy(_) => true,
            Operation::Select(block) => {
                // An aggregate or a bare operation is over the whole
                // partition, later rows included.
                block.fields.iter().all(|field| {
                    // The rows so far are earlier rows by definition.
                    let so_far = matches!(
                        &field.expression,
                        Expression::CollectionExpression { source, .. }
                            if matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR)
                    ) && !Self::expression_calls(&field.expression, crate::parser::CURRENT_ROWS);
                    !Self::expression_contains_aggregate(&field.expression)
                        && (so_far || !Self::expression_is_nested(&field.expression))
                        && !Self::expression_calls(&field.expression, "next")
                }) && block
                    .fields
                    .iter()
                    .any(|field| Self::expression_uses_position(&field.expression))
            }
            _ => false,
        };
        let mut hop = operations.len();
        while hop > 1 {
            hop -= 1;
            let mut limit = hop;
            while limit > 0
                && matches!(operations[limit], Operation::Limit(_))
                && looks_back_only(&operations[limit - 1])
                && !operations[..limit - 1]
                    .iter()
                    .any(|before| matches!(before, Operation::GroupBy(_)))
            {
                operations.swap(limit - 1, limit);
                moved = true;
                limit -= 1;
            }
        }
        let mut at = 0;
        while at + 1 < operations.len() {
            if !row_for_row(&operations, at) {
                at += 1;
                continue;
            }
            let Operation::Select(block) = &operations[at] else {
                unreachable!("row_for_row matched a select");
            };
            let next_moves = match &operations[at + 1] {
                Operation::Limit(_) | Operation::Offset(_) => true,
                // A sort moves only together with the limit that makes
                // moving it worthwhile.
                Operation::Sort(sort) => {
                    matches!(
                        operations.get(at + 2),
                        Some(Operation::Limit(_) | Operation::Offset(_))
                    ) && sort.fields.iter().all(|field| match &field.expression {
                        Expression::FieldAccess(access) if access.path.len() == 1 => {
                            passes_through(block, &access.path[0])
                        }
                        _ => false,
                    })
                }
                _ => false,
            };
            if !next_moves {
                at += 1;
                continue;
            }
            operations.swap(at, at + 1);
            moved = true;
            at += 1;
        }
        moved.then(|| OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        })
    }

    /// Split a leading filter so the part storage can evaluate comes first.
    ///
    /// `where { .customer.country == "NG" && .total > 900 }` becomes
    /// `where { .total > 900 }.where { .customer.country == "NG" }`: the
    /// same rows, but the reference is followed only for rows that passed
    /// the cheap test. `None` when there is nothing to split.
    fn storage_filter_first(query: &OQLQuery, schema: Option<&Schema>) -> Option<OQLQuery> {
        let Some(Operation::Where(block)) = query.operations.first() else {
            return None;
        };
        fn conjuncts<'a>(condition: &'a Condition, parts: &mut Vec<&'a Condition>) {
            match condition {
                Condition::And(left, right) => {
                    conjuncts(left, parts);
                    conjuncts(right, parts);
                }
                other => parts.push(other),
            }
        }
        let mut parts = Vec::new();
        conjuncts(&block.condition, &mut parts);
        let (pushable, rest): (Vec<&Condition>, Vec<&Condition>) = parts
            .into_iter()
            .partition(|part| Self::is_pipeline_safe_condition(part, schema));
        if pushable.is_empty() || rest.is_empty() {
            return None;
        }
        let join = |parts: Vec<&Condition>| {
            parts
                .into_iter()
                .cloned()
                .reduce(|left, right| Condition::And(Box::new(left), Box::new(right)))
                .map(|condition| Operation::Where(crate::parser::WhereBlock { condition }))
        };
        let mut operations = Vec::with_capacity(query.operations.len() + 1);
        operations.extend(join(pushable));
        operations.extend(join(rest));
        operations.extend(query.operations[1..].iter().cloned());
        Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        })
    }

    /// `where { .. }.limit(n)`: a collection is read in order of id and a
    /// filter keeps that order, so the first `n` rows that pass the filter
    /// are the answer and the read can stop there. The same with
    /// `.sort { .id.asc }` written before the limit, which asks for the
    /// order the rows already have, and with `first()`, which is one row.
    /// Returns those rows and how many leading filters they already
    /// satisfy; what follows the filters still runs. `None` when the shape
    /// does not apply.
    fn first_rows_by_id(&self, query: &OQLQuery) -> OQLResult<Option<(Vec<Document>, usize)>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) || Self::reads_by_id(query) {
            return Ok(None);
        }
        let leading = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        let limit = match (query.operations.get(leading), query.operations.get(leading + 1)) {
            (Some(Operation::Limit(limit)), _) => *limit,
            (Some(Operation::First), _) => 1,
            (Some(Operation::Sort(sort)), Some(Operation::Limit(limit))) => {
                let [key] = sort.fields.as_slice() else {
                    return Ok(None);
                };
                let by_id = matches!(key.direction, crate::parser::SortDirection::Asc)
                    && matches!(&key.expression, Expression::FieldAccess(field) if field.path == ["id"]);
                if !by_id {
                    return Ok(None);
                }
                *limit
            }
            _ => return Ok(None),
        };
        if limit > 10_000 {
            return Ok(None);
        }
        let limit = &limit;
        let Some(schema) = self.schema_of(&query.collection)? else {
            return Ok(None);
        };
        let (filters, residual) =
            Self::split_storage_filters(&query.collection, &schema, &query.operations[..leading]);
        if !residual.is_empty() {
            return Ok(None);
        }
        let fields: Option<Vec<String>> = self.fields_read_by(query).map(|fields| {
            fields
                .into_iter()
                .filter(|name| schema.fields.contains_key(name))
                .collect()
        });
        Ok(self
            .store
            .scan_first_documents(&query.collection, &filters, fields.as_deref(), *limit as usize)?
            .map(|rows| (rows, leading)))
    }

    /// Fetch the root rows of a general query through the physical pipeline.
    ///
    /// The pipeline evaluates simple filters inside storage, picks an index
    /// when one fits, and decodes only requested fields. A general query can
    /// use all of that for its first step even though the rest of it (a
    /// grouping, a nested projection) runs here. Returns the rows and how
    /// many leading operations they already satisfy.
    fn pipeline_prefix(&self, query: &OQLQuery) -> OQLResult<Option<(PhysicalPlan, usize)>> {
        let schema = self.schema_of(&query.collection)?;
        let leading: Vec<Operation> = query
            .operations
            .iter()
            .take_while(|operation| {
                matches!(operation, Operation::Where(block) if Self::is_pipeline_safe_condition(&block.condition, schema.as_deref()))
            })
            .cloned()
            .collect();
        // With no filter to push down, the direct projected scan is already
        // the cheapest way to read the rows.
        if leading.is_empty() {
            return Ok(None);
        }
        let fields = self.fields_read_by(query);
        if self.store.has_pending_writes()? {
            return Ok(None);
        }
        let Some(schema) = schema else {
            return Ok(None);
        };

        let applied = leading.len();
        let mut operations = leading;
        if let Some(fields) = fields {
            // Names that are not stored fields (a relationship, a name from
            // a nested scope) have nothing to decode.
            let mut stored: Vec<String> = fields
                .into_iter()
                .filter(|name| schema.fields.contains_key(name))
                .collect();
            if stored.is_empty() {
                stored.push("id".to_string());
            }
            stored.sort();
            operations.push(Operation::Select(SelectBlock {
                fields: stored
                    .into_iter()
                    .map(|name| crate::parser::SelectField {
                        alias: None,
                        expression: Expression::FieldAccess(FieldAccess { path: vec![name] }),
                    })
                    .collect(),
            }));
        }
        let prefix = OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        };
        // Every row that passes is fetched here; nothing bounds the read.
        // The planner has no statistics, so judge selectivity by shape: a
        // range usually narrows to a small part of the collection, while an
        // equality alone (a status, a flag) often keeps most of it, and
        // fetching most of a collection through an index is slower than
        // scanning it.
        fn has_range(condition: &Condition) -> bool {
            match condition {
                Condition::Comparison { operator, .. } => matches!(
                    operator,
                    ComparisonOperator::LessThan
                        | ComparisonOperator::LessEqual
                        | ComparisonOperator::GreaterThan
                        | ComparisonOperator::GreaterEqual
                ),
                Condition::And(left, right) | Condition::Or(left, right) => {
                    has_range(left) || has_range(right)
                }
                Condition::Not(inner) => has_range(inner),
            }
        }
        let narrowing = prefix.operations.iter().any(|operation| {
            matches!(operation, Operation::Where(block) if has_range(&block.condition))
        });
        let Some(plan) = self.plan_read_with(&prefix, &schema, narrowing)? else {
            return Ok(None);
        };
        Ok(Some((plan, applied)))
    }

    /// Plan a read made only of pipeline-safe operations.
    /// [`Self::plan_read`] for a query read in index order, with whether the
    /// plan sorts for itself. A plan is a function of the query, the schema
    /// and the indexes there are, so one made lately for the same three is
    /// used again.
    fn plan_for_index_order(
        &self,
        query: &OQLQuery,
        schema: &Arc<Schema>,
    ) -> OQLResult<Option<(Arc<PhysicalPlan>, bool)>> {
        let indexes = self.store.list_scalar_indexes(None)?;
        let answer = |remembered: &RememberedPlan| {
            remembered.plan.clone().map(|plan| (plan, remembered.sorts_itself))
        };
        if let Ok(plans) = self.plans.lock() {
            if let Some(remembered) = plans.iter().find(|remembered| {
                remembered.query == *query
                    && remembered.indexes == indexes
                    && (Arc::ptr_eq(&remembered.schema, schema) || *remembered.schema == **schema)
            }) {
                return Ok(answer(remembered));
            }
        }
        PLANS_MADE.with(|made| made.set(made.get() + 1));
        let plan = self.plan_read(query, schema)?.map(Arc::new);
        let sorts_itself = plan.as_ref().is_some_and(|plan| {
            plan.root
                .explain()
                .lines()
                .any(|line| line.trim_start().starts_with("Sort"))
        });
        let remembered = RememberedPlan {
            query: query.clone(),
            schema: schema.clone(),
            indexes,
            plan,
            sorts_itself,
        };
        let result = answer(&remembered);
        // Kept only when the indexes are still the ones it was made for:
        // one made while they changed would be good for neither.
        if self.store.list_scalar_indexes(None)? == remembered.indexes {
            if let Ok(mut plans) = self.plans.lock() {
                if plans.len() >= PLANS_REMEMBERED {
                    plans.remove(0);
                }
                plans.push(remembered);
            }
        }
        Ok(result)
    }

    fn plan_read(&self, query: &OQLQuery, schema: &Schema) -> OQLResult<Option<PhysicalPlan>> {
        self.plan_read_with(query, schema, true)
    }

    fn plan_read_with(
        &self,
        query: &OQLQuery,
        schema: &Schema,
        offer_indexes: bool,
    ) -> OQLResult<Option<PhysicalPlan>> {
        let Some(query) = Self::normalize_pipeline_literals(query, schema) else {
            return Ok(None);
        };
        let registry = SchemaRegistry::new();
        registry.register(schema.clone())?;
        let Ok(logical) = LogicalPlanner::with_schema_registry(registry).plan(&query) else {
            return Ok(None);
        };
        let planner = if offer_indexes {
            PhysicalPlanner::new().with_storage_catalog(self.store.as_ref())?
        } else {
            PhysicalPlanner::new().with_storage_scan_only(self.store.as_ref())
        };
        let plan = planner.plan(&logical)?;
        Ok(Self::can_read(&query, &plan).then_some(plan))
    }

    /// Whether a plan can be run for this query. A scan tests only a row's
    /// own fields, so a filter on a field of an object the row holds needs a
    /// plan that starts from an index.
    fn can_read(query: &OQLQuery, plan: &PhysicalPlan) -> bool {
        fn goes_into_an_object(condition: &Condition) -> bool {
            match condition {
                Condition::Comparison { left: Expression::FieldAccess(field), .. } => field.path.len() > 1,
                Condition::Comparison { .. } => false,
                Condition::And(left, right) | Condition::Or(left, right) => {
                    goes_into_an_object(left) || goes_into_an_object(right)
                }
                Condition::Not(inner) => goes_into_an_object(inner),
            }
        }
        Self::contains_native_index_scan(&plan.root)
            || !query.operations.iter().any(|operation| {
                matches!(operation, Operation::Where(block) if goes_into_an_object(&block.condition))
            })
    }

    /// `sort { .a.desc, .b.asc }.limit(n)` when an index supplies `.a` in
    /// order: take the first `n` rows in index order, then settle the rows
    /// that tie on the last `.a` value by the remaining keys. This reads
    /// about `n` rows instead of every row that passes the filter.
    ///
    /// A sort keeps the order of a scan among the rows it finds equal, so
    /// a sort on `.a` alone has a last key too: the id. The rows that tie
    /// on the last `.a` value are settled by it, and so are the rows the
    /// index gave together for any other value.
    fn tie_broken_top_k(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        if Self::reads_by_id(query) {
            return Ok(None);
        }
        // `sort {..}.select {..}.limit(n)` takes the same rows as with the
        // limit before the select.
        let limited = Self::limit_before_select(query);
        let query = limited.as_ref().unwrap_or(query);
        let Some(sort_at) = query
            .operations
            .iter()
            .position(|operation| matches!(operation, Operation::Sort(_)))
        else {
            return Ok(None);
        };
        let (Some(Operation::Sort(sort)), Some(Operation::Limit(limit))) = (
            query.operations.get(sort_at),
            query.operations.get(sort_at + 1),
        ) else {
            return Ok(None);
        };
        let filters = &query.operations[..sort_at];
        let schema = self.schema_of(&query.collection)?;
        if sort.fields.is_empty()
            || query
                .operations
                .iter()
                .any(|operation| matches!(operation, Operation::Explain))
            || *limit == 0
            || *limit > 10_000
            || !filters.iter().all(|operation| {
                matches!(operation, Operation::Where(block) if Self::is_pipeline_safe_condition(&block.condition, schema.as_deref()))
            })
        {
            return Ok(None);
        }
        let Expression::FieldAccess(leading_key) = &sort.fields[0].expression else {
            return Ok(None);
        };
        if leading_key.path.len() != 1 || self.store.has_pending_writes()? {
            return Ok(None);
        }
        let Some(schema) = schema else {
            return Ok(None);
        };

        // Only worth doing when the index really supplies the order.
        let mut first_rows = filters.to_vec();
        first_rows.push(Operation::Sort(SortBlock {
            fields: vec![sort.fields[0].clone()],
        }));
        // One row more than asked for shows whether the last place is
        // contested.
        first_rows.push(Operation::Limit(*limit + 1));
        let Some((plan, sorts_itself)) = self.plan_for_index_order(
            &OQLQuery {
                collection: query.collection.clone(),
                operations: first_rows, ..Default::default()
            },
            &schema,
        )?
        else {
            return Ok(None);
        };
        if sorts_itself || !Self::contains_native_index_scan(&plan.root) {
            return Ok(None);
        }

        let mut candidates = self.execute_read_plan(&plan)?;
        // The row past the page, when there is one. The index yields equal
        // values together, so if it differs from the last row of the page
        // then every row sharing that last value is already in hand.
        let beyond = if candidates.len() as u64 > *limit {
            candidates.pop()
        } else {
            None
        };
        let contested = match (&beyond, candidates.last()) {
            (Some(beyond), Some(last)) => {
                let boundary = self.get_field_value(last, leading_key)?;
                boundary.is_null()
                    || self.values_equal(&self.get_field_value(beyond, leading_key)?, &boundary)
            }
            _ => false,
        };
        if contested {
            let boundary = self.get_field_value(
                candidates.last().expect("a full page has a last row"),
                leading_key,
            )?;
            // Every row tied with the boundary competes for the last places.
            let Ok(boundary_literal) = Self::value_as_expression(boundary.clone()) else {
                return Ok(None);
            };
            if boundary.is_null() {
                return Ok(None);
            }
            let mut tied = filters.to_vec();
            tied.push(Operation::Where(WhereBlock {
                condition: Condition::Comparison {
                    left: Expression::FieldAccess(leading_key.clone()),
                    operator: ComparisonOperator::Equal,
                    right: boundary_literal,
                },
            }));
            let tied = self.execute_query(&OQLQuery {
                collection: query.collection.clone(),
                operations: tied, ..Default::default()
            })?;
            let mut settled = Vec::with_capacity(candidates.len() + tied.len());
            for row in candidates {
                if !self.values_equal(&self.get_field_value(&row, leading_key)?, &boundary) {
                    settled.push(row);
                }
            }
            settled.extend(tied);
            candidates = settled;
        }

        // The sort keeps the order it is given among equal rows, and the
        // order it must keep is a scan's.
        candidates.sort_by(|left, right| left.id.cmp(&right.id));
        let mut documents = self.apply_sort_operation(candidates, sort)?;
        documents.truncate(*limit as usize);
        for operation in &query.operations[sort_at + 2..] {
            documents = self.apply_operation(documents, operation, &query.collection)?;
        }
        Ok(Some(documents))
    }

    /// [`Self::fields_read_by`] for the operations of a nested expression,
    /// worked out once per statement. A `select` evaluates the same nested
    /// expression for every row, and working out what it reads means
    /// walking it whole.
    fn fields_read_by_operations(
        &self,
        collection: &str,
        operations: &[Operation],
    ) -> Option<Vec<String>> {
        self.fields_read_shared(collection, operations)
            .map(|fields| fields.to_vec())
    }

    /// [`Self::fields_read_by_operations`] without a copy of the names, for
    /// what asks once for every row.
    fn fields_read_shared(
        &self,
        collection: &str,
        operations: &[Operation],
    ) -> Option<Arc<[String]>> {
        let compute = || {
            self.fields_read_by(&OQLQuery {
                collection: collection.to_string(),
                operations: operations.to_vec(), ..Default::default()
            })
            .map(Arc::<[String]>::from)
        };
        if !StatementGuard::active() {
            return compute();
        }
        // Found by where the operations are, confirmed by what they are:
        // an address can be reused within a statement.
        let place = (operations.as_ptr() as usize, operations.len());
        let known = STATEMENT.with(|scope| {
            scope
                .borrow()
                .fields_read
                .get(&place)
                .filter(|(remembered, _)| remembered.as_slice() == operations)
                .map(|(_, fields)| fields.clone())
        });
        if let Some(fields) = known {
            return fields;
        }
        let fields = compute();
        STATEMENT.with(|scope| {
            scope
                .borrow_mut()
                .fields_read
                .insert(place, (operations.to_vec(), fields.clone()))
        });
        fields
    }

    /// The top-level fields of the root collection that `query` can read, or
    /// `None` when it may need whole rows.
    ///
    /// The answer is a superset: names from nested scopes are included,
    /// which costs a little decoding and never an answer. `None` is returned
    /// whenever something could observe a field that is not named: a write,
    /// a result that returns rows unshaped, `*`, the row itself (`.`), a
    /// bare name, or a user function, whose body may read anything.
    fn fields_read_by(&self, query: &OQLQuery) -> Option<Vec<String>> {
        let mut shaped = false;
        for operation in &query.operations {
            match operation {
                Operation::Insert(_)
                | Operation::InsertMany(_)
                | Operation::Upsert(_)
                | Operation::Update(_)
                | Operation::Delete
                | Operation::FunctionDef(_)
                | Operation::Explain => return None,
                // A function written in OQL is given the rows, and its body
                // may read anything of them.
                Operation::AggregateExpr { function, .. } if !Self::is_aggregate_name(function) => {
                    return None
                }
                // Comparing whole rows needs whole rows.
                Operation::Distinct if !shaped => return None,
                // So does combining them with another query's, and a walk
                // returns rows that nothing has shaped.
                Operation::Combine { .. } | Operation::Walk { .. } => return None,
                operation => shaped |= Self::shapes_rows(operation),
            }
        }
        if !shaped {
            return None;
        }

        // A function written by a user may be given a row and read anything
        // of it. A library function is given values, which are named.
        let user_function = |name: &str| {
            self.functions
                .get_user_function(name)
                .is_some_and(|function| !function.library)
        };
        let mut fields = HashSet::new();
        query
            .operations
            .iter()
            .all(|operation| Self::names_read_by(operation, &user_function, &mut fields))
            .then(|| fields.into_iter().collect())
    }

    /// Whether an operation gives something other than the rows it is given.
    fn shapes_rows(operation: &Operation) -> bool {
        matches!(
            operation,
            Operation::Select(_)
                | Operation::GroupBy(_)
                | Operation::Count
                | Operation::Exists
                | Operation::Sum(_)
                | Operation::Avg(_)
                | Operation::Min(_)
                | Operation::Max(_)
                | Operation::AggregateExpr { .. }
                | Operation::Step(_)
        )
    }

    /// The names an operation may read of a row, added to `fields`, those of
    /// nested scopes included. `false` when it may read more than it names.
    fn names_read_by(
        operation: &Operation,
        user_function: &dyn Fn(&str) -> bool,
        fields: &mut HashSet<String>,
    ) -> bool {
        // Every part is looked at whatever an earlier one answered: once
        // any answers `false` the names are not used.
        let mut known = true;
        let mut expression = |node: &Expression, fields: &mut HashSet<String>| {
            known &= Self::names_read_in(node, user_function, fields);
        };
        let mut path_known = true;
        match operation {
            Operation::Where(WhereBlock { condition }) => Self::each_compared(condition, &mut |node| {
                expression(node, fields)
            }),
            Operation::Having(block) => {
                Self::each_compared(&block.condition, &mut |node| expression(node, fields))
            }
            Operation::Select(block) => {
                block.fields.iter().for_each(|field| expression(&field.expression, fields))
            }
            Operation::Sort(block) => {
                block.fields.iter().for_each(|field| expression(&field.expression, fields))
            }
            Operation::GroupBy(block) | Operation::PartitionBy(block) => {
                for path in &block.fields {
                    path_known &= Self::note_path(path, fields);
                }
                block.computed.iter().for_each(|key| expression(&key.expression, fields));
            }
            Operation::Insert(block) => {
                block.fields.iter().for_each(|field| expression(&field.value, fields))
            }
            Operation::InsertMany(blocks) => blocks
                .iter()
                .flat_map(|block| &block.fields)
                .for_each(|field| expression(&field.value, fields)),
            Operation::Upsert(block) => {
                block.fields.iter().for_each(|field| expression(&field.value, fields))
            }
            Operation::Update(block) => {
                block.fields.iter().for_each(|field| expression(&field.value, fields))
            }
            Operation::Subtotals { keys, .. } => keys.iter().for_each(|key| expression(key, fields)),
            Operation::Call(arguments) => {
                arguments.iter().for_each(|argument| expression(argument, fields))
            }
            Operation::InsertFrom(node) => expression(node, fields),
            Operation::LimitExpr(node)
            | Operation::OffsetExpr(node)
            | Operation::Last(node)
            | Operation::AggregateExpr { input: node, .. }
            | Operation::Combine { other: node, .. }
            | Operation::Capture { source: node, .. } => expression(node, fields),
            Operation::Step(path)
            | Operation::Sum(path)
            | Operation::Avg(path)
            | Operation::Min(path)
            | Operation::Max(path) => path_known &= Self::note_path(path, fields),
            Operation::Walk { path, depth, .. } => {
                path_known &= Self::note_path(path, fields);
                depth.iter().for_each(|depth| expression(depth, fields));
            }
            Operation::Nearest(block) => {
                path_known &= Self::note_path(&block.field, fields);
                std::iter::once(&block.query)
                    .chain(&block.k_expression)
                    .chain(&block.within)
                    .for_each(|node| expression(node, fields));
            }
            Operation::FunctionDef(definition) => definition
                .parameters
                .iter()
                .filter_map(|parameter| parameter.default.as_ref())
                .chain(std::iter::once(&definition.body))
                .for_each(|node| expression(node, fields)),
            Operation::Delete
            | Operation::Limit(_)
            | Operation::Offset(_)
            | Operation::Distinct
            | Operation::Explain
            | Operation::First
            | Operation::Exists
            | Operation::Count => {}
        }
        known && path_known
    }

    /// A path's first name, added to `fields`. `false` for a path that names
    /// no one field.
    fn note_path(access: &FieldAccess, fields: &mut HashSet<String>) -> bool {
        match access.path.first().map(String::as_str) {
            None | Some("*") => false,
            Some(first) => {
                fields.insert(first.to_string());
                true
            }
        }
    }

    /// [`Self::names_read_by`] for one expression.
    fn names_read_in(
        expression: &Expression,
        user_function: &dyn Fn(&str) -> bool,
        fields: &mut HashSet<String>,
    ) -> bool {
        match expression {
            Expression::FieldAccess(access) => return Self::note_path(access, fields),
            // A bare name may be a field of the row. The marker for "the
            // rows in hand" is not; it only matters when what it returns is
            // left unshaped.
            Expression::Identifier(name) => {
                if name != crate::parser::CURRENT_ROWS
                    && name != crate::parser::OMITTED_FIELD
                    && !name.starts_with('$')
                {
                    fields.insert(name.clone());
                }
            }
            Expression::FunctionCall { name, .. } if user_function(name) => return false,
            // `collection.field` inside a nested query reads that field of
            // the enclosing row.
            Expression::ChainedAccess { field, .. } => {
                fields.insert(field.clone());
            }
            Expression::CollectionExpression { source, operations } => {
                let over_rows_in_hand = matches!(
                    source.as_ref(),
                    Expression::Identifier(name) if name == crate::parser::CURRENT_ROWS
                );
                if over_rows_in_hand && !operations.iter().any(Self::shapes_rows) {
                    return false;
                }
                // In `_path.budget.sum()` the empty argument of `sum` is
                // each item of the collection, not the row being read: what
                // the collection is reached through is what is named.
                let reached_by_name = matches!(source.as_ref(), Expression::FieldAccess(_));
                let of_each_item = |operation: &Operation| {
                    matches!(
                        operation,
                        Operation::AggregateExpr { function, input: Expression::FieldAccess(input) }
                            if reached_by_name
                                && input.path.is_empty()
                                && Self::is_aggregate_name(function)
                    )
                };
                return Self::names_read_in(source, user_function, fields)
                    && operations.iter().all(|operation| {
                        of_each_item(operation)
                            || Self::names_read_by(operation, user_function, fields)
                    });
            }
            Expression::QueryExpression { query } => {
                return query
                    .operations
                    .iter()
                    .all(|operation| Self::names_read_by(operation, user_function, fields));
            }
            _ => {}
        }
        let mut known = true;
        Self::each_operand(expression, &mut |operand| {
            known &= Self::names_read_in(operand, user_function, fields)
        });
        known
    }

    /// Explain the native indexed read plan selected for this query. `None`
    /// means the query remains on the established general-purpose executor.
    pub fn explain_indexed_read(&self, query: &OQLQuery) -> OQLResult<Option<String>> {
        Ok(self.try_plan_safe_read(query)?.and_then(|plan| {
            Self::contains_native_index_scan(&plan.root).then(|| plan.root.explain())
        }))
    }

    fn execute_read_plan(&self, plan: &PhysicalPlan) -> OQLResult<Vec<Document>> {
        let mut executor = build_read_executor(&plan.root)?;
        let storage: crate::storage::Storage = self.store.clone();
        executor.open(storage)?;
        let result = executor.collect_all();
        let close_result = executor.close();
        match (result, close_result) {
            (Ok(documents), Ok(())) => Ok(documents),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    fn execute_read_plan_batches(&self, plan: &PhysicalPlan) -> OQLResult<Vec<DataChunk>> {
        let mut executor = build_read_executor(&plan.root)?;
        let storage: crate::storage::Storage = self.store.clone();
        executor.open(storage)?;
        let result = executor.collect_chunks();
        let close_result = executor.close();
        match (result, close_result) {
            (Ok(chunks), Ok(())) => Ok(chunks),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    fn execute_read_plan_profiled(
        &self,
        plan: &PhysicalPlan,
    ) -> OQLResult<(Vec<Document>, OperatorExecutionStats, Duration)> {
        let (mut executor, profile) = build_profiled_read_executor(&plan.root)?;
        let storage: crate::storage::Storage = self.store.clone();
        executor.open(storage)?;
        let result = executor.collect_all_timed();
        let close_result = executor.close();
        match (result, close_result) {
            (Ok((documents, materialization)), Ok(())) => {
                Ok((documents, profile.snapshot(), materialization))
            }
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    /// [`Self::try_plan_safe_read`], held to the order a query's rows must
    /// have: a filter does not reorder rows, so without a `sort` the answer
    /// is in the order a scan gives, whether or not an index served it.
    ///
    /// An index gives rows in its own order. The second value says the
    /// rows must be put back by id once they are read. That can be done
    /// when the query only filters and then shapes its rows. When it also
    /// takes some of them (`limit`, `first`, `distinct`), which rows those
    /// are depends on the order, so the plan is not used and the general
    /// executor answers.
    fn try_plan_ordered_read(&self, query: &OQLQuery) -> OQLResult<Option<(PhysicalPlan, bool)>> {
        let Some(plan) = self.try_plan_safe_read(query)? else {
            return Ok(None);
        };
        if !Self::contains_native_index_scan(&plan.root) {
            return Ok(Some((plan, false)));
        }
        let operations = &query.operations;
        // One value has no order.
        if operations.last().is_some_and(|operation| Self::scalar_result_field(operation).is_some()) {
            return Ok(Some((plan, false)));
        }
        // A sort keeps the order of a scan among the rows it finds equal.
        // The pipeline's own sort does, and so does a union of indexes,
        // which orders equal rows by id. An index that supplies the order
        // by itself gives equal rows in the index's order, so that plan is
        // not used; `tie_broken_top_k` has already taken the case where
        // only the first rows are wanted.
        if operations.iter().any(|operation| matches!(operation, Operation::Sort(_))) {
            let explained = plan.root.explain();
            let settles_ties = explained.lines().any(|line| {
                let line = line.trim_start();
                line.starts_with("Sort") || line.starts_with("IndexUnion")
            });
            return Ok(settles_ties.then_some((plan, false)));
        }
        let shaped = match operations.split_last() {
            Some((Operation::Select(_), filters)) => filters,
            _ => operations.as_slice(),
        };
        Ok(shaped
            .iter()
            .all(|operation| matches!(operation, Operation::Where(_)))
            .then_some((plan, true)))
    }

    fn try_plan_safe_read(&self, query: &OQLQuery) -> OQLResult<Option<PhysicalPlan>> {
        if Self::reads_by_id(query) {
            return Ok(None);
        }
        let schema = self.schema_of(&query.collection)?;
        if !Self::is_pipeline_safe_read(query, schema.as_deref()) {
            return Ok(None);
        }
        // Committed scalar indexes do not contain transaction-local writes.
        // The general executor overlays them and is therefore authoritative
        // until commit publishes both records and index maintenance.
        if self.store.has_pending_writes()? {
            return Ok(None);
        }

        // Requiring a schema gives the logical planner enough information to
        // reject comparisons whose literal type does not match the indexed
        // field. That avoids changing OQL's coercion behavior at this boundary.
        let Some(schema) = schema else {
            return Ok(None);
        };
        // The general executor defines what a query means. Hand the planner
        // only predicates whose literal already has the field's stored type,
        // so index keys and storage-side comparisons cannot coerce
        // differently; anything else stays on the general executor.
        let Some(query) = Self::normalize_pipeline_literals(query, &schema) else {
            return Ok(None);
        };
        let query = &query;
        let registry = SchemaRegistry::new();
        registry.register(schema.as_ref().clone())?;
        let logical = match LogicalPlanner::with_schema_registry(registry).plan(query) {
            Ok(plan) => plan,
            Err(_) => return Ok(None),
        };
        let physical = PhysicalPlanner::new()
            .with_storage_catalog(self.store.as_ref())?
            .plan(&logical)?;

        Ok(Self::can_read(query, &physical).then_some(physical))
    }

    /// Rewrite numeric literals to the compared field's declared type, or
    /// return `None` when a predicate has no exact typed equivalent.
    ///
    /// `.price >= 10` on a `Float` field becomes `.price >= 10.0`, which is
    /// the same predicate under [`crate::value_semantics`]. `.age == 2.5` on
    /// an `Integer` field has no integer form, so the query is left to the
    /// general executor instead of being approximated.
    fn normalize_pipeline_literals(query: &OQLQuery, schema: &Schema) -> Option<OQLQuery> {
        fn scalar_type(field_type: &FieldType) -> &FieldType {
            match field_type {
                FieldType::Optional(inner) => scalar_type(inner),
                other => other,
            }
        }

        fn field_type_at_path<'a>(schema: &'a Schema, path: &[String]) -> Option<Option<&'a FieldType>> {
            let root = schema.fields.get(path.first()?).map(scalar_type);
            if path.len() == 1 {
                return Some(root);
            }
            match root {
                Some(FieldType::Object) => Some(None),
                _ => None,
            }
        }

        fn normalize(condition: &Condition, schema: &Schema) -> Option<Condition> {
            match condition {
                Condition::Comparison {
                    left: Expression::FieldAccess(FieldAccess { path }),
                    operator,
                    right: Expression::Literal(literal),
                } if !path.is_empty() => {
                    let field_type = field_type_at_path(schema, path)?;
                    let literal = match (field_type, literal) {
                        (Some(FieldType::Float), Literal::Integer(value)) => {
                            let widened = *value as f64;
                            // Beyond 2^53 the float cannot represent the
                            // integer, so the predicate would change.
                            if widened as i64 != *value {
                                return None;
                            }
                            Literal::Float(widened)
                        }
                        (Some(FieldType::Integer), Literal::Float(value)) => {
                            if value.fract() != 0.0
                                || *value < -9_007_199_254_740_992.0
                                || *value > 9_007_199_254_740_992.0
                            {
                                return None;
                            }
                            Literal::Integer(*value as i64)
                        }
                        // Timestamp text becomes the instant it denotes, so
                        // an index on the field can serve the comparison.
                        (Some(FieldType::DateTime), Literal::String(text)) => {
                            Literal::Timestamp(crate::value_semantics::parse_timestamp(text)?)
                        }
                        (_, literal) => literal.clone(),
                    };
                    Some(Condition::Comparison {
                        left: Expression::FieldAccess(FieldAccess { path: path.clone() }),
                        operator: operator.clone(),
                        right: Expression::Literal(literal),
                    })
                }
                Condition::And(left, right) => Some(Condition::And(
                    Box::new(normalize(left, schema)?),
                    Box::new(normalize(right, schema)?),
                )),
                Condition::Or(left, right) => Some(Condition::Or(
                    Box::new(normalize(left, schema)?),
                    Box::new(normalize(right, schema)?),
                )),
                _ => None,
            }
        }

        let mut operations = Vec::with_capacity(query.operations.len());
        for operation in &query.operations {
            operations.push(match operation {
                Operation::Where(block) => Operation::Where(WhereBlock {
                    condition: normalize(&block.condition, schema)?,
                }),
                other => other.clone(),
            });
        }
        Some(OQLQuery {
            collection: query.collection.clone(),
            operations, ..Default::default()
        })
    }

    fn is_pipeline_safe_read(query: &OQLQuery, schema: Option<&Schema>) -> bool {
        let mut has_where = false;
        let mut bounded = false;
        for operation in &query.operations {
            match operation {
                // The pipeline pushes filters down to the scan. That is only
                // the same query while every filter precedes every
                // limit/offset: `limit(5).where {..}` filters the first five
                // rows, it does not return five matching rows.
                Operation::Where(_) if bounded => return false,
                Operation::Limit(_)
                | Operation::Offset(_)
                | Operation::LimitExpr(_)
                | Operation::OffsetExpr(_)
                | Operation::First => bounded = true,
                _ => {}
            }
            match operation {
                Operation::Where(block) => {
                    has_where = true;
                    if !Self::is_pipeline_safe_condition(&block.condition, schema) {
                        return false;
                    }
                }
                Operation::Select(block) => {
                    if block
                        .fields
                        .iter()
                        .any(|field| !Self::is_pipeline_safe_expression(&field.expression))
                    {
                        return false;
                    }
                }
                Operation::Sort(block) => {
                    if block
                        .fields
                        .iter()
                        .any(|field| !Self::is_pipeline_safe_expression(&field.expression))
                    {
                        return false;
                    }
                }
                Operation::Limit(_) => {}
                Operation::Offset(_) | Operation::First => {}
                _ => return false,
            }
        }
        has_where
    }

    fn is_pipeline_safe_expression(expression: &Expression) -> bool {
        match expression {
            Expression::Literal(_) => true,
            Expression::FieldAccess(FieldAccess { path }) => path.len() == 1 && path[0] != "*",
            _ => false,
        }
    }

    /// The `*` entry of a `select` block.
    fn is_all_fields(expression: &Expression) -> bool {
        matches!(expression, Expression::FieldAccess(FieldAccess { path }) if path.len() == 1 && path[0] == "*")
    }

    /// Whether storage can test a condition: comparisons of the row's own
    /// fields with literals. A longer path is one only when the schema says
    /// it goes into an object the row holds, which an index can be on. A path
    /// through a reference reads another row, so it is left to the evaluator;
    /// without a schema every longer path is.
    fn is_pipeline_safe_condition(condition: &Condition, schema: Option<&Schema>) -> bool {
        match condition {
            Condition::Comparison {
                left: Expression::FieldAccess(FieldAccess { path }),
                operator,
                right: Expression::Literal(_),
            } => {
                let own_field = match path.as_slice() {
                    [] => false,
                    [_] => true,
                    [root, ..] => {
                        let mut declared = schema.and_then(|schema| schema.fields.get(root));
                        while let Some(FieldType::Optional(inner)) = declared {
                            declared = Some(inner);
                        }
                        matches!(declared, Some(FieldType::Object))
                    }
                };
                own_field
                    && path[0] != "*"
                    && matches!(
                        operator,
                        ComparisonOperator::Equal
                            | ComparisonOperator::LessThan
                            | ComparisonOperator::LessEqual
                            | ComparisonOperator::GreaterThan
                            | ComparisonOperator::GreaterEqual
                    )
            }
            Condition::And(left, right) => {
                Self::is_pipeline_safe_condition(left, schema)
                    && Self::is_pipeline_safe_condition(right, schema)
            }
            Condition::Or(left, right) => {
                Self::is_pipeline_safe_condition(left, schema)
                    && Self::is_pipeline_safe_condition(right, schema)
            }
            _ => false,
        }
    }

    /// Whether an aggregate's `where { .. }` can be tested by the fold on
    /// each row as it passes. The fold tests it with the ordinary condition
    /// evaluator, so any comparison of a field with a literal does, whatever
    /// its operator; whether the fields it reads can be had from columns is
    /// settled later, by `fields_evaluated`.
    fn is_fold_filter(condition: &Condition) -> bool {
        match condition {
            Condition::Comparison {
                left: Expression::FieldAccess(FieldAccess { path }),
                right: Expression::Literal(_),
                ..
            } => !path.is_empty() && path[0] != "*",
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::is_fold_filter(left) && Self::is_fold_filter(right)
            }
            Condition::Not(inner) => Self::is_fold_filter(inner),
            _ => false,
        }
    }

    fn contains_native_index_scan(operator: &PhysicalOperator) -> bool {
        match operator {
            PhysicalOperator::IndexScan(scan) => scan.access == IndexAccessKind::NativeTyped,
            PhysicalOperator::IndexUnion(union) => {
                union.inputs.iter().all(Self::contains_native_index_scan)
            }
            PhysicalOperator::Filter(operator) => Self::contains_native_index_scan(&operator.input),
            PhysicalOperator::Project(operator) => {
                Self::contains_native_index_scan(&operator.input)
            }
            PhysicalOperator::Sort(operator) => Self::contains_native_index_scan(&operator.input),
            PhysicalOperator::Limit(operator) => Self::contains_native_index_scan(&operator.input),
            PhysicalOperator::Offset(operator) => Self::contains_native_index_scan(&operator.input),
            _ => false,
        }
    }

    /// Scan all documents in a collection
    fn scan_collection(&self, collection: &str) -> OQLResult<Vec<Document>> {
        let documents = self.store.scan_documents(collection)?;

        Ok(documents)
    }

    /// The literal a leading filter requires `.id` to equal. `.id == "x"`
    /// anywhere in a leading conjunction identifies at most one document,
    /// which is stored under that id.
    fn identified_id(query: &OQLQuery) -> Option<&Literal> {
        fn identified(condition: &Condition) -> Option<&Literal> {
            match condition {
                Condition::And(left, right) => identified(left).or_else(|| identified(right)),
                Condition::Comparison {
                    left: Expression::FieldAccess(FieldAccess { path }),
                    operator: ComparisonOperator::Equal,
                    right: Expression::Literal(literal),
                }
                | Condition::Comparison {
                    left: Expression::Literal(literal),
                    operator: ComparisonOperator::Equal,
                    right: Expression::FieldAccess(FieldAccess { path }),
                } if path.len() == 1 && path[0] == "id" => Some(literal),
                _ => None,
            }
        }
        query
            .operations
            .iter()
            .map_while(|operation| match operation {
                Operation::Where(block) => Some(&block.condition),
                _ => None,
            })
            .find_map(identified)
    }

    /// Whether the query reads at most one row, by its id. No scan, column
    /// or index is to be read for one; the general executor fetches the row.
    fn reads_by_id(query: &OQLQuery) -> bool {
        matches!(
            Self::identified_id(query),
            Some(Literal::String(_) | Literal::Integer(_))
        )
    }

    fn prefilter_documents_for_query(&self, query: &OQLQuery) -> OQLResult<Option<Vec<Document>>> {
        let Some(Operation::Where(where_block)) = query.operations.first() else {
            return Ok(None);
        };

        if let Some(id) = Self::identified_id(query) {
            let id = match id {
                Literal::String(id) => id.clone(),
                Literal::Integer(id) => id.to_string(),
                _ => return Ok(Some(Vec::new())),
            };
            return Ok(Some(
                self.store
                    .get_document(&query.collection, &id)?
                    .into_iter()
                    .collect(),
            ));
        }

        let clauses =
            self.collect_reverse_reference_clauses(&query.collection, &where_block.condition)?;
        if clauses.is_empty() {
            return Ok(None);
        }

        let mut candidate_documents: Option<Vec<Document>> = None;
        let mut seen_ids: Option<HashSet<String>> = None;

        for clause in clauses {
            let target_id =
                match self.resolve_canonical_target_id(&clause.target_schema, &clause.target_id)? {
                    Some(id) => id,
                    None => return Ok(Some(Vec::new())),
                };
            let docs = self.resolve_reverse_reference_clause_documents(
                &clause,
                &target_id,
                Some(&where_block.condition),
            )?;

            let docs_by_id: HashMap<String, Document> =
                docs.into_iter().map(|doc| (doc.id.clone(), doc)).collect();
            let ids: HashSet<String> = docs_by_id.keys().cloned().collect();

            match (&mut candidate_documents, &mut seen_ids) {
                (None, None) => {
                    candidate_documents = Some(docs_by_id.into_values().collect());
                    seen_ids = Some(ids);
                }
                (Some(current_docs), Some(current_ids)) => {
                    current_docs.retain(|doc| ids.contains(&doc.id));
                    current_ids.retain(|id| ids.contains(id));
                }
                _ => {}
            }
        }

        // The rows were gathered by id in no order. A scan yields them by
        // id, and so must this: a filter does not reorder rows.
        Ok(candidate_documents.map(|mut documents| {
            documents.sort_by(|left, right| left.id.cmp(&right.id));
            documents
        }))
    }

    fn resolve_reverse_reference_clause_documents(
        &self,
        clause: &ReverseReferenceClause,
        canonical_target_id: &str,
        whole_filter: Option<&Condition>,
    ) -> OQLResult<Vec<Document>> {
        let mut current_targets = vec![(
            clause.target_schema.clone(),
            canonical_target_id.to_string(),
        )];
        let mut current_documents = Vec::new();
        let last = clause.steps.len().saturating_sub(1);

        for (taken, step) in clause.steps.iter().rev().enumerate() {
            let mut next_documents = Vec::new();
            let mut seen = HashSet::new();

            for (target_schema, target_id) in &current_targets {
                // The last step reaches the rows of the query itself. They
                // must pass its whole filter, of which this clause is one
                // part, so the filter is asked of them where the store
                // holds them and only those that pass are copied.
                if let (true, Some(filter)) = (taken == last, whole_filter) {
                    for doc in self.store.scan_referencing_documents_shared(
                        target_schema,
                        target_id,
                        Some(&step.source_schema),
                        Some(&step.field_path),
                    )? {
                        if self.evaluate_condition(&doc, filter)?
                            && seen.insert((doc.schema.to_string(), doc.id.clone()))
                        {
                            next_documents.push(doc.as_ref().clone());
                        }
                    }
                    continue;
                }
                let docs = self.store.scan_referencing_documents(
                    target_schema,
                    target_id,
                    Some(&step.source_schema),
                    Some(&step.field_path),
                )?;
                for doc in docs {
                    let key = (doc.schema.to_string(), doc.id.clone());
                    if seen.insert(key) {
                        next_documents.push(doc);
                    }
                }
            }

            current_targets = next_documents
                .iter()
                .map(|doc| (doc.schema.to_string(), doc.id.clone()))
                .collect();
            current_documents = next_documents;

            if current_targets.is_empty() {
                break;
            }
        }

        Ok(current_documents)
    }

    fn collect_reverse_reference_clauses(
        &self,
        source_collection: &str,
        condition: &Condition,
    ) -> OQLResult<Vec<ReverseReferenceClause>> {
        let mut clauses = Vec::new();
        self.collect_reverse_reference_clauses_into(source_collection, condition, &mut clauses)?;
        Ok(clauses)
    }

    fn collect_reverse_reference_clauses_into(
        &self,
        source_collection: &str,
        condition: &Condition,
        out: &mut Vec<ReverseReferenceClause>,
    ) -> OQLResult<()> {
        match condition {
            Condition::And(left, right) => {
                self.collect_reverse_reference_clauses_into(source_collection, left, out)?;
                self.collect_reverse_reference_clauses_into(source_collection, right, out)?;
            }
            Condition::Comparison {
                left,
                operator: ComparisonOperator::Equal,
                right,
            } => {
                if let Some(clause) =
                    self.reverse_reference_clause_from_comparison(source_collection, left, right)?
                {
                    out.push(clause);
                } else if let Some(clause) =
                    self.reverse_reference_clause_from_comparison(source_collection, right, left)?
                {
                    out.push(clause);
                }
            }
            Condition::Comparison { .. } | Condition::Or(_, _) | Condition::Not(_) => {}
        }
        Ok(())
    }

    fn reverse_reference_clause_from_comparison(
        &self,
        source_collection: &str,
        field_expr: &Expression,
        literal_expr: &Expression,
    ) -> OQLResult<Option<ReverseReferenceClause>> {
        let Expression::FieldAccess(field_access) = field_expr else {
            return Ok(None);
        };
        let target_literal = match literal_expr {
            Expression::Literal(Literal::String(value)) => value.clone(),
            _ => return Ok(None),
        };
        // Either `.user.id == "u1"` or `.user == "u1"`: a reference equals
        // the id of its target, so both ask for the rows that refer to that
        // document, which the reverse-reference index answers directly.
        let reference_path = match field_access.path.split_last() {
            Some((last, rest)) if last == "id" && !rest.is_empty() => rest,
            _ => &field_access.path[..],
        };
        if reference_path.is_empty() {
            return Ok(None);
        }
        let mut current_schema = source_collection.to_string();
        let mut steps = Vec::new();

        for segment in reference_path {
            let Some(schema) = self.schema_of(&current_schema)? else {
                return Ok(None);
            };
            let Some(field_type) = schema.get_field_type(segment) else {
                return Ok(None);
            };
            let Some(target_schema) = field_type.referenced_schema() else {
                return Ok(None);
            };
            steps.push(ReverseReferenceStep {
                source_schema: current_schema.clone(),
                field_path: segment.clone(),
            });
            current_schema = target_schema.to_string();
        }

        Ok(Some(ReverseReferenceClause {
            target_schema: current_schema,
            target_id: target_literal,
            steps,
        }))
    }

    fn resolve_canonical_target_id(
        &self,
        target_schema: &str,
        observed_id: &str,
    ) -> OQLResult<Option<String>> {
        if self
            .store
            .get_document(target_schema, &observed_id.to_string())?
            .is_some()
        {
            return Ok(Some(observed_id.to_string()));
        }

        // A document is stored under its id, so there is nowhere else to
        // look.
        Ok(None)
    }

    /// Apply a single operation to a set of documents
    fn apply_operation(
        &self,
        documents: Vec<Document>,
        operation: &Operation,
        collection: &str,
    ) -> OQLResult<Vec<Document>> {
        match operation {
            Operation::Where(where_block) => {
                self.apply_where_filter(documents, &where_block.condition)
            }
            Operation::Select(select_block) => {
                self.apply_select_projection(documents, select_block)
            }
            Operation::Insert(insert_block) => {
                self.apply_insert_operation(collection, insert_block)
            }
            Operation::InsertMany(insert_blocks) => {
                self.apply_insert_many_operation(collection, insert_blocks)
            }
            Operation::InsertFrom(rows) => self.apply_insert_from(collection, rows),
            Operation::Subtotals { keys, cube } => self.apply_subtotals(documents, keys, *cube),
            Operation::Upsert(upsert_block) => {
                self.apply_upsert_operation(documents, collection, upsert_block)
            }
            Operation::Update(update_block) => self.apply_update_operation(documents, update_block),
            Operation::Delete => self.apply_delete_operation(documents),
            Operation::GroupBy(group_by_block) => {
                self.apply_group_by_operation(documents, group_by_block)
            }
            Operation::Nearest(nearest_block) => {
                self.apply_nearest_operation(documents, nearest_block)
            }
            Operation::Having(having_block) => self.apply_having_operation(documents, having_block),
            Operation::Count => self.apply_count_operation(documents),
            Operation::Sum(field_access) => self.apply_sum_operation(documents, field_access),
            Operation::Avg(field_access) => self.apply_avg_operation(documents, field_access),
            Operation::Min(field_access) => self.apply_min_operation(documents, field_access),
            Operation::Max(field_access) => self.apply_max_operation(documents, field_access),
            Operation::Sort(sort_block) => self.apply_sort_operation(documents, sort_block),
            Operation::Limit(limit_value) => self.apply_limit_operation(documents, *limit_value),
            Operation::Offset(offset) => Ok(documents.into_iter().skip(*offset as usize).collect()),
            Operation::LimitExpr(count) => {
                let count = self.evaluate_row_count("limit", count)?;
                self.apply_limit_operation(documents, count)
            }
            Operation::Distinct => self.apply_distinct_operation(documents),
            Operation::Last(count) => {
                let count = self.evaluate_row_count("last", count)? as usize;
                let skipped = documents.len().saturating_sub(count);
                Ok(documents.into_iter().skip(skipped).collect())
            }
            Operation::Combine { how, other } => {
                self.apply_combine(documents, how, other, collection, false)
            }
            Operation::Walk { path, depth, every, paths } => {
                self.apply_walk(documents, path, depth.as_ref(), None, *every, *paths)
            }
            Operation::PartitionBy(block) => self.apply_partition_by(documents, block),
            Operation::Capture { name, source, optional } => {
                self.apply_capture(documents, name, source, *optional, false)
            }
            Operation::Call(_) => Err(OQLError::Generic {
                message: "a function call gives a query its rows, so it must come first".to_string(),
            }),
            Operation::Step(path) => {
                let mut reached = Vec::new();
                for document in &documents {
                    reached.extend(self.path_source_rows(document, &path.path)?.0);
                }
                Ok(reached)
            }
            Operation::Explain => Err(OQLError::Generic {
                message: "explain() describes a whole query, so it must be its last operation"
                    .to_string(),
            }),
            // A function written in OQL at the end of a chain is given the
            // rows in hand.
            Operation::AggregateExpr { function, input }
                if !Self::is_aggregate_name(function) =>
            {
                self.apply_function_to_rows(documents, function, input, collection, &[])
            }
            Operation::AggregateExpr { function, input } => self.aggregate_result_row(
                &documents,
                function,
                &AggregateInput::Expression(input.clone()),
            ),
            Operation::OffsetExpr(count) => {
                let count = self.evaluate_row_count("offset", count)?;
                Ok(documents.into_iter().skip(count as usize).collect())
            }
            Operation::First => Ok(documents.into_iter().take(1).collect()),
            Operation::Exists => {
                let exists = !documents.is_empty();
                Ok(vec![Document::with_id(
                    "exists_result".to_string(),
                    "aggregate".to_string(),
                    crate::document::Fields::from_iter([("exists".to_string(), Value::Boolean(exists))]),
                )])
            }
            Operation::FunctionDef(_) => {
                let context = crate::error::ErrorContext::new("apply_operation")
                    .with_location("query_executor")
                    .with_info("operation_type", "function_definition");

                Err(OQLError::EnhancedQueryExecution {
                    message: "Function definitions cannot be executed as query operations"
                        .to_string(),
                    context: Some(Box::new(context)),
                    severity: crate::error::ErrorSeverity::Error,
                    recovery: Some(Box::new(crate::error::RecoverySuggestion {
                        suggestion: "Define functions separately from queries".to_string(),
                        example: Some("fn my_function() { ... } then use in queries".to_string()),
                        auto_recoverable: false,
                    })),
                })
            }
        }
    }

    /// Evaluate the count of a `limit(expr)` or `offset(expr)`. The
    /// expression has no current row; it is a constant, a parameter, or a
    /// value computed from other collections.
    fn evaluate_row_count(&self, operation: &str, count: &Expression) -> OQLResult<u64> {
        let scope = Document::with_id(String::new(), String::new(), crate::document::Fields::default());
        match self.evaluate_expression(&scope, count)? {
            Value::Integer(count) if count >= 0 => Ok(count as u64),
            other => Err(OQLError::TypeError {
                expected: format!("a non-negative whole number for {operation}"),
                actual: match other {
                    Value::Integer(count) => count.to_string(),
                    other => other.type_name().to_string(),
                },
            }),
        }
    }

    /// Apply WHERE clause filtering to documents
    fn apply_where_filter(
        &self,
        documents: Vec<Document>,
        condition: &Condition,
    ) -> OQLResult<Vec<Document>> {
        // The rows that pass are moved up over those that do not, in the
        // list they came in, so that no second list is made.
        let mut documents = documents;
        let mut kept = 0;
        for at in 0..documents.len() {
            if self.evaluate_condition(&documents[at], condition)? {
                documents.swap(kept, at);
                kept += 1;
            }
        }
        documents.truncate(kept);
        Ok(documents)
    }

    /// `collection.nearest { .. }` over a whole collection, without reading
    /// its rows: every vector is compared where the store keeps them
    /// packed, one after another, and only the rows found are read.
    /// `None` when the store has no such column to give, and for anything
    /// the row-by-row search would refuse, so that it is the one to say so.
    fn nearest_from_column(&self, query: &OQLQuery) -> OQLResult<Option<(Vec<Document>, usize)>> {
        // Filters first, then the search: the nearest of the rows that
        // pass them.
        let filters = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        let Some(Operation::Nearest(block)) = query.operations.get(filters) else {
            return Ok(None);
        };
        if filters > 0 {
            if let Some(rows) = self.nearest_points_from_index(query, block, &query.operations[..filters])? {
                return Ok(Some((rows, filters + 1)));
            }
            return self.nearest_of_filtered(query, filters, block);
        }
        Ok(self.nearest_of_all(query, block)?.map(|rows| (rows, 1)))
    }

    /// `sort { similarity(.embedding, q) desc }.limit(k)` is a search for
    /// the `k` nearest, and is answered as one: exactly, since a sort is,
    /// and without reading the rows that are not among them. So are a sort
    /// by `distance(..)` ascending and by `dot(..)` descending, with or
    /// without the row's id as the key after.
    ///
    /// `None` when it is not of this shape, when there is nothing to
    /// answer it from, and when fewer than `k` rows have a vector: the
    /// sort would then go on to rows with none, which a search never
    /// gives.
    fn sort_as_search(&self, query: &OQLQuery) -> OQLResult<Option<(Vec<Document>, usize)>> {
        let filters = query
            .operations
            .iter()
            .take_while(|operation| matches!(operation, Operation::Where(_)))
            .count();
        let (Some(Operation::Sort(sort)), Some(Operation::Limit(k))) =
            (query.operations.get(filters), query.operations.get(filters + 1))
        else {
            return Ok(None);
        };
        let by_id = |field: &crate::parser::SortField| {
            matches!(&field.expression, Expression::FieldAccess(access) if access.path == ["id"])
                && matches!(field.direction, crate::parser::SortDirection::Asc)
        };
        let key = match sort.fields.as_slice() {
            [key] => key,
            [key, then] if by_id(then) => key,
            _ => return Ok(None),
        };
        let Expression::FunctionCall { name, args } = &key.expression else {
            return Ok(None);
        };
        use crate::parser::SortDirection::{Asc, Desc};
        let metric = match (name.as_str(), &key.direction) {
            ("similarity", Desc) => VectorMetric::Cosine,
            ("dot", Desc) => VectorMetric::Dot,
            ("distance", Asc) => VectorMetric::L2,
            _ => return Ok(None),
        };
        let (field, other) = match args.as_slice() {
            [Expression::FieldAccess(field), other] | [other, Expression::FieldAccess(field)]
                if field.path.len() == 1 =>
            {
                (field, other)
            }
            _ => return Ok(None),
        };
        // The other vector must be one vector for every row: nothing in it
        // may read the row being sorted.
        let reads_a_row = serde_json::to_string(other).map_or(true, |text| {
            ["FieldAccess", "ChainedAccess", "Identifier", "QueryExpression", "CollectionExpression"]
                .iter()
                .any(|reading| text.contains(reading))
        });
        if reads_a_row || *k == 0 {
            return Ok(None);
        }
        let mut operations = query.operations[..filters].to_vec();
        operations.push(Operation::Nearest(NearestBlock {
            field: field.clone(),
            query: other.clone(),
            metric,
            k: *k,
            num_candidates: None,
            // A sort is exact.
            exact: Some(true),
            k_expression: None,
            within: None,
        }));
        let searched = OQLQuery { collection: query.collection.clone(), operations, ..Default::default() };
        let Some((mut rows, _)) = self.nearest_from_column(&searched)? else {
            return Ok(None);
        };
        if rows.len() < *k as usize {
            return Ok(None);
        }
        // A sort gives rows as they are; the score is a search's to give.
        for row in &mut rows {
            row.fields.remove("_score");
        }
        Ok(Some((rows, filters + 2)))
    }

    /// A row found by a search, as the search gives it: with its score.
    fn found_row(row: &Document, score: f32) -> Document {
        let mut document = row.clone();
        document
            .fields
            .insert("_score".to_string(), Value::Float(crate::vector::widened(score)));
        document
    }

    /// What a search of a collection's own rows needs before it can ask
    /// the store: the field's name, the query vector, and the metric.
    /// `None` for anything the row-by-row search would refuse or answer
    /// with nothing, so that it is the one to say so.
    fn search_asked(
        &self,
        collection: &str,
        block: &NearestBlock,
    ) -> OQLResult<Option<(String, Vec<f32>, crate::vector::Metric, usize)>> {
        let [field] = block.field.path.as_slice() else {
            return Ok(None);
        };
        let k = self.rows_asked_for(block)?;
        let declared = self
            .schema_of(collection)?
            .and_then(|schema| schema.fields.get(field).and_then(FieldType::vector_dimension));
        let Some(declared) = declared else {
            return Ok(None);
        };
        let Some(wanted) = self.resolve_query_vector(&block.query)? else {
            return Ok(None);
        };
        if wanted.len() != declared as usize {
            return Ok(None);
        }
        let metric = match block.metric {
            VectorMetric::Cosine => crate::vector::Metric::Cosine,
            VectorMetric::L2 => crate::vector::Metric::L2,
            VectorMetric::Dot => crate::vector::Metric::Dot,
        };
        Ok(Some((field.clone(), wanted, metric, k)))
    }

    /// How many rows a search is to find: the number written, or what its
    /// `$parameter` or expression comes to.
    fn rows_asked_for(&self, block: &NearestBlock) -> OQLResult<usize> {
        let Some(computed) = &block.k_expression else {
            return Ok(block.k as usize);
        };
        let nothing = Document::new("__nearest_k__".to_string(), crate::document::Fields::default());
        match self.evaluate_expression(&nothing, computed)? {
            Value::Integer(k) if k > 0 => Ok(k as usize),
            other => Err(OQLError::FunctionError {
                message: format!(
                    "nearest.k is how many rows to find, a whole number above zero, and it was given {}",
                    other.to_string_repr()
                ),
            }),
        }
    }

    /// `collection.where { .. }.nearest { .. }`: the nearest of the rows
    /// that pass the filters. When the filters compare plain fields with
    /// values, which rows pass is read off their columns, and the field's
    /// index ranks exactly those: no row is read but the ones found.
    fn nearest_of_filtered(
        &self,
        query: &OQLQuery,
        filters: usize,
        block: &NearestBlock,
    ) -> OQLResult<Option<(Vec<Document>, usize)>> {
        let Some((field, wanted, metric, k)) = self.search_asked(&query.collection, block)? else {
            return Ok(None);
        };
        // Each part: which field is asked of, the comparison, the value.
        let mut pending: Vec<&Condition> = Vec::new();
        for operation in query.operations[..filters].iter().rev() {
            if let Operation::Where(block) = operation {
                pending.push(&block.condition);
            }
        }
        let mut names: Vec<String> = Vec::new();
        let mut parts: Vec<(usize, &ComparisonOperator, Value)> = Vec::new();
        while let Some(next) = pending.pop() {
            match next {
                Condition::And(left, right) => {
                    pending.push(right);
                    pending.push(left);
                }
                Condition::Comparison {
                    left: Expression::FieldAccess(access),
                    operator,
                    right: Expression::Literal(literal),
                } => {
                    let [name] = access.path.as_slice() else {
                        return Ok(None);
                    };
                    if DocumentSystemField::from_name(name).is_some() {
                        return Ok(None);
                    }
                    let at = match names.iter().position(|known| known == name) {
                        Some(at) => at,
                        None => {
                            names.push(name.clone());
                            names.len() - 1
                        }
                    };
                    parts.push((at, operator, self.literal_to_value(literal)));
                }
                _ => return Ok(None),
            }
        }
        let Some(batches) = self.store.scan_columns(&query.collection, &names)? else {
            return Ok(None);
        };
        let [batch] = batches.as_slice() else {
            return Ok(None);
        };
        let mut chosen: Vec<u32> = Vec::new();
        let mut whole = true;
        for (at, operator, value) in &parts {
            if !Self::narrow_by_column(batch.column(*at), operator, value, batch.rows(), whole, &mut chosen) {
                return Ok(None);
            }
            whole = false;
            if chosen.is_empty() {
                break;
            }
        }
        let among = crate::storage::VectorCandidates::Positions { stamp: batch.stamp(), positions: &chosen };
        let Some((rows, searched)) = self.store.search_vector_index_among(
            &query.collection,
            &field,
            &wanted,
            metric,
            k,
            among,
        )?
        else {
            return Ok(None);
        };
        VECTOR_INDEX_SEARCHES.with(|last| last.set(Some(searched)));
        Ok(Some((
            rows.iter().map(|(row, score)| Self::found_row(row, *score)).collect(),
            filters + 1,
        )))
    }

    /// `.documents.nearest { .. }` on a row: the nearest of the rows that
    /// refer to it. The store knows which rows those are without reading
    /// them, and the field's index ranks exactly those. `None` when it is
    /// not of this shape or there is no index to ask.
    fn related_nearest(
        &self,
        scope_document: &Document,
        path: &[String],
        operations: &[Operation],
        collection_scope: &str,
    ) -> OQLResult<Option<Value>> {
        let ([relationship], Some(Operation::Nearest(block))) = (path, operations.first()) else {
            return Ok(None);
        };
        if scope_document.id.is_empty() || scope_document.fields.contains_key(relationship) {
            return Ok(None);
        }
        let ReverseRelationship::Declared { source, field: through } =
            self.reverse_relationship(&scope_document.schema, relationship)?
        else {
            return Ok(None);
        };
        let Some((field, wanted, metric, k)) = self.search_asked(&source, block)? else {
            return Ok(None);
        };
        let among = crate::storage::VectorCandidates::Referring {
            target_schema: &scope_document.schema,
            target_id: &scope_document.id,
            field: through.as_deref(),
        };
        let Some((rows, searched)) =
            self.store
                .search_vector_index_among(&source, &field, &wanted, metric, k, among)?
        else {
            return Ok(None);
        };
        VECTOR_INDEX_SEARCHES.with(|last| last.set(Some(searched)));
        let documents: Vec<Document> = rows.iter().map(|(row, score)| Self::found_row(row, *score)).collect();
        let single = operations.iter().any(|operation| matches!(operation, Operation::First));
        let documents =
            self.collection_operation_rows(documents, &operations[1..], scope_document, collection_scope)?;
        Self::shape_collection_rows(documents, single, operations).map(Some)
    }

    /// `collection.nearest { .. }` over a whole collection: from the
    /// field's index when it has one, and otherwise by comparing every
    /// vector where the store keeps them packed.
    fn nearest_of_all(&self, query: &OQLQuery, block: &NearestBlock) -> OQLResult<Option<Vec<Document>>> {
        if let Some(rows) = self.nearest_points_from_index(query, block, &[])? {
            return Ok(Some(rows));
        }
        let Some((field, wanted, metric, k)) = self.search_asked(&query.collection, block)? else {
            return Ok(None);
        };
        let field = &field;
        // An index declared for the field, when the store keeps one.
        if let Some((rows, searched)) = self.store.search_vector_index(
            &query.collection,
            field,
            &wanted,
            metric,
            k,
            block.exact.unwrap_or(false),
            block.num_candidates.map(|compare| compare as usize),
        )? {
            VECTOR_INDEX_SEARCHES.with(|last| last.set(Some(searched)));
            return Ok(Some(
                rows.into_iter()
                    .map(|(row, score)| {
                        let mut document = row.as_ref().clone();
                        document
                            .fields
                            .insert("_score".to_string(), Value::Float(crate::vector::widened(score)));
                        document
                    })
                    .collect(),
            ));
        }
        let Some(batch) = self.store.scan_vector_column(&query.collection, field)? else {
            return Ok(None);
        };
        let column = batch.column(0);
        let crate::storage::ColumnData::Vectors { dimension, values } = column.data() else {
            return Ok(None);
        };
        if dimension != wanted.len() {
            return Ok(None);
        }
        // A row with no vector is not a candidate.
        let hits = crate::vector::nearest_among(values, &wanted, metric, k, |row| {
            column.has_value(row)
        });
        let positions: Vec<u32> = hits.iter().map(|(row, _)| *row as u32).collect();
        let Some(rows) = self.store.rows_of_columns(&query.collection, batch.stamp(), &positions)? else {
            return Ok(None);
        };
        VECTOR_COLUMN_SEARCHES.with(|runs| runs.set(runs.get() + 1));
        Ok(Some(
            rows.iter()
                .zip(&hits)
                .map(|(row, (_, score))| {
                    let mut document = row.as_ref().clone();
                    document
                        .fields
                        .insert("_score".to_string(), Value::Float(crate::vector::widened(*score)));
                    document
                })
                .collect(),
        ))
    }

    /// Apply nearest-neighbor vector search to the current document set.
    ///
    /// Returns top-k documents sorted by descending score and injects `_score`.
    fn apply_nearest_operation(
        &self,
        documents: Vec<Document>,
        nearest_block: &NearestBlock,
    ) -> OQLResult<Vec<Document>> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        if self.searches_points(&documents, nearest_block) {
            return self.apply_nearest_points(documents, nearest_block);
        }
        if nearest_block.within.is_some() {
            return Err(OQLError::FunctionError {
                message: "nearest.within is a distance in metres, for a search of a Point field".to_string(),
            });
        }

        // Nothing is near no vector, as nothing equals null.
        let Some(query_vector) = self.resolve_query_vector(&nearest_block.query)? else {
            return Ok(Vec::new());
        };
        if query_vector.is_empty() {
            return Err(OQLError::TypeError {
                expected: "non-empty numeric query vector".to_string(),
                actual: "empty vector".to_string(),
            });
        }

        let field_name = nearest_block
            .field
            .path
            .first()
            .ok_or_else(|| OQLError::generic("nearest.field cannot be empty"))?;

        // Enforce schema vector dimension/type when available.
        if let Some(schema_name) = documents.first().map(|d| d.schema.clone()) {
            if let Ok(Some(schema)) = self.store.get_schema(&schema_name) {
                if let Some(field_type) = schema.get_field_type(field_name) {
                    match (field_type.vector_dimension(), field_type) {
                        (Some(dim), _) => {
                            if query_vector.len() != dim as usize {
                                return Err(OQLError::TypeError {
                                    expected: format!("Vector({})", dim),
                                    actual: format!("Vector({})", query_vector.len()),
                                });
                            }
                        }
                        (None, other) => {
                            return Err(OQLError::TypeError {
                                expected: "Vector".to_string(),
                                actual: other.type_name().to_string(),
                            });
                        }
                    }
                }
            }
        }

        // Every row's vector, one after another, and which row each is.
        // A row with no vector there, or one of another length, is not a
        // candidate.
        let dimension = query_vector.len();
        let mut packed: Vec<f32> = Vec::with_capacity(documents.len() * dimension);
        let mut row_of: Vec<usize> = Vec::with_capacity(documents.len());
        let single = (nearest_block.field.path.len() == 1).then(|| nearest_block.field.path[0].as_str());
        for (at, document) in documents.iter().enumerate() {
            // A field the row holds is read where it is; a path through a
            // reference is followed.
            let followed;
            let value = match single.and_then(|name| document.fields.get(name)) {
                Some(value) => value,
                None => {
                    followed = self.get_field_value(document, &nearest_block.field)?;
                    &followed
                }
            };
            if let Some(vector) = value.as_vector() {
                if vector.len() == dimension {
                    packed.extend_from_slice(&vector);
                    row_of.push(at);
                }
            }
        }
        let metric = match nearest_block.metric {
            VectorMetric::Cosine => crate::vector::Metric::Cosine,
            VectorMetric::L2 => crate::vector::Metric::L2,
            VectorMetric::Dot => crate::vector::Metric::Dot,
        };
        // Exact: every candidate is compared. `exact` and `num_candidates`
        // are accepted and change nothing until there is an index to
        // approximate with.
        let hits = crate::vector::nearest(&packed, &query_vector, metric, self.rows_asked_for(nearest_block)?);
        let mut documents: Vec<Option<Document>> = documents.into_iter().map(Some).collect();
        let mut output = Vec::with_capacity(hits.len());
        for (position, score) in hits {
            let Some(mut document) = documents[row_of[position]].take() else {
                continue;
            };
            document
                .fields
                .insert("_score".to_string(), Value::Float(crate::vector::widened(score)));
            output.push(document);
        }
        Ok(output)
    }

    /// Whether the field a search is of is declared a point.
    fn searches_points(&self, documents: &[Document], block: &NearestBlock) -> bool {
        let ([field], Some(first)) = (block.field.path.as_slice(), documents.first()) else {
            return false;
        };
        matches!(self.store.get_schema(&first.schema), Ok(Some(schema))
            if schema.get_field_type(field).is_some_and(FieldType::is_point))
    }

    /// The furthest a search of points may find a row, in metres: what
    /// `within` comes to, or any distance when there is none.
    fn metres_asked_for(&self, block: &NearestBlock) -> OQLResult<f64> {
        let Some(within) = &block.within else {
            return Ok(f64::INFINITY);
        };
        let nothing = Document::new("__nearest_within__".to_string(), crate::document::Fields::default());
        match self.evaluate_expression(&nothing, within)? {
            Value::Integer(metres) if metres >= 0 => Ok(metres as f64),
            Value::Float(metres) if metres >= 0.0 => Ok(metres),
            other => Err(OQLError::FunctionError {
                message: format!(
                    "nearest.within is a distance in metres, nought or more, and it was given {}",
                    other.to_string_repr()
                ),
            }),
        }
    }

    /// `collection.nearest { field: .at, .. }` of a `Point` field over a
    /// whole collection, from the index of the field's cells: only the
    /// index's entries around the place are read, and then only the rows
    /// found. With `within`, the entries of that circle. Without, the
    /// entries of a circle that is widened until it holds `k` rows.
    ///
    /// `None` when the field is not a point or has no such index, and
    /// inside a transaction that has written, whose rows the index does
    /// not hold yet: the rows are then read and measured one by one.
    fn nearest_points_from_index(
        &self,
        query: &OQLQuery,
        block: &NearestBlock,
        filters: &[Operation],
    ) -> OQLResult<Option<Vec<Document>>> {
        use crate::storage::{ScalarIndexBound, ScalarIndexDirection, ScalarIndexRange};
        let [field] = block.field.path.as_slice() else {
            return Ok(None);
        };
        let is_point = self
            .schema_of(&query.collection)?
            .is_some_and(|schema| schema.get_field_type(field).is_some_and(FieldType::is_point));
        if !is_point || self.store.has_pending_writes()? {
            return Ok(None);
        }
        let cells = crate::geo::cell_field(field);
        let indexes = self.store.list_scalar_indexes(Some(&query.collection))?;
        let Some(index) = indexes.iter().find(|index| index.fields == [cells.clone()]) else {
            return Ok(None);
        };
        let nothing = Document::new("__nearest_point__".to_string(), crate::document::Fields::default());
        let asked = self.evaluate_expression(&nothing, &block.query)?;
        if matches!(asked, Value::Null) {
            return Ok(Some(Vec::new()));
        }
        let from = crate::geo::point("nearest.query", &asked)?;
        let within = self.metres_asked_for(block)?;
        let k = self.rows_asked_for(block)?;

        // Half way round the earth is as far as anything is.
        let furthest = 20_100_000.0;
        let mut radius = if within.is_finite() { within } else { 1_000.0 };
        let mut entries_read = 0usize;
        // With filters before the search, the rows are read nearest
        // first and asked the filters, until `k` have passed.
        let mut passed: Vec<(f64, crate::document::ObjRef, Document)> = Vec::new();
        let mut asked_already: HashSet<crate::document::ObjRef> = HashSet::new();
        let near = loop {
            let reach = radius.min(furthest);
            // Each entry's cell says where its point is to within two
            // centimetres, so the entries are measured before any row is
            // read.
            let mut near: Vec<(f64, crate::document::ObjRef)> = Vec::new();
            for (first, last) in crate::geo::runs_within(from, reach) {
                let bound = |cell: i64| {
                    Some(ScalarIndexBound { values: vec![Value::Integer(cell)], inclusive: true, prefix_end: false })
                };
                let mut range = ScalarIndexRange {
                    lower: bound(first),
                    upper: bound(last),
                    limit: None,
                    after: None,
                    direction: ScalarIndexDirection::Ascending,
                };
                loop {
                    let Some(page) = self.store.scan_scalar_index(&query.collection, &index.name, &range)? else {
                        return Ok(None);
                    };
                    entries_read += page.encoded_keys.len();
                    for (key, row) in page.encoded_keys.iter().zip(&page.object_refs) {
                        let Value::Integer(cell) = crate::storage_engine::TypedKey::decode_component(key, 0)? else {
                            continue;
                        };
                        let metres = crate::geo::metres(from, crate::geo::place_of(cell));
                        if metres <= reach + 1.0 {
                            near.push((metres, *row));
                        }
                    }
                    match page.next_cursor {
                        Some(cursor) => range.after = Some(cursor),
                        None => break,
                    }
                }
            }
            if filters.is_empty() {
                if within.is_finite() || near.len() >= k || reach >= furthest {
                    break near;
                }
                radius *= 4.0;
                continue;
            }
            near.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            near.retain(|(_, row)| !asked_already.contains(row));
            for some in near.chunks(k.clamp(16, 256)) {
                // Nothing left unread is nearer than the k-th that passed.
                let kth = (passed.len() >= k).then(|| passed[k - 1].0);
                if kth.is_some_and(|kth| some[0].0 > kth + 0.5) {
                    break;
                }
                // A filter that few rows pass is answered sooner by
                // going through the rows once than by asking for them
                // here a few at a time.
                if asked_already.len() > k.saturating_mul(64).max(4096) {
                    return Ok(None);
                }
                let refs: Vec<crate::document::ObjRef> = some.iter().map(|(_, row)| *row).collect();
                for (row, at) in self.store.navigate_references(&refs)?.into_iter().zip(refs) {
                    asked_already.insert(at);
                    let Some(row) = row.filter(|row| row.schema == query.collection) else { continue };
                    let Some(place) = row.fields.get(field).and_then(crate::geo::pair) else { continue };
                    let metres = crate::geo::metres(from, place);
                    if metres > within {
                        continue;
                    }
                    let mut passes = true;
                    for filter in filters {
                        if let Operation::Where(filter) = filter {
                            if !self.evaluate_condition(&row, &filter.condition)? {
                                passes = false;
                                break;
                            }
                        }
                    }
                    if passes {
                        passed.push((metres, at, row));
                    }
                }
                passed.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            }
            // Enough, when the k-th is no further than was looked: what
            // is further out cannot come before it.
            let enough = passed.len() >= k && passed[k - 1].0 <= reach;
            if within.is_finite() || enough || reach >= furthest {
                POINT_INDEX_SEARCHES.with(|last| last.set(Some(entries_read)));
                passed.truncate(k);
                return Ok(Some(
                    passed
                        .into_iter()
                        .map(|(metres, _, mut row)| {
                            row.fields.insert("_score".to_string(), Value::Float(metres));
                            row
                        })
                        .collect(),
                ));
            }
            radius *= 4.0;
        };
        POINT_INDEX_SEARCHES.with(|last| last.set(Some(entries_read)));

        // The rows that may be among the k nearest are read and measured
        // exactly: those no further than the k-th by its cell, and a
        // little over for what a cell does not say.
        let mut near = near;
        near.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        if let Some((kth, _)) = near.get(k.saturating_sub(1)).copied() {
            near.retain(|(metres, _)| *metres <= kth + 0.5);
        }
        let refs: Vec<crate::document::ObjRef> = near.iter().map(|(_, row)| *row).collect();
        let mut found: Vec<(f64, crate::document::ObjRef, Document)> = self
            .store
            .navigate_references(&refs)?
            .into_iter()
            .zip(refs)
            .filter_map(|(row, at)| {
                let row = row?;
                let metres = crate::geo::metres(from, crate::geo::pair(row.fields.get(field)?)?);
                (row.schema == query.collection && metres <= within).then_some((metres, at, row))
            })
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        found.truncate(k);
        Ok(Some(
            found
                .into_iter()
                .map(|(metres, _, mut row)| {
                    row.fields.insert("_score".to_string(), Value::Float(metres));
                    row
                })
                .collect(),
        ))
    }

    /// `nearest` of a `Point` field: the `k` rows nearest a place, nearest
    /// first, each with how far it is in metres as `._score`. With
    /// `within`, none further than that many metres. A row with no point
    /// is never found.
    fn apply_nearest_points(&self, documents: Vec<Document>, block: &NearestBlock) -> OQLResult<Vec<Document>> {
        let nothing = Document::new("__nearest_point__".to_string(), crate::document::Fields::default());
        let asked = self.evaluate_expression(&nothing, &block.query)?;
        if matches!(asked, Value::Null) {
            return Ok(Vec::new());
        }
        let from = crate::geo::point("nearest.query", &asked)?;
        let within = self.metres_asked_for(block)?;
        let name = block.field.path[0].as_str();
        let mut found: Vec<(f64, usize)> = documents
            .iter()
            .enumerate()
            .filter_map(|(at, document)| {
                let (latitude, longitude) = crate::geo::pair(document.fields.get(name)?)?;
                let metres = crate::geo::metres(from, (latitude, longitude));
                (metres <= within).then_some((metres, at))
            })
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        found.truncate(self.rows_asked_for(block)?);
        let mut documents: Vec<Option<Document>> = documents.into_iter().map(Some).collect();
        Ok(found
            .into_iter()
            .filter_map(|(metres, at)| {
                let mut document = documents[at].take()?;
                document.fields.insert("_score".to_string(), Value::Float(metres));
                Some(document)
            })
            .collect())
    }

    /// A query's operations by name, for `explain()`: what each one is, and
    /// whether it walks a relationship or runs a query of its own for every
    /// row, which is where the work of such a step is.
    fn steps_in_words(operations: &[Operation]) -> String {
        fn count(tree: &serde_json::Value, key: &str, found: &mut usize) {
            match tree {
                serde_json::Value::Object(fields) => {
                    for (name, inner) in fields {
                        *found += usize::from(name == key);
                        count(inner, key, found);
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|item| count(item, key, found)),
                _ => {}
            }
        }
        operations
            .iter()
            .map(|operation| {
                let tree = serde_json::to_value(operation).unwrap_or(serde_json::Value::Null);
                let name = match &tree {
                    serde_json::Value::String(name) => name.clone(),
                    serde_json::Value::Object(fields) => fields.keys().next().cloned().unwrap_or_default(),
                    _ => String::new(),
                };
                let name = match name.as_str() {
                    "Where" => "filter".to_string(),
                    "Nearest" => "search by vector".to_string(),
                    "GroupBy" => "group".to_string(),
                    "PartitionBy" => "partition".to_string(),
                    "LimitExpr" => "limit".to_string(),
                    "OffsetExpr" => "offset".to_string(),
                    other => other.to_lowercase(),
                };
                // The step's own name is the first key; what is counted is
                // what lies inside it.
                let inside = match &tree {
                    serde_json::Value::Object(fields) => fields.values().next().cloned(),
                    _ => None,
                }
                .unwrap_or(serde_json::Value::Null);
                let (mut walks, mut nested) = (0, 0);
                count(&inside, "Walk", &mut walks);
                count(&inside, "QueryExpression", &mut nested);
                let mut notes = Vec::new();
                if walks > 0 {
                    notes.push(format!("{walks} walk(s) for each row"));
                }
                if nested > 0 {
                    notes.push(format!("{nested} nested quer{} for each row", if nested == 1 { "y" } else { "ies" }));
                }
                if notes.is_empty() { name } else { format!("{name} ({})", notes.join(", ")) }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The vector a search is given. `None` when it is null: a search with
    /// no vector finds nothing, where anything else that is not a vector is
    /// a mistake.
    fn resolve_query_vector(&self, query_expression: &Expression) -> OQLResult<Option<Vec<f32>>> {
        let temp_doc = Document::new("__vector_query__".to_string(), crate::document::Fields::default());
        let query_value = self.evaluate_expression(&temp_doc, query_expression)?;
        if matches!(query_value, Value::Null) {
            return Ok(None);
        }
        query_value
            .as_vector()
            .map(|vector| Some(vector.into_owned()))
            .ok_or_else(|| OQLError::TypeError {
                expected: "nearest.query to be a vector: a list of numbers".to_string(),
                actual: query_value.type_name().to_string(),
            })
    }

    /// Evaluate a condition against a document
    fn walk_membership<'a>(left: &'a Expression, operator: &ComparisonOperator, right: &'a Expression)
        -> Option<(&'a str, &'a str, &'a str)>
    {
        let (ComparisonOperator::Contains, Expression::Literal(Literal::String(wanted)),
             Expression::ChainedAccess { base, field }) = (operator, right, left) else { return None };
        if field != "id" { return None; }
        let Expression::CollectionExpression { source, operations } = base.as_ref() else { return None };
        let Expression::FieldAccess(source) = source.as_ref() else { return None };
        let [Operation::Walk { path, depth: None, every: false, paths: false }] = operations.as_slice() else { return None };
        let ([source], [hop]) = (source.path.as_slice(), path.path.as_slice()) else { return None };
        Some((source, hop, wanted))
    }

    fn has_walk_membership(condition: &Condition) -> bool {
        match condition {
            Condition::Comparison { left, operator, right } => Self::walk_membership(left, operator, right).is_some(),
            Condition::And(a,b) | Condition::Or(a,b) => Self::has_walk_membership(a) || Self::has_walk_membership(b),
            Condition::Not(inner) => Self::has_walk_membership(inner),
        }
    }

    fn evaluate_condition(&self, document: &Document, condition: &Condition) -> OQLResult<bool> {
        match condition {
            Condition::Comparison {
                left,
                operator,
                right,
            } => {
                if let Some((source, hop, wanted)) = Self::walk_membership(left, operator, right) {
                    if let Some(Value::Reference(start)) = document.fields.get(source) {
                        if StatementGuard::active() && !CallFrame::any_active() && DocumentSystemField::from_name(source).is_none() {
                            // Once the source is a stored reference, the walk depends only on
                            // that object, the relationship being walked and the requested ID.
                            let key = (*start, hop.to_owned(), wanted.to_owned());
                            let known = STATEMENT.with(|s| {
                                let mut s = s.borrow_mut();
                                let answer = s.walk_membership.get(&key).copied();
                                if answer.is_some() { s.walk_counts.1 += 1; } else { s.walk_counts.0 += 1; }
                                answer
                            });
                            MANY_VALUED.with(|flag| flag.set(false));
                            if let Some(answer) = known { return Ok(answer); }
                            let reached = self.evaluate_expression(document, left)?;
                            MANY_VALUED.with(|flag| flag.set(false));
                            let answer = self.compare_values(&reached, operator, &Value::String(wanted.into()))?;
                            STATEMENT.with(|s| {
                                let mut s = s.borrow_mut();
                                if s.walk_membership.len() < 4096 { s.walk_membership.insert(key, answer); }
                            });
                            return Ok(answer);
                        }
                    }
                }
                // A plain field of the row against a constant, the commonest
                // comparison there is: the field is compared where it lies
                // instead of being copied out first.
                if let (Expression::FieldAccess(access), Expression::Literal(literal)) = (left, right) {
                    if let [name] = access.path.as_slice() {
                        if DocumentSystemField::from_name(name).is_none() {
                            match (document.fields.get(name), literal) {
                                // Text against text needs no copy of either.
                                (Some(Value::String(text)), Literal::String(wanted)) => {
                                    if let Some(answer) = text_matches(text, operator, wanted) {
                                        return Ok(answer);
                                    }
                                }
                                (
                                    Some(
                                        stored @ (Value::String(_)
                                        | Value::Integer(_)
                                        | Value::Float(_)
                                        | Value::Boolean(_)
                                        | Value::DateTime(_)
                                        | Value::Null),
                                    ),
                                    _,
                                ) => {
                                    return Ok(crate::value_semantics::matches(
                                        stored,
                                        operator,
                                        &self.literal_to_value(literal),
                                    ));
                                }
                                // A reference is there or it is not; which
                                // row it leads to does not matter to `null`.
                                (Some(stored @ Value::Reference(_)), Literal::Null) => {
                                    return Ok(crate::value_semantics::matches(
                                        stored,
                                        operator,
                                        &Value::Null,
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                MANY_VALUED.with(|flag| flag.set(false));
                let left_value = self.evaluate_expression(document, left)?;
                let left_many = MANY_VALUED.with(|flag| flag.replace(false))
                    && matches!(left, Expression::FieldAccess(_));
                let right_value = self.evaluate_expression(document, right)?;
                let right_many = MANY_VALUED.with(|flag| flag.replace(false))
                    && matches!(right, Expression::FieldAccess(_));
                // A path through a collection has a value for each row it
                // reaches. Whether "is it x" means any of them or all of
                // them is not for the engine to guess, and answering
                // "false" would hide the question.
                if matches!(
                    operator,
                    ComparisonOperator::Equal
                        | ComparisonOperator::NotEqual
                        | ComparisonOperator::LessThan
                        | ComparisonOperator::LessEqual
                        | ComparisonOperator::GreaterThan
                        | ComparisonOperator::GreaterEqual
                ) && ((left_many && !matches!(right_value, Value::List(_)))
                    || (right_many && !matches!(left_value, Value::List(_))))
                {
                    let (many, one) = if left_many { (left, right) } else { (right, left) };
                    return Err(Self::many_compared_with_one(many, one, operator));
                }
                self.compare_values(&left_value, operator, &right_value)
            }
            // Both connectives short-circuit, so a guard such as
            // `.kind == "a" && expensive_or_failing(.x)` never evaluates its
            // right side for rows the left side already decided.
            Condition::And(left, right) => Ok(self.evaluate_condition(document, left)?
                && self.evaluate_condition(document, right)?),
            Condition::Or(left, right) => Ok(self.evaluate_condition(document, left)?
                || self.evaluate_condition(document, right)?),
            Condition::Not(inner) => {
                let result = self.evaluate_condition(document, inner)?;
                Ok(!result)
            }
        }
    }

    /// Evaluate `left operator right`. Kept out of `evaluate_expression`,
    /// which calls itself for every level of nesting and of recursion, so
    /// that what this needs is not held on the stack at each of them.
    #[inline(never)]
    fn evaluate_arithmetic(
        &self,
        document: &Document,
        left: &Expression,
        operator: &crate::parser::BinaryOperator,
        right: &Expression,
    ) -> OQLResult<Value> {
        MANY_VALUED.with(|flag| flag.set(false));
        let left_value = self.evaluate_expression(document, left)?;
        let left_many = MANY_VALUED.with(|flag| flag.replace(false))
            && matches!(left, Expression::FieldAccess(_));
        let right_value = self.evaluate_expression(document, right)?;
        let right_many = MANY_VALUED.with(|flag| flag.replace(false))
            && matches!(right, Expression::FieldAccess(_));
        // Arithmetic needs one value on each side. A list joined to
        // a list with `+` is the exception, and stays.
        let joins_lists = matches!(operator, crate::parser::BinaryOperator::Add)
            && matches!((&left_value, &right_value), (Value::List(_), Value::List(_)));
        if (left_many || right_many) && !joins_lists {
            return Err(Self::arithmetic_on_many(left, operator, right, left_many));
        }
        self.evaluate_binary_operation(&left_value, operator, &right_value)
    }

    /// A query written inside an expression. Inside a function, a name
    /// that is one of its parameters is that parameter's rows or values,
    /// not a collection of the same name.
    #[inline(never)]
    fn evaluate_nested_query(&self, document: &Document, query: &OQLQuery) -> OQLResult<Value> {
        if let Some(rows) = CallFrame::collection(&query.collection) {
            return self.run_collection_operations(
                rows.as_ref().clone(),
                false,
                &query.operations,
                document,
                &query.collection,
            );
        }
        if matches!(CallFrame::value(&query.collection), Some(Value::List(_))) {
            return self.evaluate_collection_expression(
                document,
                &Expression::Identifier(query.collection.clone()),
                &query.operations,
            );
        }
        self.evaluate_query_expression(document, query)
    }

    /// A query that starts with a function call, `seniors(50).count()`.
    ///
    /// When the function's body is a query, that query runs as it would if
    /// written out, with every way of reading less open to it. Otherwise the
    /// value the function gives is the collection. What follows the call is
    /// then applied to the rows.
    fn execute_call_query(&self, query: &OQLQuery, args: &[Expression]) -> OQLResult<Vec<Document>> {
        let scope = Document::with_id(String::new(), String::new(), crate::document::Fields::default());
        let mut documents = if query.collection == crate::parser::ROWS_OF {
            match args {
                [rows] => self.rows_of_expression(&scope, rows)?,
                _ => Vec::new(),
            }
        } else {
            self.rows_of_call(&scope, query, args)?
        };
        let after = &query.operations[1..];
        let mut grouped = false;
        for (position, operation) in after.iter().enumerate() {
            if grouped
                && documents.is_empty()
                && matches!(operation, Operation::Select(_) | Operation::Having(_))
            {
                continue;
            }
            documents = match operation {
                Operation::Sort(sort) => self.sort_keeping(
                    documents,
                    sort,
                    Self::rows_kept_after_sort(after, position),
                )?,
                Operation::AggregateExpr { function, input }
                    if !Self::is_aggregate_name(function) =>
                {
                    self.apply_function_to_rows(
                        documents,
                        function,
                        input,
                        &query.collection,
                        &after[position + 1..],
                    )?
                }
                _ => self.apply_operation(documents, operation, &query.collection)?,
            };
            grouped |= matches!(operation, Operation::GroupBy(_));
        }
        Ok(documents)
    }

    /// The rows an expression stands for at the start of a query. Two
    /// collections joined with `+` are the rows of one followed by the rows
    /// of the other, every row kept, each still a row of its collection.
    fn rows_of_expression(&self, scope: &Document, expression: &Expression) -> OQLResult<Vec<Document>> {
        match expression {
            Expression::BinaryOp {
                left,
                operator: crate::parser::BinaryOperator::Add,
                right,
            } => {
                let mut rows = self.rows_of_expression(scope, left)?;
                rows.extend(self.rows_of_expression(scope, right)?);
                Ok(rows)
            }
            Expression::QueryExpression { query } => self.execute_query(query),
            // A bare name is a whole collection, unless a script gave the
            // name to something else.
            Expression::Identifier(name)
                if CallFrame::value(name).is_none() && self.schema_of(name)?.is_some() =>
            {
                self.execute_query(&OQLQuery {
                    collection: name.clone(),
                    operations: Vec::new(), ..Default::default()
                })
            }
            other => {
                let mut rows = Vec::new();
                self.push_source_rows(self.evaluate_expression(scope, other)?, "", &mut rows)?;
                Ok(rows.into_iter().map(SourceRow::into_document).collect())
            }
        }
    }

    /// The rows a function gives at the start of a query.
    fn rows_of_call(
        &self,
        scope: &Document,
        query: &OQLQuery,
        args: &[Expression],
    ) -> OQLResult<Vec<Document>> {
        let Some(function) = self.functions.get_user_function(&query.collection) else {
            return Err(self.unknown_function(&query.collection));
        };
        Ok(match &function.definition.body {
            Expression::QueryExpression { query: body } => {
                let frame = self.bind_arguments(scope, &function, args)?;
                let _guard = CallFrameGuard::enter(frame, &function.definition.name)?;
                self.execute_general_query(body)?
            }
            _ => {
                let value = self.evaluate_user_function(scope, &function, args)?;
                let mut rows = Vec::new();
                self.push_source_rows(value, &query.collection, &mut rows)?;
                rows.into_iter().map(SourceRow::into_document).collect()
            }
        })
    }

    /// The error for arithmetic on a path through a collection.
    fn arithmetic_on_many(
        left: &Expression,
        operator: &crate::parser::BinaryOperator,
        right: &Expression,
        left_many: bool,
    ) -> OQLError {
        use crate::parser::BinaryOperator;
        let written = |expression: &Expression| match expression {
            Expression::FieldAccess(access) => format!(".{}", access.path.join(".")),
            _ => "a value".to_string(),
        };
        let symbol = match operator {
            BinaryOperator::Add => "+",
            BinaryOperator::Subtract => "-",
            BinaryOperator::Multiply => "*",
            BinaryOperator::Divide => "/",
            BinaryOperator::Modulo => "%",
        };
        let many = written(if left_many { left } else { right });
        // `.children*.id` is the commonest way to arrive here: `*` written
        // to mean "any number of steps", as in a path language.
        let advice = match (operator, left, right) {
            (BinaryOperator::Multiply, Expression::FieldAccess(_), Expression::FieldAccess(_)) if left_many => {
                format!(
                    " `*` multiplies; it does not repeat a step. To follow {many} to any depth, \
                     write .walk({many})."
                )
            }
            _ => format!(
                " To combine them into one value first, use an aggregate such as \
                 {many_rows}.sum({last}), or shape each with {many_rows}.select {{ .. }}.",
                many_rows = match if left_many { left } else { right } {
                    Expression::FieldAccess(access) if access.path.len() > 1 => {
                        format!(".{}", access.path[..access.path.len() - 1].join("."))
                    }
                    _ => many.clone(),
                },
                last = match if left_many { left } else { right } {
                    Expression::FieldAccess(access) if access.path.len() > 1 => {
                        format!(".{}", access.path[access.path.len() - 1])
                    }
                    _ => "..".to_string(),
                },
            ),
        };
        OQLError::FunctionError {
            message: format!(
                "{many} passes through a collection, so it has many values and {symbol} needs one.{advice}"
            ),
        }
    }

    /// The error for comparing a path through a collection with one value.
    fn many_compared_with_one(
        many: &Expression,
        one: &Expression,
        operator: &ComparisonOperator,
    ) -> OQLError {
        let path = match many {
            Expression::FieldAccess(access) => access.path.clone(),
            _ => Vec::new(),
        };
        let written = format!(".{}", path.join("."));
        let symbol = match operator {
            ComparisonOperator::Equal => "==",
            ComparisonOperator::NotEqual => "!=",
            ComparisonOperator::LessThan => "<",
            ComparisonOperator::LessEqual => "<=",
            ComparisonOperator::GreaterThan => ">",
            _ => ">=",
        };
        let value = match one {
            Expression::Literal(Literal::String(text)) => format!("\"{text}\""),
            Expression::Literal(Literal::Integer(number)) => number.to_string(),
            Expression::Literal(Literal::Float(number)) => number.to_string(),
            Expression::Literal(Literal::Boolean(flag)) => flag.to_string(),
            Expression::Literal(Literal::Null) => "null".to_string(),
            _ => "value".to_string(),
        };
        let advice = if matches!(one, Expression::Literal(Literal::Null)) {
            format!("To ask whether there are any, write {written}.exists() or !{written}.exists().")
        } else {
            match path.split_last() {
                Some((last, before)) if !before.is_empty() => format!(
                    "To ask whether any of them does, write .{}.where {{ .{last} {symbol} {value} }}.exists(){}.",
                    before.join("."),
                    if matches!(operator, ComparisonOperator::Equal) {
                        format!(", or {written} contains {value}")
                    } else {
                        String::new()
                    }
                ),
                _ => format!(
                    "To ask whether any of them does, filter them and write {written}.where {{ .. }}.exists()."
                ),
            }
        };
        OQLError::FunctionError {
            message: format!(
                "{written} passes through a collection, so it has many values and {symbol} cannot \
                 compare it with one. {advice}"
            ),
        }
    }

    /// Evaluate an expression against a document
    fn evaluate_expression(
        &self,
        document: &Document,
        expression: &Expression,
    ) -> OQLResult<Value> {
        match expression {
            Expression::Identifier(name) => {
                // A bare name is a function parameter when one is in scope,
                // then a query parameter, and otherwise a field of the
                // current row.
                if let Some(value) = CallFrame::value(name) {
                    return Ok(value);
                }
                if let Some(row) = CallFrame::row(name) {
                    return Ok(Self::row_as_value(&row));
                }
                if let Some(rows) = CallFrame::collection(name) {
                    return Ok(Value::List(rows.iter().map(Self::row_as_value).collect()));
                }
                if name.starts_with('$') {
                    if let Some(value) = QueryParametersGuard::expression(name) {
                        return self.evaluate_expression(document, &value);
                    }
                    return Err(OQLError::Generic {
                        message: format!(
                            "query parameter {name} has no value; bind it before executing"
                        ),
                    });
                }
                // A bare word that is none of those and not a field the
                // row's collection declares names nothing. Reading it as
                // null would turn a slip into a wrong answer: a status
                // written without its quotes, a word from another language.
                if document.get_field(name).is_none()
                    && DocumentSystemField::from_name(name).is_none()
                    && !name.starts_with('_')
                    && document.schema != "group"
                {
                    if let Some(schema) = self.schema_of(&document.schema)? {
                        if !schema.fields.contains_key(name) && !self.is_relationship(&document.schema, name)? {
                            return Err(OQLError::SchemaValidation {
                                message: format!(
                                    "'{name}' is not a field of '{}', nor anything else with a name here. \
                                     Text is written in quotes",
                                    document.schema
                                ),
                            });
                        }
                    }
                }
                self.get_field_value(
                    document,
                    &FieldAccess {
                        path: vec![name.clone()],
                    },
                )
            }
            Expression::FieldAccess(field_access) => self.get_field_value(document, field_access),
            Expression::Literal(literal) => Ok(self.literal_to_value(literal)),
            Expression::FunctionCall { name, args } => {
                self.evaluate_function_call(document, name, args)
            }
            Expression::IfThenElse {
                condition,
                then_expr,
                else_expr,
            } => {
                let condition_result = self.evaluate_condition(document, condition)?;
                if condition_result {
                    self.evaluate_expression(document, then_expr)
                } else {
                    self.evaluate_expression(document, else_expr)
                }
            }
            Expression::Match { expr, arms } => {
                let expr_value = self.evaluate_expression(document, expr)?;
                self.evaluate_match_expression(document, &expr_value, arms)
            }
            Expression::LogicalAnd(left, right) => {
                let left_value = self.evaluate_expression(document, left)?;
                let left_bool = self.value_to_bool(&left_value)?;

                if !left_bool {
                    Ok(Value::Boolean(false))
                } else {
                    let right_value = self.evaluate_expression(document, right)?;
                    let right_bool = self.value_to_bool(&right_value)?;
                    Ok(Value::Boolean(right_bool))
                }
            }
            Expression::LogicalOr(left, right) => {
                // In a value position `a || b` yields the first operand that
                // is present and truthy, so `.nickname || .name` is a
                // fallback. With boolean operands this is ordinary OR.
                let left_value = self.evaluate_expression(document, left)?;
                if self.value_to_bool(&left_value)? {
                    Ok(left_value)
                } else {
                    self.evaluate_expression(document, right)
                }
            }
            Expression::LogicalNot(expr) => {
                let value = self.evaluate_expression(document, expr)?;
                let bool_value = self.value_to_bool(&value)?;
                Ok(Value::Boolean(!bool_value))
            }
            Expression::BinaryOp {
                left,
                operator,
                right,
            } => {
                self.evaluate_arithmetic(document, left, operator, right)
            }
            Expression::ArrayAccess { array, index } => {
                // A vector is indexed as the list of numbers it is.
                let array_value = self.evaluate_expression(document, array)?.vector_as_list();
                let index_value = self.evaluate_expression(document, index)?;
                self.evaluate_array_access(&array_value, &index_value)
            }
            Expression::ChainedAccess { base, field } => {
                // `param.path` on a row parameter is ordinary path access on
                // that row, with reference traversal and null-safety.
                if let Some((row, path)) = Self::row_parameter_path(expression) {
                    return self.get_field_value(&row, &FieldAccess { path });
                }
                // `rows.pay` for a collection parameter: the value for
                // each of its rows.
                if let Some(values) = self.parameter_values(expression)? {
                    return Ok(values);
                }
                // `tasks.state` on a row that a path step reached from a
                // task is that task's state.
                if let Some(Value::Object(origin)) = document.fields.get(ORIGIN_FIELD) {
                    if let Some(Value::String(collection)) = origin.get(ORIGIN_NAME) {
                        if let Some(kept) = Self::extract_scoped_path(expression, collection)
                            .and_then(|path| origin.get(&path.join(".")))
                        {
                            return Ok(kept.clone());
                        }
                    }
                }
                self.evaluate_named_path(document, expression, base, field)
            }
            Expression::Block(expressions) => {
                // Evaluate all expressions in the block and return the last one
                let mut last_value = Value::Null;
                for expr in expressions {
                    last_value = self.evaluate_expression(document, expr)?;
                }
                Ok(last_value)
            }
            Expression::ArrayLiteral(elements) => {
                let mut values = Vec::new();
                for element in elements {
                    let value = self.evaluate_expression(document, element)?;
                    values.push(value);
                }
                Ok(Value::List(values))
            }
            Expression::ObjectLiteral(fields) => {
                let mut object_fields = crate::document::Fields::default();
                for field in fields {
                    let value = self.evaluate_expression(document, &field.value)?;
                    object_fields.insert(field.name.clone(), value);
                }
                Ok(Value::Object(object_fields))
            }
            Expression::ConditionExpr(condition) => Ok(Value::Boolean(
                self.evaluate_condition(document, condition)?,
            )),
            Expression::QueryExpression { query } => {
                self.evaluate_nested_query(document, query)
            }
            Expression::CollectionExpression { source, operations } => {
                self.evaluate_collection_expression(document, source, operations)
            }
        }
    }

    /// `name.a.b` where nothing above has claimed `name`: not a function's
    /// parameter, and not a row some step was taken from.
    ///
    /// A field of the row called `name` is read as it always was. Failing
    /// that, a collection's name is a row of that collection when the row
    /// in hand is one, as in `staff.select { staff.pay }`; and it is the
    /// collection itself when no such row is in reach, as `units.budget`
    /// is in a query on staff: the value for every row.
    #[inline(never)]
    fn evaluate_named_path(
        &self,
        document: &Document,
        expression: &Expression,
        base: &Expression,
        field: &str,
    ) -> OQLResult<Value> {
        if let Some((name, path)) = Self::named_path(expression) {
            if !document.fields.contains_key(name) && DocumentSystemField::from_name(name).is_none() {
                if document.schema == name {
                    return self.get_field_value(document, &FieldAccess { path });
                }
                if self.schema_of(name)?.is_some() {
                    let rows = self.execute_general_query(&OQLQuery {
                        collection: name.to_string(),
                        operations: vec![Operation::Step(FieldAccess { path })], ..Default::default()
                    })?;
                    MANY_VALUED.with(|flag| flag.set(true));
                    return Ok(Value::List(
                        rows.into_iter()
                            .map(|row| match row.fields.get(SCALAR_ROW_FIELD) {
                                Some(value) => value.clone(),
                                None => Self::row_as_value(&row),
                            })
                            .collect(),
                    ));
                }
            }
        }
        let base_value = self.evaluate_expression(document, base)?;
        self.get_field_from_value(&base_value, field)
    }

    /// `name.a.b` as its name and its path.
    fn named_path(expression: &Expression) -> Option<(&str, Vec<String>)> {
        let mut path = Vec::new();
        let mut current = expression;
        while let Expression::ChainedAccess { base, field } = current {
            path.push(field.clone());
            current = base;
        }
        let Expression::Identifier(name) = current else {
            return None;
        };
        path.reverse();
        (!path.is_empty()).then_some((name.as_str(), path))
    }

    fn evaluate_collection_expression(
        &self,
        scope_document: &Document,
        source: &Expression,
        operations: &[Operation],
    ) -> OQLResult<Value> {
        // `staff.pay.sum()` in a query on staff: `staff.pay` is this row's
        // pay, one value, and there is nothing to add up. The writer most
        // likely meant every row's.
        if let (Some((name, path)), false) = (Self::named_path(source), operations.is_empty()) {
            if scope_document.schema == name
                && !scope_document.fields.contains_key(name)
                && CallFrame::row(name).is_none()
                && CallFrame::collection(name).is_none()
                && !scope_document.fields.contains_key(ORIGIN_FIELD)
            {
                return Err(OQLError::FunctionError {
                    message: format!(
                        "{name}.{path} here is one value, the {path} of the row being read, so \
                         there is nothing for what follows it to work on. For every row of \
                         {name}, name the field inside the operation, as in {name}.sum(.{last})",
                        path = path.join("."),
                        last = path.join("."),
                    ),
                });
            }
        }
        let collection_scope = match source {
            Expression::FieldAccess(field) => field
                .path
                .last()
                .cloned()
                .unwrap_or_else(|| "$collection".to_string()),
            Expression::Identifier(name) => name.clone(),
            _ => "$collection".to_string(),
        };
        // `.project.assignments.where { .. }.exists()` asks about the
        // project, not about the row holding the reference. Every row that
        // points at the same project gets the same answer, so it is worked
        // out once per project in a statement.
        if let Some(key) = Self::through_reference_key(scope_document, source, operations) {
            if let Some(known) =
                STATEMENT.with(|scope| scope.borrow().through_reference.get(&key).cloned())
            {
                return Ok(known);
            }
            let answer =
                self.evaluate_collection_from(scope_document, source, operations, collection_scope)?;
            STATEMENT.with(|scope| {
                scope
                    .borrow_mut()
                    .through_reference
                    .insert(key, answer.clone())
            });
            return Ok(answer);
        }
        self.evaluate_collection_from(scope_document, source, operations, collection_scope)
    }

    /// Count the objects of an embedded list that pass a filter, or say
    /// whether any does, without making a row of each.
    ///
    /// One row is reused: for each element, the fields the filter reads are
    /// put into it in place of the last element's. `None` when the question
    /// is not of this shape, and the general route answers it.
    /// `.notes.mins.sum()` or `.notes.sum(.mins)` where `notes` is a list
    /// of objects the row holds: one field of each element, reduced, read
    /// straight from the list. `None` when it is anything else, when an
    /// element's value is not a plain one, or when the reduction would
    /// fail: the general way then answers, or says why not.
    fn reduce_list_elements(
        scope_document: &Document,
        path: &[String],
        operations: &[Operation],
    ) -> Option<Value> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            return None;
        }
        let named;
        let (name, reduction) = match path {
            [name] => (name, operations),
            [name, leaf] => {
                named = Self::reduction_naming(leaf, operations)?;
                (name, named.as_slice())
            }
            _ => return None,
        };
        let (kind, field) = match reduction {
            [Operation::Sum(field)] => (AggregateKind::Sum, field),
            [Operation::Avg(field)] => (AggregateKind::Avg, field),
            [Operation::Min(field)] => (AggregateKind::Min, field),
            [Operation::Max(field)] => (AggregateKind::Max, field),
            _ => return None,
        };
        let [leaf] = field.path.as_slice() else {
            return None;
        };
        let Some(Value::List(items)) = scope_document.fields.get(name) else {
            return None;
        };
        let mut accumulator = Accumulator::new(kind);
        for item in items {
            let Value::Object(fields) = item else {
                return None;
            };
            match fields.get(leaf) {
                None | Some(Value::Null) => {}
                Some(Value::List(_) | Value::Object(_) | Value::Reference(_) | Value::GlobalReference(_)) => {
                    return None
                }
                Some(value) => accumulator.push(Some(ProjectedValueRef::Value(value))).ok()?,
            }
        }
        Some(accumulator.finish())
    }

    fn count_list_elements(
        &self,
        scope_document: &Document,
        path: &[String],
        operations: &[Operation],
        collection_scope: &str,
    ) -> OQLResult<Option<Value>> {
        let [name] = path else {
            return Ok(None);
        };
        let Some((last, filters)) = operations.split_last() else {
            return Ok(None);
        };
        if !matches!(last, Operation::Count | Operation::Exists) {
            return Ok(None);
        }
        let Some(Value::List(items)) = scope_document.fields.get(name) else {
            return Ok(None);
        };
        let mut conditions = Vec::with_capacity(filters.len());
        for operation in filters {
            match operation {
                Operation::Where(block) if !Self::operation_names(operation, &scope_document.schema) => {
                    conditions.push(&block.condition)
                }
                _ => return Ok(None),
            }
        }
        if !items.iter().all(|item| matches!(item, Value::Object(_))) {
            return Ok(None);
        }
        let Some(read) = self.fields_read_shared(collection_scope, operations) else {
            return Ok(None);
        };
        let reads_id = read.iter().any(|field| field == "id");
        // The row's own times stand in for an element's when neither is
        // read, so that the clock is not asked once for every row.
        let reads_times = read.iter().any(|field| {
            matches!(
                DocumentSystemField::from_name(field),
                Some(_) if field != "id"
            )
        });
        let fields = crate::document::Fields::with_capacity_and_hasher(read.len(), Default::default());
        let mut row = match reads_times {
            true => Document::with_id(String::new(), name.clone(), fields),
            false => Document {
                id: String::new(),
                schema: name.as_str().into(),
                fields,
                created_at: scope_document.created_at,
                updated_at: scope_document.updated_at,
                version: 1,
            },
        };
        let mut count = 0i64;
        'items: for (position, item) in items.iter().enumerate() {
            let Value::Object(fields) = item else {
                continue;
            };
            for field in read.iter() {
                match (fields.get(field), row.fields.get_mut(field)) {
                    (Some(value), Some(slot)) => slot.clone_from(value),
                    (Some(value), None) => {
                        row.fields.insert(field.clone(), value.clone());
                    }
                    (None, Some(_)) => {
                        row.fields.remove(field);
                    }
                    (None, None) => {}
                }
            }
            // An element with no id of its own is known by its place.
            if reads_id {
                row.id = position.to_string();
            }
            for condition in &conditions {
                if !self.evaluate_condition(&row, condition)? {
                    continue 'items;
                }
            }
            count += 1;
            if matches!(last, Operation::Exists) {
                break;
            }
        }
        Ok(Some(match last {
            Operation::Exists => Value::Boolean(count > 0),
            _ => Value::Integer(count),
        }))
    }

    /// The rows of a relationship that also refer to one named document,
    /// found from that document's side.
    ///
    /// `.assignments.where { .person == "p1" }` on a project asks which of
    /// the project's assignments are p1's. A project may have hundreds of
    /// assignments and p1 a handful, and the same person is usually asked
    /// about for many projects. So p1's assignments are read once in a
    /// statement and arranged by project, and each project is then one
    /// lookup. `None` when the question does not have this shape. The rows
    /// returned still have the filter applied to them.
    fn related_also_referring(
        &self,
        scope_document: &Document,
        path: &[String],
        operations: &[Operation],
    ) -> OQLResult<Option<Vec<Arc<Document>>>> {
        let Some(Operation::Where(block)) = operations.first() else {
            return Ok(None);
        };
        if !StatementGuard::active() || CallFrame::any_active() {
            return Ok(None);
        }
        // `.field == "id"` among the conditions that must all hold.
        fn named<'a>(condition: &'a Condition) -> Option<(&'a str, &'a str)> {
            match condition {
                Condition::Comparison {
                    left: Expression::FieldAccess(access),
                    operator: ComparisonOperator::Equal,
                    right: Expression::Literal(Literal::String(id)),
                } if access.path.len() == 1 => Some((access.path[0].as_str(), id.as_str())),
                Condition::And(left, right) => named(left).or_else(|| named(right)),
                _ => None,
            }
        }
        let Some((other_field, other_id)) = named(&block.condition) else {
            return Ok(None);
        };
        // The row the relationship is asked of: this one, or the one a
        // single reference leads to.
        let lent;
        let (holder, relationship): (&Document, &String) = match path {
            [relationship] => (scope_document, relationship),
            [reference, relationship] => {
                let Some(Value::Reference(target)) = scope_document.fields.get(reference) else {
                    return Ok(None);
                };
                let Some(target) = self.referenced_document(target)? else {
                    return Ok(None);
                };
                lent = target;
                (&lent, relationship)
            }
            _ => return Ok(None),
        };
        if holder.fields.contains_key(relationship) {
            return Ok(None);
        }
        let ReverseRelationship::Declared { source, field } =
            self.reverse_relationship(&holder.schema, relationship)?
        else {
            return Ok(None);
        };
        let Some(source_schema) = self.schema_of(&source)? else {
            return Ok(None);
        };
        let target_of = |name: &str| {
            let mut declared = source_schema.fields.get(name);
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            match declared {
                Some(FieldType::Reference(reference)) => Some(reference.target_schema.clone()),
                _ => None,
            }
        };
        let Some(other_target) = target_of(other_field) else {
            return Ok(None);
        };
        // The one field through which the relationship's rows refer to the
        // holder.
        let through = match field {
            Some(field) => field,
            None => {
                let mut referring = source_schema
                    .fields
                    .keys()
                    .filter(|name| target_of(name).as_deref() == Some(holder.schema.as_str()));
                match (referring.next(), referring.next()) {
                    (Some(only), None) => only.clone(),
                    _ => return Ok(None),
                }
            }
        };
        if through == other_field || target_of(&through).as_deref() != Some(holder.schema.as_str()) {
            return Ok(None);
        }

        let key = format!("{source}\u{0}{through}\u{0}{other_field}\u{0}{other_id}");
        let known = STATEMENT.with(|scope| scope.borrow().also_referring.get(&key).cloned());
        let by_holder = match known {
            Some(by_holder) => by_holder,
            None => {
                let rows = self.store.scan_referencing_documents_shared(
                    &other_target,
                    &other_id.to_string(),
                    Some(&source),
                    Some(other_field),
                )?;
                let mut by_holder: HashMap<String, Vec<Arc<Document>>> = HashMap::new();
                for row in rows {
                    let Some(reference @ Value::Reference(_)) = row.fields.get(&through) else {
                        continue;
                    };
                    if let Value::String(holder_id) = self.reference_as_id(reference)? {
                        by_holder.entry(holder_id.to_string()).or_default().push(row);
                    }
                }
                let by_holder = Arc::new(by_holder);
                STATEMENT.with(|scope| {
                    scope
                        .borrow_mut()
                        .also_referring
                        .insert(key, by_holder.clone())
                });
                by_holder
            }
        };
        Ok(Some(by_holder.get(&holder.id).cloned().unwrap_or_default()))
    }

    /// Whether an operation reads the enclosing row by naming its
    /// collection, as `.salary > people.salary` does inside a `people`
    /// query. One that does not is the same for every enclosing row. An
    /// operation this does not know how to look through counts as naming it.
    fn operation_names(operation: &Operation, collection: &str) -> bool {
        let expression = |node: &Expression| Self::expression_names(node, collection);
        match operation {
            Operation::Where(block) => Self::condition_names(&block.condition, collection),
            Operation::Having(block) => Self::condition_names(&block.condition, collection),
            Operation::Select(block) => block.fields.iter().any(|field| expression(&field.expression)),
            Operation::Sort(block) => block.fields.iter().any(|field| expression(&field.expression)),
            Operation::GroupBy(block) | Operation::PartitionBy(block) => {
                block.computed.iter().any(|key| expression(&key.expression))
            }
            Operation::AggregateExpr { input, .. } => expression(input),
            Operation::LimitExpr(count) | Operation::OffsetExpr(count) => expression(count),
            Operation::Limit(_)
            | Operation::Offset(_)
            | Operation::Distinct
            | Operation::Step(_)
            | Operation::First
            | Operation::Exists
            | Operation::Count
            | Operation::Sum(_)
            | Operation::Avg(_)
            | Operation::Min(_)
            | Operation::Max(_) => false,
            _ => true,
        }
    }

    fn condition_names(condition: &Condition, collection: &str) -> bool {
        match condition {
            Condition::Comparison { left, right, .. } => {
                Self::expression_names(left, collection) || Self::expression_names(right, collection)
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::condition_names(left, collection) || Self::condition_names(right, collection)
            }
            Condition::Not(inner) => Self::condition_names(inner, collection),
        }
    }

    fn expression_names(expression: &Expression, collection: &str) -> bool {
        let names = |node: &Expression| Self::expression_names(node, collection);
        match expression {
            Expression::Identifier(name) => name == collection,
            Expression::FieldAccess(access) => access.path.len() == 1 && access.path[0] == collection,
            Expression::Literal(_) => false,
            // A query inside reads the enclosing row when anything in it
            // names the collection, however deep.
            Expression::QueryExpression { query } => query
                .operations
                .iter()
                .any(|operation| Self::operation_names(operation, collection)),
            Expression::CollectionExpression { source, operations } => {
                names(source)
                    || operations
                        .iter()
                        .any(|operation| Self::operation_names(operation, collection))
            }
            Expression::FunctionCall { args, .. } => args.iter().any(names),
            Expression::IfThenElse { condition, then_expr, else_expr } => {
                Self::condition_names(condition, collection) || names(then_expr) || names(else_expr)
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => names(left) || names(right),
            Expression::LogicalNot(inner) => names(inner),
            Expression::ArrayAccess { array, index } => names(array) || names(index),
            Expression::ChainedAccess { base, .. } => names(base),
            Expression::Block(items) | Expression::ArrayLiteral(items) => items.iter().any(names),
            Expression::ObjectLiteral(fields) => fields.iter().any(|field| names(&field.value)),
            Expression::ConditionExpr(condition) => Self::condition_names(condition, collection),
            Expression::Match { .. } => true,
        }
    }

    /// What identifies the answer of a collection expression that starts by
    /// following a single reference: the document referred to, the rest of
    /// the path and the operations. `None` when the answer also depends on
    /// the row asking, because the operations name its collection.
    fn through_reference_key(
        scope_document: &Document,
        source: &Expression,
        operations: &[Operation],
    ) -> Option<(u64, Vec<u8>)> {
        let Expression::FieldAccess(field) = source else {
            return None;
        };
        let (first, rest) = field.path.split_first()?;
        if rest.is_empty() || !StatementGuard::active() || CallFrame::any_active() {
            return None;
        }
        let Some(Value::Reference(target)) = scope_document.fields.get(first) else {
            return None;
        };
        let asked = bincode::serialize(&(rest, operations, &scope_document.schema)).ok()?;
        let names_asker = operations
            .iter()
            .any(|operation| Self::operation_names(operation, &scope_document.schema));
        (!names_asker).then(|| (target.packed(), asked))
    }

    /// [`Self::evaluate_collection_expression`] without looking for an
    /// answer already given.
    fn evaluate_collection_from(
        &self,
        scope_document: &Document,
        source: &Expression,
        operations: &[Operation],
        collection_scope: String,
    ) -> OQLResult<Value> {
        if matches!(source, Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR) {
            return self.rows_so_far(scope_document, operations, &collection_scope);
        }
        // `.people.salary.median()` is `.people.median(.salary)`, which
        // every way of reading less already understands.
        if let Expression::FieldAccess(field) = source {
            if let Some((last, before)) = field.path.split_last().filter(|(_, before)| !before.is_empty()) {
                if let Some(named) = Self::reduction_naming(last, operations) {
                    let reached = match self.schema_of(&scope_document.schema)? {
                        Some(schema) => self.path_place(&Place::Rows(schema), before).ok(),
                        None => None,
                    };
                    if let Some(Place::Rows(rows)) = reached {
                        if self.holds_one_value(&rows.name, last)? {
                            return self.evaluate_collection_from(
                                scope_document,
                                &Expression::FieldAccess(FieldAccess { path: before.to_vec() }),
                                &named,
                                before.last().cloned().unwrap_or(collection_scope),
                            );
                        }
                    }
                }
            }
        }
        let from_origin = match source {
            Expression::FieldAccess(field) if field.path.len() >= 2 => {
                self.path_keeping_origin(scope_document, &field.path, operations)?
            }
            _ => None,
        };
        if let (Expression::FieldAccess(field), None) = (source, &from_origin) {
            if let Some(answer) = self.related_count(scope_document, &field.path, operations)? {
                return Ok(answer);
            }
            if let Some(answer) = self.related_directly(scope_document, &field.path, operations)? {
                return Ok(answer);
            }
            if let Some(answer) =
                self.related_nearest(scope_document, &field.path, operations, &collection_scope)?
            {
                return Ok(answer);
            }
        }
        if let (Expression::FieldAccess(field), None) = (source, &from_origin) {
            if let Some(answer) =
                self.count_list_elements(scope_document, &field.path, operations, &collection_scope)?
            {
                return Ok(answer);
            }
            if let Some(answer) = Self::reduce_list_elements(scope_document, &field.path, operations) {
                return Ok(answer);
            }
        }
        let from_other_side = match source {
            Expression::FieldAccess(field) if field.path != ["*"] => {
                self.related_also_referring(scope_document, &field.path, operations)?
            }
            _ => None,
        };
        // The rows were found by the one equality the filter asks, so
        // whether there are any, or how many, needs none of them copied.
        if let (Some(rows), [Operation::Where(block), last @ (Operation::Exists | Operation::Count)]) =
            (&from_other_side, operations)
        {
            if matches!(block.condition, Condition::Comparison { .. }) {
                return Ok(match last {
                    Operation::Exists => Value::Boolean(!rows.is_empty()),
                    _ => Value::Integer(rows.len() as i64),
                });
            }
        }
        let (documents, single) = match source {
            // An operation written with no receiver, evaluated for a group
            // row, applies to that group's rows.
            Expression::Identifier(name) if name == crate::parser::CURRENT_ROWS => {
                // After `partition_by`, the rows in hand are the partition
                // of the row being shaped.
                let partition = WindowFrame::partition_of(scope_document);
                if scope_document.schema != "group" && partition.is_none() {
                    return Err(OQLError::FunctionError {
                        message: "an operation with nothing before it needs a collection to \
                                  apply to; here it has only a single row. Write the collection \
                                  it applies to, as in .items.where { .. }"
                            .to_string(),
                    });
                }
                // The group's rows are shared by everything asked of the
                // group. Leading filters run against them where they are,
                // so only rows that pass are copied, and none for a count.
                let rows = match partition {
                    Some((frame, partition)) => frame.rows_of(partition),
                    None => Self::group_rows(scope_document)?,
                };
                let filters = operations
                    .iter()
                    .take_while(|operation| {
                        matches!(operation, Operation::Where(_))
                            && !Self::operation_names(operation, &scope_document.schema)
                    })
                    .count();
                if filters == 0 {
                    (rows.as_ref().clone(), false)
                } else {
                    let mut passing = Vec::new();
                    'rows: for row in rows.iter() {
                        for operation in &operations[..filters] {
                            if let Operation::Where(block) = operation {
                                if !self.evaluate_condition(row, &block.condition)? {
                                    continue 'rows;
                                }
                            }
                        }
                        passing.push(row);
                    }
                    if matches!(&operations[filters..], [Operation::Count]) {
                        return Ok(Value::Integer(passing.len() as i64));
                    }
                    return self.run_collection_operations(
                        passing.into_iter().cloned().collect(),
                        false,
                        &operations[filters..],
                        scope_document,
                        &collection_scope,
                    );
                }
            }
            // The values of one field across a group, reduced: the same
            // aggregate the group would compute if the field were named.
            Expression::FieldAccess(field)
                if scope_document.schema == "group"
                    && field.path.len() == 1
                    && !scope_document.fields.contains_key(&field.path[0])
                    && scope_document.fields.contains_key("_group_rows")
                    && Self::reduction_naming(&field.path[0], operations).is_some()
                    && Self::group_rows(scope_document)?
                        .first()
                        .map(|row| self.holds_one_value(&row.schema, &field.path[0]))
                        .transpose()?
                        .unwrap_or(false) =>
            {
                let rows = Self::group_rows(scope_document)?;
                let path = field.path.clone();
                return match Self::reduction_naming(&field.path[0], operations).as_deref() {
                    Some([Operation::Sum(_)]) => self.aggregate_rows(&rows, "sum", &AggregateInput::Path(path)),
                    Some([Operation::Avg(_)]) => self.aggregate_rows(&rows, "avg", &AggregateInput::Path(path)),
                    Some([Operation::Min(_)]) => self.aggregate_rows(&rows, "min", &AggregateInput::Path(path)),
                    Some([Operation::Max(_)]) => self.aggregate_rows(&rows, "max", &AggregateInput::Path(path)),
                    Some([Operation::AggregateExpr { function, input }]) => self.aggregate_rows(
                        &rows,
                        function,
                        &match input {
                            Expression::FieldAccess(_) => AggregateInput::Path(path),
                            other => AggregateInput::Expression(other.clone()),
                        },
                    ),
                    _ => unreachable!("reduction_naming gives one aggregate"),
                };
            }
            // On a group row, a path that is not one of its keys starts
            // from each of the rows the group stands for.
            Expression::FieldAccess(field)
                if scope_document.schema == "group"
                    && !field.path.is_empty()
                    && field.path != ["*"]
                    && !scope_document.fields.contains_key(&field.path[0])
                    && !scope_document.fields.contains_key(&field.path.join("_"))
                    && scope_document.fields.contains_key("_group_rows") =>
            {
                let fields = self.fields_read_by_operations(&collection_scope, operations);
                let mut reached = Vec::new();
                for row in Self::group_rows(scope_document)?.iter() {
                    reached.extend(
                        self.path_source_rows_reading(row, &field.path, fields.as_deref())?.0,
                    );
                }
                (reached, false)
            }
            // `.tasks.worklog.select { minutes, state: tasks.state }`: the
            // operations name a collection the path passes through, so each
            // row reached keeps what they read of the row it came from.
            Expression::FieldAccess(_) if from_origin.is_some() => {
                (from_origin.unwrap_or_default(), false)
            }
            // `rows.reports` inside a function: a path from each row the
            // parameter holds, which are still rows of their collection.
            Expression::ChainedAccess { .. } if Self::parameter_rows(source).is_some() => {
                let (rows, path) = Self::parameter_rows(source).unwrap_or_default();
                let fields = self.fields_read_by_operations(&collection_scope, operations);
                let mut reached = Vec::new();
                for row in rows.iter() {
                    reached.extend(self.path_source_rows_reading(row, &path, fields.as_deref())?.0);
                }
                (reached, false)
            }
            Expression::FieldAccess(_) if from_other_side.is_some() => {
                let rows = from_other_side.unwrap_or_default();
                (rows.iter().map(|row| row.as_ref().clone()).collect(), false)
            }
            Expression::FieldAccess(field) if field.path != ["*"] => {
                // What the operations read of the rows they are given.
                let fields = self.fields_read_by_operations(&collection_scope, operations);
                self.path_source_rows_reading(scope_document, &field.path, fields.as_deref())?
            }
            _ => {
                let value = self.evaluate_expression(scope_document, source)?;
                let single = !matches!(value, Value::List(_));
                let mut rows = Vec::new();
                self.push_source_rows(value, &collection_scope, &mut rows)?;
                (rows.into_iter().map(|row| row.document).collect(), single)
            }
        };
        self.run_collection_operations(documents, single, operations, scope_document, &collection_scope)
    }

    /// Answer `.relationship.where { .. }.count()` or `.exists()` for one
    /// row from a tally made once for every row.
    ///
    /// Asked for a few rows, the relationship's index is the cheapest way to
    /// answer. Asked for every row of a collection, it is far cheaper to
    /// read the referring collection once and count per referenced
    /// document, so after enough rows have asked the same question in one
    /// statement the tally is built and the rest are answered from it.
    /// `None` leaves the question to the general path, which defines the
    /// answer.
    fn related_count(
        &self,
        row: &Document,
        path: &[String],
        operations: &[Operation],
    ) -> OQLResult<Option<Value>> {
        let [name] = path else {
            return Ok(None);
        };
        let Some((last, filters)) = operations.split_last() else {
            return Ok(None);
        };
        // What is asked of the related rows: how many there are, or one
        // aggregate of one of their fields.
        if !matches!(
            last,
            Operation::Count | Operation::Exists
        ) && !matches!(
            last,
            Operation::Sum(field) | Operation::Avg(field) | Operation::Min(field) | Operation::Max(field)
                if field.path.len() == 1
        ) {
            return Ok(None);
        }
        // A filter storage can apply serves any of these. One that only
        // the evaluator can apply serves a count, provided it asks nothing
        // of the row whose related rows are being counted.
        let counting = matches!(last, Operation::Count | Operation::Exists);
        if !filters.iter().all(|operation| {
                matches!(operation, Operation::Where(block)
                    if Self::is_pipeline_safe_condition(&block.condition, None)
                        || (counting && !Self::operation_names(operation, &row.schema)))
            })
            || !StatementGuard::active()
            || row.fields.contains_key(name)
            || DocumentSystemField::from_name(name).is_some()
        {
            return Ok(None);
        }
        // The name the tally goes under says what was asked. Every row of a
        // statement asks through the same expression, so the name is made
        // once for it: found by where the operations are, confirmed by
        // what they are.
        let place = (operations.as_ptr() as usize, operations.len());
        let remembered = STATEMENT.with(|scope| {
            scope
                .borrow()
                .related_keys
                .get(&place)
                .filter(|(asked, schema, relationship, _)| {
                    asked.as_slice() == operations && *schema == row.schema && relationship == name
                })
                .map(|(_, _, _, key)| key.clone())
        });
        let key = match remembered {
            Some(key) => key,
            None => {
                let measure = match last {
                    Operation::Count | Operation::Exists => "count".to_string(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                let key: Arc<str> = format!(
                    "{}\u{0}{}\u{0}{}\u{0}{}",
                    row.schema,
                    name,
                    serde_json::to_string(filters).unwrap_or_default(),
                    measure
                )
                .into();
                STATEMENT.with(|scope| {
                    scope.borrow_mut().related_keys.insert(
                        place,
                        (
                            operations.to_vec(),
                            row.schema.to_string(),
                            name.clone(),
                            key.clone(),
                        ),
                    )
                });
                key
            }
        };
        // A tally with a filter only the evaluator can apply evaluates it
        // for every referring row, so it has to be asked for by a fair
        // share of that many rows before it is the cheaper way.
        let evaluated = !filters.iter().all(|operation| {
            matches!(operation, Operation::Where(block) if Self::is_pipeline_safe_condition(&block.condition, None))
        });
        let worth_it = if !evaluated {
            ROWS_BEFORE_TALLY
        } else {
            match self.reverse_relationship(&row.schema, name)? {
                ReverseRelationship::Declared { source, .. } => self
                    .store
                    .collection_len(&source)?
                    .map_or(usize::MAX, |rows| (rows / 16).max(ROWS_BEFORE_TALLY)),
                _ => usize::MAX,
            }
        };
        let known = STATEMENT.with(|scope| {
            let mut scope = scope.borrow_mut();
            match scope.related_counts.entry(key.clone()).or_insert(RelatedCounts::Asked(0)) {
                RelatedCounts::Asked(times) => {
                    *times += 1;
                    (*times > worth_it).then_some(None)
                }
                RelatedCounts::Unavailable => None,
                RelatedCounts::Ready(tally) => Some(Some(tally.clone())),
            }
        });
        let tally = match known {
            None => return Ok(None),
            Some(Some(tally)) => tally,
            Some(None) => {
                let tally = self
                    .tally_related(&row.schema, name, filters, last)?
                    .map(Arc::new);
                STATEMENT.with(|scope| {
                    scope.borrow_mut().related_counts.insert(
                        key,
                        match &tally {
                            Some(tally) => RelatedCounts::Ready(tally.clone()),
                            None => RelatedCounts::Unavailable,
                        },
                    )
                });
                match tally {
                    Some(tally) => tally,
                    None => return Ok(None),
                }
            }
        };
        let Some(reference) = self.store.object_ref_of(&row.schema, &row.id)? else {
            return Ok(None);
        };
        // A document nothing refers to has no entry: its related rows are
        // the empty collection, and each aggregate has an answer for that.
        let found = tally.get(&reference);
        Ok(Some(match last {
            Operation::Exists => {
                Value::Boolean(matches!(found, Some(Value::Integer(count)) if *count > 0))
            }
            Operation::Count | Operation::Sum(_) => found.cloned().unwrap_or(Value::Integer(0)),
            _ => found.cloned().unwrap_or(Value::Null),
        }))
    }

    /// Answer `.relationship.where { .. }.count()`, or another aggregate of
    /// one field, for one row by reading the related rows where storage
    /// holds them, without copying them into a collection first.
    ///
    /// The path may pass through several relationships, as in
    /// `.children.products.count()`. The rows are the ones the general path
    /// reaches, through the same index, so the answer is the same. `None`
    /// leaves the question to it.
    fn related_directly(
        &self,
        row: &Document,
        path: &[String],
        operations: &[Operation],
    ) -> OQLResult<Option<Value>> {
        let Some((last, filters)) = operations.split_last() else {
            return Ok(None);
        };
        let (function, measured) = match last {
            Operation::Count | Operation::Exists => ("count", None),
            Operation::Sum(field) if field.path.len() == 1 => ("sum", Some(&field.path[0])),
            Operation::Avg(field) if field.path.len() == 1 => ("avg", Some(&field.path[0])),
            Operation::Min(field) if field.path.len() == 1 => ("min", Some(&field.path[0])),
            Operation::Max(field) if field.path.len() == 1 => ("max", Some(&field.path[0])),
            _ => return Ok(None),
        };
        let mut conditions = Vec::with_capacity(filters.len());
        for operation in filters {
            match operation {
                // Any condition will do that asks nothing of the row whose
                // related rows these are: it is evaluated for each related
                // row exactly as it would be once they were copied.
                Operation::Where(block)
                    if Self::is_pipeline_safe_condition(&block.condition, None)
                        || !Self::operation_names(operation, &row.schema) =>
                {
                    conditions.push(&block.condition)
                }
                _ => return Ok(None),
            }
        }
        if path.is_empty() || !COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            return Ok(None);
        }
        // A name the row holds a value for is that value, not a
        // relationship: nothing more need be worked out to say so.
        if row.fields.contains_key(&path[0]) {
            return Ok(None);
        }
        // How many there are, with nothing asked of them, is in the index:
        // no related row need be read.
        if conditions.is_empty() && measured.is_none() {
            if let Some(count) = self.count_referrers(row, path)? {
                return Ok(Some(match last {
                    Operation::Exists => Value::Boolean(count > 0),
                    _ => Value::Integer(count as i64),
                }));
            }
        }
        let Some(kind) = AggregateKind::named(function, measured.is_none()) else {
            return Ok(None);
        };

        // Follow each step from every row reached so far. A step must be a
        // relationship: a stored field of that name is read differently.
        let mut reached: Option<Vec<Arc<Document>>> = None;
        let mut source_schema = String::new();
        // What is read of the rows each step reaches: of the last, the
        // field measured and what the filters read; of the others,
        // nothing but which rows they are. A store that would have to
        // decode a row decodes only that much of it.
        let read_of_last: Option<Vec<String>> = match filters.is_empty() {
            true => Some(measured.into_iter().cloned().collect()),
            // Asked of the filters and the measure together: filters alone
            // would leave the rows whole, and every field of them wanted.
            false => self
                .fields_read_by_operations(path.last().map_or("", String::as_str), operations)
                .map(|mut read| {
                    read.extend(measured.into_iter().cloned());
                    read
                }),
        };
        for (step, segment) in path.iter().enumerate() {
            if DocumentSystemField::from_name(segment).is_some() {
                return Ok(None);
            }
            let read: Option<&[String]> = match step + 1 == path.len() {
                true => read_of_last.as_deref(),
                false => Some(&[]),
            };
            let mut next = Vec::new();
            let mut follow = |document: &Document| -> OQLResult<bool> {
                // A stored field of that name is read differently. A row
                // decoded only in part may not hold it, so the schema is
                // asked as well.
                if document.fields.contains_key(segment)
                    || self
                        .schema_of(&document.schema)?
                        .is_some_and(|schema| schema.fields.contains_key(segment))
                {
                    return Ok(false);
                }
                let ReverseRelationship::Declared { source, field } =
                    self.reverse_relationship(&document.schema, segment)?
                else {
                    return Ok(false);
                };
                next.extend(match read {
                    Some(read) => self.store.scan_referencing_documents_reading(
                        &document.schema,
                        &document.id,
                        Some(&source),
                        field.as_deref(),
                        read,
                    )?,
                    None => self.store.scan_referencing_documents_shared(
                        &document.schema,
                        &document.id,
                        Some(&source),
                        field.as_deref(),
                    )?,
                });
                if source_schema != source {
                    source_schema = source;
                }
                Ok(true)
            };
            let followed = match &reached {
                None => follow(row)?,
                Some(documents) => {
                    let mut all = true;
                    for document in documents {
                        if !follow(document)? {
                            all = false;
                            break;
                        }
                    }
                    all
                }
            };
            if !followed {
                return Ok(None);
            }
            reached = Some(next);
        }
        let related = reached.unwrap_or_default();

        // An aggregate of a field is taken only where the field's declared
        // type makes it one the accumulator and the evaluator agree on.
        if let Some(name) = measured {
            let Some(schema) = self.schema_of(&source_schema)? else {
                return Ok(None);
            };
            let mut declared = schema.fields.get(name);
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            let fits = match declared {
                Some(FieldType::Integer | FieldType::Float) => true,
                Some(FieldType::String | FieldType::DateTime) => matches!(function, "min" | "max"),
                _ => false,
            };
            if !fits || related.iter().any(|document| document.schema != source_schema) {
                return Ok(None);
            }
        }

        let mut accumulator = Accumulator::new(kind);
        'related: for document in &related {
            for condition in &conditions {
                if !self.evaluate_condition(document, condition)? {
                    continue 'related;
                }
            }
            match measured {
                None => accumulator.count += 1,
                Some(name) => {
                    accumulator.push(document.fields.get(name).map(ProjectedValueRef::Value))?
                }
            }
            // One row is enough to know that some exist.
            if matches!(last, Operation::Exists) {
                break;
            }
        }
        Ok(Some(match last {
            Operation::Exists => Value::Boolean(accumulator.count > 0),
            _ => accumulator.finish(),
        }))
    }

    /// How many rows are reached from `row` by following each relationship
    /// of `path` backwards, counted from their references alone. `None` when
    /// a step is not a relationship or the store cannot say.
    fn count_referrers(&self, row: &Document, path: &[String]) -> OQLResult<Option<usize>> {
        let mut collection = row.schema.to_string();
        let mut reached = Vec::new();
        for (step, segment) in path.iter().enumerate() {
            // A declared field is read as itself, and no row holds a field
            // its schema does not declare.
            if DocumentSystemField::from_name(segment).is_some()
                || !self
                    .schema_of(&collection)?
                    .is_some_and(|schema| !schema.fields.contains_key(segment))
            {
                return Ok(None);
            }
            let ReverseRelationship::Declared { source, field } =
                self.reverse_relationship(&collection, segment)?
            else {
                return Ok(None);
            };
            if step == 0 {
                let Some(at) = self.store.object_ref_of(&collection, &row.id)? else {
                    return Ok(None);
                };
                reached.push(at);
            }
            let Some(referrers) = self.store.walk_referrers(&reached, &source, field.as_deref())?
            else {
                return Ok(None);
            };
            reached = referrers.into_iter().flatten().collect();
            collection = source;
        }
        REFERENCE_COUNTS_RUN.with(|count| count.set(count.get() + 1));
        Ok(Some(reached.len()))
    }

    /// Count, or aggregate one field of, the documents that refer to each
    /// document of `target` through the relationship `name` and pass
    /// `filters`, in one pass over the referring collection. `None` when one
    /// pass cannot give the answer the relationship's index gives.
    fn tally_related(
        &self,
        target: &str,
        name: &str,
        filters: &[Operation],
        measure: &Operation,
    ) -> OQLResult<Option<HashMap<ObjRef, Value>>> {
        let ReverseRelationship::Declared { source, field } =
            self.reverse_relationship(target, name)?
        else {
            return Ok(None);
        };
        let Some(schema) = self.schema_of(&source)? else {
            return Ok(None);
        };
        // The relationship must run through exactly one plain reference
        // field. Through a list, an embedded object, or several fields, a
        // document can refer to its target in ways one column does not show.
        fn mentions(field_type: &FieldType, target: &str) -> bool {
            match field_type {
                FieldType::Reference(reference) => reference.target_schema == target,
                FieldType::Optional(inner) | FieldType::List(inner) => mentions(inner, target),
                _ => false,
            }
        }
        fn plain(field_type: &FieldType, target: &str) -> bool {
            match field_type {
                FieldType::Reference(reference) => reference.target_schema == target,
                FieldType::Optional(inner) => plain(inner, target),
                _ => false,
            }
        }
        let embedded = schema.constraints.iter().any(|constraint| {
            matches!(constraint, crate::schema::SchemaConstraint::Shape { fields, .. }
                if fields.iter().any(|(_, field_type)| mentions(field_type, target)))
        });
        let referring: Vec<&String> = schema
            .fields
            .iter()
            .filter(|(_, field_type)| mentions(field_type, target))
            .map(|(field, _)| field)
            .collect();
        let through = match (&field, referring.as_slice()) {
            (Some(field), _) if schema.fields.get(field).is_some_and(|declared| plain(declared, target)) => {
                field.clone()
            }
            (None, [only]) if !embedded && plain(&schema.fields[*only], target) => (*only).clone(),
            _ => return Ok(None),
        };
        // An aggregate of a field must be one every row can take part in:
        // one pass meets every row, where the index meets only the rows of
        // the documents asked about, so a value that fails must be
        // impossible rather than merely absent so far.
        let (function, measured) = match measure {
            Operation::Sum(field) => ("sum", Some(field)),
            Operation::Avg(field) => ("avg", Some(field)),
            Operation::Min(field) => ("min", Some(field)),
            Operation::Max(field) => ("max", Some(field)),
            _ => ("count", None),
        };
        if let Some(field) = measured {
            let mut declared = field.path.first().and_then(|name| schema.fields.get(name));
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            let fits = match declared {
                Some(FieldType::Integer | FieldType::Float) => true,
                Some(FieldType::String | FieldType::DateTime) => {
                    matches!(function, "min" | "max")
                }
                _ => false,
            };
            if !fits {
                return Ok(None);
            }
        }
        // One pass over the referring collection, counting or aggregating
        // per referenced document. The tests switch this off with the other
        // column paths to get the answer the index gives.
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) || self.store.has_pending_writes()? {
            return Ok(None);
        }
        let (predicates, residual) = Self::split_storage_filters(&source, &schema, filters);
        if !residual.is_empty() {
            // A filter storage cannot apply: count with the evaluator, over
            // the rows where the store holds them.
            if measured.is_some() {
                return Ok(None);
            }
            let compiling =
                COMPILED_FILTERS.with(std::cell::Cell::get) && !CallFrame::any_active();
            let tests: Vec<Option<crate::compiled::RowTest>> = filters
                .iter()
                .map(|operation| match operation {
                    Operation::Where(block) if compiling => {
                        crate::compiled::row_test(&block.condition, &source, true, self)
                    }
                    _ => None,
                })
                .collect();
            let mut tally: HashMap<ObjRef, i64> = HashMap::new();
            // One row: counted, or passed over, or `false` to leave the
            // whole tally to the route that looks only at the rows asked
            // for.
            let mut count = |row: &Document, at: Option<ObjRef>, whole: bool| -> OQLResult<bool> {
                let Some(Value::Reference(reference)) = row.fields.get(&through) else {
                    return Ok(true);
                };
                for (operation, test) in filters.iter().zip(&tests) {
                    let Operation::Where(block) = operation else {
                        return Ok(false);
                    };
                    if let Some(passed) = test.as_ref().and_then(|test| test(row, at)) {
                        COMPILED_ROWS.with(|rows| rows.set(rows.get() + 1));
                        match passed {
                            true => continue,
                            false => return Ok(true),
                        }
                    }
                    // The evaluator needs the whole row, and a row that
                    // cannot be judged might belong to a document nobody
                    // asks about.
                    match whole.then(|| self.evaluate_condition(row, &block.condition)) {
                        Some(Ok(true)) => {}
                        Some(Ok(false)) => return Ok(true),
                        Some(Err(_)) | None => return Ok(false),
                    }
                }
                *tally.entry(*reference).or_insert(0) += 1;
                Ok(true)
            };
            if let Some(stored) = self.store.scan_documents_shared(&source)? {
                for row in stored.iter() {
                    if !count(row, None, true)? {
                        return Ok(None);
                    }
                }
            } else {
                // The store does not hold these rows ready. Compiled
                // filters say which fields they read, so only those are
                // asked for; whether an earlier read left the rows held
                // then makes no difference to the route taken.
                if tests.iter().any(Option::is_none) || self.store.has_pending_writes()? {
                    return Ok(None);
                }
                let mut fields = vec![through.clone()];
                for operation in filters {
                    let Operation::Where(block) = operation else {
                        return Ok(None);
                    };
                    crate::compiled::fields_tested(&block.condition, &mut fields);
                }
                let Some((_, rows)) = self.store.collection_object_refs(&source)? else {
                    return Ok(None);
                };
                for chunk in rows.chunks(4096) {
                    let read = self.store.navigate_references_projection(chunk, &fields)?;
                    for (at, row) in chunk.iter().zip(read) {
                        if let Some(row) = row {
                            if !count(&row, Some(*at), false)? {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            return Ok(Some(
                tally
                    .into_iter()
                    .map(|(reference, count)| (reference, Value::Integer(count)))
                    .collect(),
            ));
        }
        let Some(kind) = AggregateKind::named(function, measured.is_none()) else {
            return Ok(None);
        };
        // Counting needs only which document each row refers to. When an
        // index holds that after the filtered fields, it answers without a
        // row being read.
        if measured.is_none() {
            if let Some(tally) = self.tally_from_index(&source, &through, &predicates)? {
                return Ok(Some(tally));
            }
        }
        let mut fields = vec![through.clone()];
        fields.extend(measured.and_then(|field| field.path.first().cloned()));
        let Some(batches) =
            self.store
                .scan_projected_batches(&source, &predicates, &fields, 4096)?
        else {
            return Ok(None);
        };
        let mut tally: HashMap<ObjRef, Accumulator> = HashMap::new();
        for batch in &batches {
            for row in batch.rows() {
                let (mut referenced, mut value) = (None, None);
                for (name, cell) in row.fields() {
                    if name == through {
                        referenced = Some(cell);
                    } else {
                        value = Some(cell);
                    }
                }
                let reference = match referenced {
                    Some(ProjectedValueRef::Reference(reference)) => reference,
                    Some(ProjectedValueRef::Value(Value::Reference(reference))) => *reference,
                    None | Some(ProjectedValueRef::Null | ProjectedValueRef::Value(Value::Null)) => {
                        continue
                    }
                    // A value that is not a reference is not something this
                    // tally understands.
                    Some(_) => return Ok(None),
                };
                let accumulator = tally
                    .entry(reference)
                    .or_insert_with(|| Accumulator::new(kind));
                match measured {
                    None => accumulator.count += 1,
                    Some(_) => accumulator.push(value)?,
                }
            }
        }
        Ok(Some(
            tally
                .into_iter()
                .map(|(reference, accumulator)| (reference, accumulator.finish()))
                .collect(),
        ))
    }

    /// Count referring rows per referenced document from an index alone.
    ///
    /// The filters must all be equalities, and some index of the referring
    /// collection must be on exactly those fields followed by the reference:
    /// `index(.status, .customer)` for `.orders.where { .status == "paid" }`.
    /// Its entries under the filtered values then name, in their keys, the
    /// document each matching row refers to. `None` when no index fits.
    fn tally_from_index(
        &self,
        source: &str,
        through: &str,
        predicates: &[ScanPredicate],
    ) -> OQLResult<Option<HashMap<ObjRef, Value>>> {
        use crate::storage::{ScalarIndexBound, ScalarIndexDirection, ScalarIndexRange};

        fn equalities<'a>(
            predicate: &'a ScanPredicate,
            found: &mut Vec<(&'a str, &'a Value)>,
        ) -> bool {
            match predicate {
                ScanPredicate::Comparison {
                    field,
                    operator: ComparisonOperator::Equal,
                    value,
                } => {
                    found.push((field.as_str(), value));
                    true
                }
                ScanPredicate::And(left, right) => {
                    equalities(left, found) && equalities(right, found)
                }
                _ => false,
            }
        }
        let mut equal = Vec::new();
        if !predicates
            .iter()
            .all(|predicate| equalities(predicate, &mut equal))
        {
            return Ok(None);
        }
        // One value per field: `.a == 1 && .a == 2` is not a prefix.
        let distinct: HashSet<&str> = equal.iter().map(|(field, _)| *field).collect();
        if distinct.len() != equal.len() {
            return Ok(None);
        }
        let plain = |field: &String| field.trim_start_matches('.').to_string();
        let indexes = self.store.list_scalar_indexes(Some(source))?;
        let Some(index) = indexes.iter().find(|index| {
            index.fields.len() == equal.len() + 1
                && index.fields.last().map(plain).as_deref() == Some(through)
                && index.fields[..equal.len()]
                    .iter()
                    .all(|field| distinct.contains(plain(field).as_str()))
        }) else {
            return Ok(None);
        };
        let prefix: Vec<Value> = index.fields[..equal.len()]
            .iter()
            .filter_map(|field| {
                let name = plain(field);
                equal
                    .iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, value)| (*value).clone())
            })
            .collect();
        if prefix.len() != equal.len() {
            return Ok(None);
        }
        let bound = |prefix_end: bool| {
            (!prefix.is_empty()).then(|| ScalarIndexBound {
                values: prefix.clone(),
                inclusive: !prefix_end,
                prefix_end,
            })
        };
        let range = ScalarIndexRange {
            lower: bound(false),
            upper: bound(true),
            limit: None,
            after: None,
            direction: ScalarIndexDirection::Ascending,
        };
        // Many rows are filed under one key, next to each other: the key
        // is read once for all of them.
        let mut tally: HashMap<ObjRef, i64> = HashMap::new();
        let mut last: Vec<u8> = Vec::new();
        let mut named: Option<ObjRef> = None;
        let mut counted = 0i64;
        let mut unreadable: Option<OQLResult<()>> = None;
        let visited = self.store.visit_scalar_index(source, &index.name, &range, &mut |key, _| {
            if unreadable.is_some() {
                return;
            }
            if key != last.as_slice() {
                if let Some(reference) = named.take() {
                    *tally.entry(reference).or_insert(0) += counted;
                }
                counted = 0;
                last.clear();
                last.extend_from_slice(key);
                match crate::storage_engine::TypedKey::decode_component(key, equal.len()) {
                    Ok(Value::Reference(reference)) => named = Some(reference),
                    Ok(Value::Null) => {}
                    // A reference in another form is not one this counts by.
                    Ok(_) => unreadable = Some(Ok(())),
                    Err(error) => unreadable = Some(Err(error)),
                }
            }
            counted += 1;
        })?;
        if !visited {
            return Ok(None);
        }
        if let Some(found) = unreadable {
            return found.map(|()| None);
        }
        if let Some(reference) = named {
            *tally.entry(reference).or_insert(0) += counted;
        }
        INDEX_TALLIES_RUN.with(|count| count.set(count.get() + 1));
        Ok(Some(
            tally
                .into_iter()
                .map(|(reference, count)| (reference, Value::Integer(count)))
                .collect(),
        ))
    }

    /// Apply operations to rows already in hand and shape the result as a
    /// value: a scalar for an aggregate, one object for a single row, and a
    /// list otherwise.
    fn run_collection_operations(
        &self,
        documents: Vec<Document>,
        mut single: bool,
        operations: &[Operation],
        scope_document: &Document,
        collection_scope: &str,
    ) -> OQLResult<Value> {
        // A walk reaches any number of rows, whatever it started from: a
        // row has one manager, and its managers all the way up are many.
        // So what came before a walk no longer says the answer is one row.
        let walked = operations
            .iter()
            .rposition(|operation| matches!(operation, Operation::Walk { .. }));
        if walked.is_some() {
            single = false;
        }
        // `first()` narrows a collection to one row; whatever shapes that
        // row afterwards still yields one value, not a list of one.
        single |= operations[walked.map_or(0, |at| at + 1)..]
            .iter()
            .any(|operation| matches!(operation, Operation::First));

        let documents =
            self.collection_operation_rows(documents, operations, scope_document, collection_scope)?;
        Self::shape_collection_rows(documents, single, operations)
    }

    /// Apply operations to rows already in hand, as rows: what a nested
    /// expression's operations leave, before it is shaped as a value.
    fn collection_operation_rows(
        &self,
        mut documents: Vec<Document>,
        operations: &[Operation],
        scope_document: &Document,
        collection_scope: &str,
    ) -> OQLResult<Vec<Document>> {
        let mut answered = 0;
        for (position, operation) in operations.iter().enumerate() {
            // The question a walk was answered along with.
            if answered > 0 {
                answered -= 1;
                continue;
            }
            if let Some((answer, used)) = self.walk_ahead(&documents, &operations[position..], collection_scope)? {
                documents = answer;
                answered = used;
                continue;
            }
            // With no rows there is nothing for the enclosing row's values
            // to be compared with, so the operation is used as written.
            let materialized = if (documents.is_empty()
                && !matches!(operation, Operation::Combine { .. }))
                || !Self::operation_names(operation, &scope_document.schema)
            {
                std::borrow::Cow::Borrowed(operation)
            } else {
                std::borrow::Cow::Owned(
                    self.materialize_operation_with_scope(operation, scope_document)?,
                )
            };
            documents = match materialized.as_ref() {
                Operation::Sort(sort) => self.sort_keeping(
                    documents,
                    sort,
                    Self::rows_kept_after_sort(operations, position),
                )?,
                // What follows a step says which fields of the rows it
                // reaches are read; the rest need not be copied.
                Operation::Step(path) => {
                    let read = self.fields_read_by_operations(collection_scope, &operations[position + 1..]);
                    let mut reached = Vec::new();
                    for document in &documents {
                        reached.extend(
                            self.path_source_rows_reading(document, &path.path, read.as_deref())?.0,
                        );
                    }
                    reached
                }
                Operation::Walk { path, depth, every, paths } => {
                    let read = self.fields_read_by_operations(collection_scope, &operations[position + 1..]);
                    self.apply_walk(documents, path, depth.as_ref(), read.as_deref(), *every, *paths)?
                }
                other => self.apply_operation(documents, other, collection_scope)?,
            };
        }
        Ok(documents)
    }

    /// [`Self::collection_operation_rows`], shaped as a value.
    fn shape_collection_rows(
        documents: Vec<Document>,
        single: bool,
        operations: &[Operation],
    ) -> OQLResult<Value> {
        let aggregate_field = operations.last().and_then(Self::scalar_result_field);
        if let Some(field) = aggregate_field {
            return Ok(documents
                .first()
                .and_then(|document| document.fields.get(field))
                .cloned()
                .unwrap_or(Value::Null));
        }

        let mut rows = documents
            .into_iter()
            .map(|document| {
                match document.fields.get(SCALAR_ROW_FIELD) {
                    Some(value) => value.clone(),
                    None => Value::Object(document.fields),
                }
            })
            .collect::<Vec<_>>();
        if single {
            Ok(rows.pop().unwrap_or(Value::Null))
        } else {
            Ok(Value::List(rows))
        }
    }

    /// The field that holds the answer of an operation which reduces a
    /// collection to one value.
    fn scalar_result_field(operation: &Operation) -> Option<&str> {
        match operation {
            Operation::Count => Some("count"),
            Operation::Sum(_) => Some("sum"),
            Operation::Avg(_) => Some("avg"),
            Operation::Min(_) => Some("min"),
            Operation::Max(_) => Some("max"),
            Operation::Exists => Some("exists"),
            Operation::AggregateExpr { function, .. } => Some(function.as_str()),
            _ => None,
        }
    }

    /// Expand one value into the rows it contributes to a collection.
    ///
    /// A reference contributes the document it points at, so the row keeps
    /// its own schema and identity and can be traversed further. An object
    /// contributes itself, a list contributes each element, a scalar
    /// contributes a one-field row, and null contributes nothing.
    fn push_source_rows(
        &self,
        value: Value,
        scope: &str,
        rows: &mut Vec<SourceRow>,
    ) -> OQLResult<()> {
        match value {
            Value::Null => {}
            Value::List(items) => {
                for item in items {
                    self.push_source_rows(item, scope, rows)?;
                }
            }
            Value::Reference(reference) => {
                if let Some(document) = self.resolve_objref_target(&reference)? {
                    rows.push(SourceRow::stored(document));
                }
            }
            Value::GlobalReference(reference) => {
                if let Some(document) = self.store.navigate_global_reference(&reference)? {
                    rows.push(SourceRow::stored(document));
                }
            }
            Value::Object(fields) => rows.push(SourceRow::embedded(Document::with_id(
                rows.len().to_string(),
                scope.to_string(),
                fields,
            ))),
            scalar => rows.push(SourceRow::embedded(Document::with_id(
                rows.len().to_string(),
                scope.to_string(),
                crate::document::Fields::from_iter([(SCALAR_ROW_FIELD.to_string(), scalar)]),
            ))),
        }
        Ok(())
    }

    /// Resolve a path to the rows it denotes, starting from one row.
    ///
    /// Each step applies to every row reached so far and the results are
    /// concatenated, so a step through a collection maps and flattens:
    /// `.teams.users` on an organisation is every user of every team. A step
    /// names a stored field when the row has one, and otherwise the reverse
    /// relationship from the collection of that name. The second result is
    /// true when the path can only ever denote a single row (it never passed
    /// through a list or a reverse relationship).
    fn path_source_rows(
        &self,
        scope_document: &Document,
        path: &[String],
    ) -> OQLResult<(Vec<Document>, bool)> {
        self.path_source_rows_reading(scope_document, path, None)
    }

    /// `path_source_rows`, told which fields of the rows at the end of the
    /// path will be read. Rows reached through a relationship in the last
    /// step then carry only those fields, which spares copying the rest.
    fn path_source_rows_reading(
        &self,
        scope_document: &Document,
        path: &[String],
        fields: Option<&[String]>,
    ) -> OQLResult<(Vec<Document>, bool)> {
        let last = path.len().saturating_sub(1);
        // The first step reads the starting row where it is; only the rows
        // reached are copied.
        let mut rows: Vec<SourceRow> = Vec::new();
        let mut single = true;
        for (position, segment) in path.iter().enumerate() {
            let wanted = fields.filter(|_| position == last);
            let mut next = Vec::new();
            if position == 0 {
                self.step_one_row(scope_document, true, segment, wanted, &mut next, &mut single)?;
            } else {
                for row in &rows {
                    self.step_one_row(row.row(), row.stored, segment, wanted, &mut next, &mut single)?;
                }
            }
            rows = next;
        }
        if path.is_empty() {
            rows.push(SourceRow::stored(scope_document.clone()));
        }
        Ok((rows.into_iter().map(SourceRow::into_document).collect(), single))
    }

    /// The rows one step of a path reaches from one row.
    fn step_one_row(
        &self,
        document: &Document,
        stored: bool,
        segment: &String,
        wanted: Option<&[String]>,
        next: &mut Vec<SourceRow>,
        single: &mut bool,
    ) -> OQLResult<()> {
        // The objects of an embedded list, when only some of their fields
        // will be read, are copied down to those fields.
        if let (Some(wanted), Some(Value::List(items))) = (wanted, document.get_field(segment)) {
            *single = false;
            let mut projection = None;
            // Every element is a row of one name, made once.
            let schema = crate::document::SchemaName::from(segment.as_str());
            let now = crate::document::timestamp_now();
            for item in items {
                match item {
                    Value::Object(fields) => next.push(SourceRow::embedded(Document {
                        id: next.len().to_string(),
                        schema: schema.clone(),
                        fields: fields.projected(wanted, &mut projection),
                        created_at: now,
                        updated_at: now,
                        version: 1,
                    })),
                    other => self.push_source_rows(other.clone(), segment, next)?,
                }
            }
            return Ok(());
        }
        let stored_value = match DocumentSystemField::from_name(segment) {
            Some(system_field) if stored => Some(system_field.value(document)),
            _ => document.get_field(segment).cloned(),
        };
        // A referenced row is a stepping stone as often as a destination,
        // so it is borrowed from the store and copied only if it is kept.
        if let Some(Value::Reference(reference)) = &stored_value {
            if let Some(target) = self.referenced_document(reference)? {
                next.push(SourceRow::lent(target));
                return Ok(());
            }
        }
        match stored_value {
            Some(value) => {
                *single &= !matches!(value, Value::List(_));
                self.push_source_rows(value, segment, next)?;
            }
            // An embedded value has no identity for anything to
            // refer to, so an absent field is simply absent.
            None if !stored => {}
            None => match self.reverse_relationship(&document.schema, segment)? {
                relationship @ (ReverseRelationship::Declared { .. }
                | ReverseRelationship::Unknowable) => {
                    let (source, field) = match &relationship {
                        ReverseRelationship::Declared { source, field } => {
                            (source.as_str(), field.as_deref())
                        }
                        _ => (segment.as_str(), None),
                    };
                    *single = false;
                    let related = self.store.scan_referencing_documents_shared(
                        &document.schema,
                        &document.id,
                        Some(source),
                        field,
                    )?;
                    let mut projection = None;
                    next.extend(related.iter().map(|document| {
                        SourceRow::stored(match wanted {
                            None => document.as_ref().clone(),
                            Some(wanted) => document.with_projected_fields(
                                document.fields.projected(wanted, &mut projection),
                            ),
                        })
                    }));
                }
                // A declared field that this row does not carry.
                ReverseRelationship::AbsentField => {}
                ReverseRelationship::Unknown => {
                    return Err(OQLError::SchemaValidation {
                        message: format!(
                            "'{}' has no field '{}', and no collection named '{}' \
                             references it",
                            document.schema, segment, segment
                        ),
                    });
                }
            },
        }
        Ok(())
    }

    /// Decide what an absent name on a stored row means.
    fn reverse_relationship(&self, schema: &str, name: &str) -> OQLResult<ReverseRelationship> {
        if let Some(known) = STATEMENT.with(|scope| {
            scope
                .borrow()
                .reverse_relationships
                .get(schema)
                .and_then(|names| names.get(name))
                .cloned()
        }) {
            return Ok(known);
        }
        let relationship = self.resolve_reverse_relationship(schema, name)?;
        if StatementGuard::active() {
            STATEMENT.with(|scope| {
                scope
                    .borrow_mut()
                    .reverse_relationships
                    .entry(schema.to_string())
                    .or_default()
                    .insert(name.to_string(), relationship.clone())
            });
        }
        Ok(relationship)
    }

    fn resolve_reverse_relationship(
        &self,
        schema: &str,
        name: &str,
    ) -> OQLResult<ReverseRelationship> {
        let Some(declared) = self.schema_of(schema)? else {
            // Without a schema nothing says which fields exist, so the name
            // may be an absent field or a relationship; reading it is
            // graceful either way.
            return Ok(ReverseRelationship::Unknowable);
        };
        if declared.fields.contains_key(name) {
            return Ok(ReverseRelationship::AbsentField);
        }
        fn references(field_type: &FieldType, target: &str) -> bool {
            match field_type {
                FieldType::Reference(reference) => reference.target_schema == target,
                FieldType::Optional(inner) | FieldType::List(inner) => references(inner, target),
                _ => false,
            }
        }
        // A relationship named with `as` takes precedence over the name of
        // a collection.
        for source in self.schema_names()?.iter().cloned() {
            let Some(source_schema) = self.schema_of(&source)? else {
                continue;
            };
            for (field, field_type) in &source_schema.fields {
                if references(field_type, schema) && source_schema.reverse_name(field) == Some(name)
                {
                    return Ok(ReverseRelationship::Declared {
                        source,
                        field: Some(field.clone()),
                    });
                }
            }
        }
        let refers = self
            .schema_of(name)?
            .is_some_and(|source| source.fields.values().any(|field| references(field, schema)));
        Ok(if refers {
            ReverseRelationship::Declared {
                source: name.to_string(),
                field: None,
            }
        } else {
            ReverseRelationship::Unknown
        })
    }

    fn evaluate_query_expression(
        &self,
        scope_document: &Document,
        query: &crate::parser::OQLQuery,
    ) -> OQLResult<Value> {
        let materialized_query = self.materialize_query_with_scope(query, scope_document)?;
        // Once the enclosing row's values are substituted, the nested query
        // is self-contained. If another row already asked the same question
        // in this statement, the answer is the same: an uncorrelated nested
        // query runs once, and a correlated one runs once per distinct
        // value it is correlated on. A query that reads function parameters
        // is not self-contained, so it is never shared.
        let memo_key = (StatementGuard::active() && !CallFrame::any_active())
            .then(|| serde_json::to_string(&materialized_query).ok())
            .flatten();
        if let Some(key) = &memo_key {
            if let Some(known) =
                STATEMENT.with(|scope| scope.borrow().nested_results.get(key).cloned())
            {
                return Ok(known);
            }
        }
        let value = self.evaluate_materialized_query(&materialized_query)?;
        if let Some(key) = memo_key {
            STATEMENT.with(|scope| {
                scope
                    .borrow_mut()
                    .nested_results
                    .insert(key, value.clone())
            });
        }
        Ok(value)
    }

    fn evaluate_materialized_query(
        &self,
        materialized_query: &crate::parser::OQLQuery,
    ) -> OQLResult<Value> {
        NESTED_QUERIES_RUN.with(|count| count.set(count.get() + 1));
        let docs = self.execute_query(materialized_query)?;
        let aggregate_field = materialized_query
            .operations
            .last()
            .and_then(Self::scalar_result_field);
        if let Some(field) = aggregate_field {
            let value = docs
                .first()
                .and_then(|doc| doc.fields.get(field))
                .cloned()
                .unwrap_or(Value::Null);
            return Ok(value);
        }

        // A row is its fields, exactly as when the same rows are reached
        // through a path. Rows that were not shaped by a `select` also keep
        // their identity, so `orders.first().id` works for generated ids.
        let projected = materialized_query
            .operations
            .iter()
            .any(|operation| matches!(operation, Operation::Select(_) | Operation::GroupBy(_)));
        let rows: Vec<Value> = docs
            .into_iter()
            .map(|doc| match doc.fields.get(SCALAR_ROW_FIELD) {
                Some(scalar) => scalar.clone(),
                None if projected => Value::Object(doc.fields),
                None => Self::row_as_value(&doc),
            })
            .collect();
        if materialized_query
            .operations
            .iter()
            .any(|operation| matches!(operation, Operation::First))
        {
            Ok(rows.into_iter().next().unwrap_or(Value::Null))
        } else {
            Ok(Value::List(rows))
        }
    }

    fn materialize_query_with_scope(
        &self,
        query: &crate::parser::OQLQuery,
        scope_document: &Document,
    ) -> OQLResult<crate::parser::OQLQuery> {
        // In a query on the enclosing row's own collection, the name means
        // the enclosing row; but in a query inside that one, it means the
        // nearer row of that collection, which is not known yet. Those are
        // left for when it is.
        within_budget(0)?;
        let nearer = query.collection == scope_document.schema;
        let outer = NAME_TAKEN_NEARER.with(|taken| taken.replace(taken.get() || nearer));
        let operations = query
            .operations
            .iter()
            .map(|op| self.materialize_operation_with_scope(op, scope_document))
            .collect::<OQLResult<Vec<_>>>();
        NAME_TAKEN_NEARER.with(|taken| taken.set(outer));
        Ok(crate::parser::OQLQuery {
            collection: query.collection.clone(),
            operations: operations?, ..Default::default()
        })
    }

    fn materialize_operation_with_scope(
        &self,
        operation: &Operation,
        scope_document: &Document,
    ) -> OQLResult<Operation> {
        Ok(match operation {
            Operation::Where(block) => Operation::Where(crate::parser::WhereBlock {
                condition: self
                    .materialize_condition_with_scope(&block.condition, scope_document)?,
            }),
            Operation::Select(block) => Operation::Select(crate::parser::SelectBlock {
                fields: block
                    .fields
                    .iter()
                    .map(|f| {
                        Ok(crate::parser::SelectField {
                            alias: f.alias.clone(),
                            expression: self
                                .materialize_expression_with_scope(&f.expression, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            Operation::Insert(block) => Operation::Insert(crate::parser::InsertBlock {
                fields: block
                    .fields
                    .iter()
                    .map(|f| {
                        Ok(crate::parser::InsertField {
                            name: f.name.clone(),
                            value: self
                                .materialize_expression_with_scope(&f.value, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            Operation::InsertMany(blocks) => Operation::InsertMany(
                blocks
                    .iter()
                    .map(|block| {
                        Ok(crate::parser::InsertBlock {
                            fields: block
                                .fields
                                .iter()
                                .map(|f| {
                                    Ok(crate::parser::InsertField {
                                        name: f.name.clone(),
                                        value: self.materialize_expression_with_scope(
                                            &f.value,
                                            scope_document,
                                        )?,
                                    })
                                })
                                .collect::<OQLResult<Vec<_>>>()?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            ),
            Operation::Update(block) => Operation::Update(crate::parser::UpdateBlock {
                fields: block
                    .fields
                    .iter()
                    .map(|f| {
                        Ok(crate::parser::UpdateField {
                            name: f.name.clone(),
                            value: self
                                .materialize_expression_with_scope(&f.value, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            Operation::Sort(block) => Operation::Sort(crate::parser::SortBlock {
                fields: block
                    .fields
                    .iter()
                    .map(|f| {
                        Ok(crate::parser::SortField {
                            expression: self
                                .materialize_expression_with_scope(&f.expression, scope_document)?,
                            direction: f.direction.clone(),
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            Operation::Having(block) => Operation::Having(crate::parser::HavingBlock {
                condition: self
                    .materialize_condition_with_scope(&block.condition, scope_document)?,
            }),
            Operation::AggregateExpr { function, input } => Operation::AggregateExpr {
                function: function.clone(),
                input: self.materialize_expression_with_scope(input, scope_document)?,
            },
            Operation::GroupBy(block) => Operation::GroupBy(GroupByBlock {
                fields: block.fields.clone(),
                computed: block
                    .computed
                    .iter()
                    .map(|key| {
                        Ok(crate::parser::ComputedGroupKey {
                            name: key.name.clone(),
                            expression: self
                                .materialize_expression_with_scope(&key.expression, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            Operation::Nearest(block) => Operation::Nearest(crate::parser::NearestBlock {
                field: block.field.clone(),
                query: self.materialize_expression_with_scope(&block.query, scope_document)?,
                metric: block.metric.clone(),
                k: block.k,
                num_candidates: block.num_candidates,
                exact: block.exact,
                k_expression: block
                    .k_expression
                    .as_ref()
                    .map(|k| self.materialize_expression_with_scope(k, scope_document))
                    .transpose()?,
                within: block
                    .within
                    .as_ref()
                    .map(|within| self.materialize_expression_with_scope(within, scope_document))
                    .transpose()?,
            }),
            Operation::Combine { how, other } => Operation::Combine {
                how: how.clone(),
                other: self.materialize_expression_with_scope(other, scope_document)?,
            },
            Operation::Walk { path, depth, every, paths } => Operation::Walk {
                path: path.clone(),
                depth: depth
                    .as_ref()
                    .map(|depth| self.materialize_expression_with_scope(depth, scope_document))
                    .transpose()?,
                every: *every,
                paths: *paths,
            },
            Operation::PartitionBy(block) => Operation::PartitionBy(GroupByBlock {
                fields: block.fields.clone(),
                computed: block
                    .computed
                    .iter()
                    .map(|key| {
                        Ok(crate::parser::ComputedGroupKey {
                            name: key.name.clone(),
                            expression: self
                                .materialize_expression_with_scope(&key.expression, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            }),
            _ => operation.clone(),
        })
    }

    fn materialize_condition_with_scope(
        &self,
        condition: &Condition,
        scope_document: &Document,
    ) -> OQLResult<Condition> {
        Ok(match condition {
            Condition::Comparison {
                left,
                operator,
                right,
            } => Condition::Comparison {
                left: self.materialize_expression_with_scope(left, scope_document)?,
                operator: operator.clone(),
                right: self.materialize_expression_with_scope(right, scope_document)?,
            },
            Condition::And(left, right) => Condition::And(
                Box::new(self.materialize_condition_with_scope(left, scope_document)?),
                Box::new(self.materialize_condition_with_scope(right, scope_document)?),
            ),
            Condition::Or(left, right) => Condition::Or(
                Box::new(self.materialize_condition_with_scope(left, scope_document)?),
                Box::new(self.materialize_condition_with_scope(right, scope_document)?),
            ),
            Condition::Not(inner) => Condition::Not(Box::new(
                self.materialize_condition_with_scope(inner, scope_document)?,
            )),
        })
    }

    fn materialize_expression_with_scope(
        &self,
        expr: &Expression,
        scope_document: &Document,
    ) -> OQLResult<Expression> {
        // A row parameter of a function is read by the parameter's name
        // where an enclosing row is read by its collection's.
        let named = ROW_READ_AS.with(|name| name.borrow().clone());
        match named {
            Some(parameter) => {
                if let Some(path) = Self::extract_scoped_path(expr, &parameter).filter(|path| !path.is_empty()) {
                    // Only what has one plain value becomes a constant; a
                    // path to many rows is left for the function's own scope.
                    MANY_VALUED.with(|flag| flag.set(false));
                    let value = self.get_field_value(scope_document, &FieldAccess { path: path.clone() })?;
                    let many = MANY_VALUED.with(|flag| flag.replace(false));
                    if !many && !matches!(value, Value::List(_) | Value::Object(_)) {
                        return self.scoped_path_to_literal_expression(scope_document, &path);
                    }
                    return Ok(expr.clone());
                }
            }
            None => {
                if let Some(path) = Self::extract_scoped_path(expr, &scope_document.schema) {
                    return self.scoped_path_to_literal_expression(scope_document, &path);
                }
                // A bare word of a block name's value: what it is for the
                // block's row, which is this one.
                if let Expression::FunctionCall { name, args } = expr {
                    if let (true, [Expression::Identifier(root), word]) =
                        (name == crate::parser::OUTER_VALUE, args.as_slice())
                    {
                        if *root == scope_document.schema {
                            let value = self.evaluate_expression(scope_document, word)?;
                            return Self::value_as_expression(self.references_as_ids(value)?);
                        }
                    }
                }
                // `users.orders.where { .. }.count()`: a collection of the
                // enclosing row with operations on it is worked out for
                // that row, and its answer is the constant. This is what a
                // block's name for such a collection becomes in a nested
                // query.
                if let Expression::CollectionExpression { source, operations } = expr {
                    if let Some(path) = Self::extract_scoped_path(source, &scope_document.schema)
                        .filter(|path| !path.is_empty())
                    {
                        let value = self.evaluate_collection_expression(
                            scope_document,
                            &Expression::FieldAccess(FieldAccess { path }),
                            operations,
                        )?;
                        return Self::value_as_expression(self.references_as_ids(value)?);
                    }
                }
            }
        }

        Ok(match expr {
            Expression::Identifier(_) | Expression::FieldAccess(_) | Expression::Literal(_) => expr.clone(),
            // A query inside this one reads the enclosing row too, at any
            // depth: `people.salary` two queries down is still this row's
            // salary. Left alone, it would be read when the inner query
            // runs, against a row of another collection, and mean every
            // person's salary.
            Expression::QueryExpression { query } => {
                if NAME_TAKEN_NEARER.with(|taken| taken.get()) {
                    expr.clone()
                } else {
                    Expression::QueryExpression { query: self.materialize_query_with_scope(query, scope_document)? }
                }
            }
            Expression::CollectionExpression { source, operations } => {
                Expression::CollectionExpression {
                    source: Box::new(
                        self.materialize_expression_with_scope(source, scope_document)?,
                    ),
                    operations: operations
                        .iter()
                        .map(|operation| {
                            self.materialize_operation_with_scope(operation, scope_document)
                        })
                        .collect::<OQLResult<Vec<_>>>()?,
                }
            }
            Expression::FunctionCall { name, args } => Expression::FunctionCall {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| self.materialize_expression_with_scope(a, scope_document))
                    .collect::<OQLResult<Vec<_>>>()?,
            },
            Expression::IfThenElse {
                condition,
                then_expr,
                else_expr,
            } => Expression::IfThenElse {
                condition: Box::new(
                    self.materialize_condition_with_scope(condition, scope_document)?,
                ),
                then_expr: Box::new(
                    self.materialize_expression_with_scope(then_expr, scope_document)?,
                ),
                else_expr: Box::new(
                    self.materialize_expression_with_scope(else_expr, scope_document)?,
                ),
            },
            Expression::Match { expr, arms } => Expression::Match {
                expr: Box::new(self.materialize_expression_with_scope(expr, scope_document)?),
                arms: arms
                    .iter()
                    .map(|arm| {
                        Ok(crate::parser::MatchArm {
                            pattern: arm.pattern.clone(),
                            guard: arm
                                .guard
                                .as_ref()
                                .map(|g| self.materialize_condition_with_scope(g, scope_document))
                                .transpose()?,
                            body: self
                                .materialize_expression_with_scope(&arm.body, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            },
            Expression::LogicalAnd(left, right) => Expression::LogicalAnd(
                Box::new(self.materialize_expression_with_scope(left, scope_document)?),
                Box::new(self.materialize_expression_with_scope(right, scope_document)?),
            ),
            Expression::LogicalOr(left, right) => Expression::LogicalOr(
                Box::new(self.materialize_expression_with_scope(left, scope_document)?),
                Box::new(self.materialize_expression_with_scope(right, scope_document)?),
            ),
            Expression::LogicalNot(inner) => Expression::LogicalNot(Box::new(
                self.materialize_expression_with_scope(inner, scope_document)?,
            )),
            Expression::BinaryOp {
                left,
                operator,
                right,
            } => Expression::BinaryOp {
                left: Box::new(self.materialize_expression_with_scope(left, scope_document)?),
                operator: operator.clone(),
                right: Box::new(self.materialize_expression_with_scope(right, scope_document)?),
            },
            Expression::ArrayAccess { array, index } => Expression::ArrayAccess {
                array: Box::new(self.materialize_expression_with_scope(array, scope_document)?),
                index: Box::new(self.materialize_expression_with_scope(index, scope_document)?),
            },
            Expression::ChainedAccess { base, field } => Expression::ChainedAccess {
                base: Box::new(self.materialize_expression_with_scope(base, scope_document)?),
                field: field.clone(),
            },
            Expression::Block(expressions) => Expression::Block(
                expressions
                    .iter()
                    .map(|e| self.materialize_expression_with_scope(e, scope_document))
                    .collect::<OQLResult<Vec<_>>>()?,
            ),
            Expression::ArrayLiteral(elements) => Expression::ArrayLiteral(
                elements
                    .iter()
                    .map(|e| self.materialize_expression_with_scope(e, scope_document))
                    .collect::<OQLResult<Vec<_>>>()?,
            ),
            Expression::ObjectLiteral(fields) => Expression::ObjectLiteral(
                fields
                    .iter()
                    .map(|f| {
                        Ok(crate::parser::ObjectField {
                            name: f.name.clone(),
                            value: self
                                .materialize_expression_with_scope(&f.value, scope_document)?,
                        })
                    })
                    .collect::<OQLResult<Vec<_>>>()?,
            ),
            Expression::ConditionExpr(condition) => Expression::ConditionExpr(Box::new(
                self.materialize_condition_with_scope(condition, scope_document)?,
            )),
        })
    }

    fn extract_scoped_path(expr: &Expression, immediate_scope: &str) -> Option<Vec<String>> {
        match expr {
            Expression::Identifier(name) if name == immediate_scope => Some(Vec::new()),
            Expression::FieldAccess(field_access)
                if field_access.path.len() == 1 && field_access.path[0] == immediate_scope =>
            {
                Some(Vec::new())
            }
            Expression::ChainedAccess { base, field } => {
                let mut path = Self::extract_scoped_path(base, immediate_scope)?;
                path.push(field.clone());
                Some(path)
            }
            _ => None,
        }
    }

    fn scoped_path_to_literal_expression(
        &self,
        scope_document: &Document,
        path: &[String],
    ) -> OQLResult<Expression> {
        let value = if path.is_empty() {
            return Err(OQLError::FunctionError {
                message: "Scope anchor must be followed by a field path, e.g. companies.id"
                    .to_string(),
            });
        } else {
            self.get_field_value(
                scope_document,
                &crate::parser::FieldAccess {
                    path: path.to_vec(),
                },
            )?
        };

        // The enclosing row's value becomes a constant of the nested query.
        // A reference is carried as the id of its target, which is what a
        // reference compares equal to; an absent value is null, which
        // matches nothing, so a nested query over it is simply empty.
        match value {
            Value::DateTime(instant) => Ok(Expression::Literal(Literal::String(instant.to_rfc3339()))),
            reference @ (Value::Reference(_) | Value::GlobalReference(_)) => {
                Self::value_as_expression(self.reference_as_id(&reference)?)
            }
            other => Self::value_as_expression(other),
        }
    }

    /// A value with every reference in it carried as the id of its target,
    /// which is what a reference compares equal to.
    fn references_as_ids(&self, value: Value) -> OQLResult<Value> {
        Ok(match value {
            reference @ (Value::Reference(_) | Value::GlobalReference(_)) => self.reference_as_id(&reference)?,
            Value::List(items) => Value::List(
                items
                    .into_iter()
                    .map(|item| self.references_as_ids(item))
                    .collect::<OQLResult<_>>()?,
            ),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| Ok((name, self.references_as_ids(value)?)))
                    .collect::<OQLResult<_>>()?,
            ),
            other => other,
        })
    }

    /// The value of a whole row, as seen when a row parameter is used
    /// without a path.
    fn row_as_value(row: &Document) -> Value {
        let mut fields = row.fields.clone();
        fields
            .entry("id".to_string())
            .or_insert_with(|| Value::String(row.id.clone().into()));
        Value::Object(fields)
    }

    /// The value of `param.a.b` for a collection parameter: what the path
    /// gives for each of its rows. Kept out of the evaluator's own frame.
    #[inline(never)]
    fn parameter_values(&self, expression: &Expression) -> OQLResult<Option<Value>> {
        let Some((rows, path)) = Self::parameter_rows(expression) else {
            return Ok(None);
        };
        let access = FieldAccess { path };
        let mut values = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            match self.get_field_value(row, &access)? {
                Value::Null => {}
                Value::List(more) => values.extend(more),
                value => values.push(value),
            }
        }
        MANY_VALUED.with(|flag| flag.set(true));
        Ok(Some(Value::List(values)))
    }

    /// Recognise `param.a.b` where `param` is a parameter of the function
    /// being evaluated that holds rows: a collection, or one row.
    fn parameter_rows(expression: &Expression) -> Option<(Arc<Vec<Document>>, Vec<String>)> {
        let mut path = Vec::new();
        let mut current = expression;
        while let Expression::ChainedAccess { base, field } = current {
            path.push(field.clone());
            current = base;
        }
        let Expression::Identifier(name) = current else {
            return None;
        };
        if path.is_empty() {
            return None;
        }
        path.reverse();
        let rows = match CallFrame::collection(name) {
            Some(rows) => rows,
            None => Arc::new(vec![CallFrame::row(name)?]),
        };
        Some((rows, path))
    }

    /// Recognise `param.a.b` where `param` is a row parameter of the
    /// function being evaluated.
    fn row_parameter_path(expression: &Expression) -> Option<(Document, Vec<String>)> {
        let mut path = Vec::new();
        let mut current = expression;
        while let Expression::ChainedAccess { base, field } = current {
            path.push(field.clone());
            current = base;
        }
        let Expression::Identifier(name) = current else {
            return None;
        };
        if path.is_empty() || !CallFrame::is_row(name) {
            return None;
        }
        path.reverse();
        CallFrame::row(name).map(|row| (row, path))
    }

    /// Evaluate a binary operation
    fn evaluate_binary_operation(
        &self,
        left: &Value,
        operator: &crate::parser::BinaryOperator,
        right: &Value,
    ) -> OQLResult<Value> {
        use crate::parser::BinaryOperator;

        if let Some(outcome) = crate::vector::arithmetic(left, operator, right) {
            return outcome;
        }
        match (left, right) {
            (Value::Integer(a), Value::Integer(b)) => {
                // Integer arithmetic is checked: a result outside the 64-bit
                // range is an error, never a silently wrapped value.
                let overflow = || OQLError::FunctionError {
                    message: format!("Integer overflow evaluating {a} {operator:?} {b}"),
                };
                match operator {
                    BinaryOperator::Add => a.checked_add(*b).map(Value::Integer).ok_or_else(overflow),
                    BinaryOperator::Subtract => {
                        a.checked_sub(*b).map(Value::Integer).ok_or_else(overflow)
                    }
                    BinaryOperator::Multiply => {
                        a.checked_mul(*b).map(Value::Integer).ok_or_else(overflow)
                    }
                    BinaryOperator::Divide if *b == 0 => Err(OQLError::FunctionError {
                        message: "Division by zero".to_string(),
                    }),
                    BinaryOperator::Divide => {
                        a.checked_div(*b).map(Value::Integer).ok_or_else(overflow)
                    }
                    BinaryOperator::Modulo if *b == 0 => Err(OQLError::FunctionError {
                        message: "Modulo by zero".to_string(),
                    }),
                    BinaryOperator::Modulo => {
                        a.checked_rem(*b).map(Value::Integer).ok_or_else(overflow)
                    }
                }
            }
            (Value::Float(a), Value::Float(b)) => match operator {
                BinaryOperator::Add => Ok(Value::Float(a + b)),
                BinaryOperator::Subtract => Ok(Value::Float(a - b)),
                BinaryOperator::Multiply => Ok(Value::Float(a * b)),
                BinaryOperator::Divide => {
                    if *b == 0.0 {
                        Err(OQLError::FunctionError {
                            message: "Division by zero".to_string(),
                        })
                    } else {
                        Ok(Value::Float(a / b))
                    }
                }
                BinaryOperator::Modulo => Ok(Value::Float(a % b)),
            },
            (Value::Integer(a), Value::Float(b)) => {
                let a_float = *a as f64;
                match operator {
                    BinaryOperator::Add => Ok(Value::Float(a_float + b)),
                    BinaryOperator::Subtract => Ok(Value::Float(a_float - b)),
                    BinaryOperator::Multiply => Ok(Value::Float(a_float * b)),
                    BinaryOperator::Divide => {
                        if *b == 0.0 {
                            Err(OQLError::FunctionError {
                                message: "Division by zero".to_string(),
                            })
                        } else {
                            Ok(Value::Float(a_float / b))
                        }
                    }
                    BinaryOperator::Modulo => Ok(Value::Float(a_float % b)),
                }
            }
            (Value::Float(a), Value::Integer(b)) => {
                let b_float = *b as f64;
                match operator {
                    BinaryOperator::Add => Ok(Value::Float(a + b_float)),
                    BinaryOperator::Subtract => Ok(Value::Float(a - b_float)),
                    BinaryOperator::Multiply => Ok(Value::Float(a * b_float)),
                    BinaryOperator::Divide => {
                        if *b == 0 {
                            Err(OQLError::FunctionError {
                                message: "Division by zero".to_string(),
                            })
                        } else {
                            Ok(Value::Float(a / b_float))
                        }
                    }
                    BinaryOperator::Modulo => Ok(Value::Float(a % b_float)),
                }
            }
            (Value::String(a), Value::String(b)) if matches!(operator, BinaryOperator::Add) => {
                Ok(Value::String(format!("{}{}", a, b).into()))
            }
            // Lists concatenate, which is how an update appends:
            // `tags: .tags + ["new"]`. An absent list is empty.
            (Value::List(a), Value::List(b)) if matches!(operator, BinaryOperator::Add) => {
                Ok(Value::List(a.iter().chain(b).cloned().collect()))
            }
            (Value::Null, Value::List(only)) | (Value::List(only), Value::Null)
                if matches!(operator, BinaryOperator::Add) =>
            {
                Ok(Value::List(only.clone()))
            }
            // One more on the end: `tags += "new"`.
            (Value::List(items), one)
                if matches!(operator, BinaryOperator::Add)
                    && !one.is_null()
                    && crate::functions::duration_seconds_of(one).is_none() =>
            {
                Ok(Value::List(items.iter().cloned().chain([one.clone()]).collect()))
            }
            // A list without some values: `tags -= ["old"]`, `.tags - "old"`.
            (Value::List(items), without) if matches!(operator, BinaryOperator::Subtract) => {
                let gone = |item: &Value| match without {
                    Value::List(those) => those.iter().any(|one| self.values_equal(item, one)),
                    one => self.values_equal(item, one),
                };
                Ok(Value::List(items.iter().filter(|item| !gone(item)).cloned().collect()))
            }
            // Time. A length of time is what `days(3)` gives and what one
            // timestamp less another gives. Text that is a timestamp is one.
            _ if matches!(operator, BinaryOperator::Add | BinaryOperator::Subtract)
                && Self::is_time(left)
                && Self::is_time(right) =>
            {
                let adding = matches!(operator, BinaryOperator::Add);
                let length = crate::functions::duration_seconds_of;
                let instant = |value: &Value| match value {
                    Value::DateTime(at) => Some(*at),
                    Value::String(text) => crate::value_semantics::parse_timestamp(text),
                    _ => None,
                };
                let moved = |at: chrono::DateTime<chrono::Utc>, seconds: i64| {
                    at.checked_add_signed(chrono::Duration::seconds(seconds))
                        .map(Value::DateTime)
                        .ok_or_else(|| OQLError::FunctionError {
                            message: "that time is outside what a timestamp can hold".to_string(),
                        })
                };
                match (instant(left), length(left), instant(right), length(right)) {
                    (Some(at), _, _, Some(seconds)) => moved(at, if adding { seconds } else { -seconds }),
                    (_, Some(seconds), Some(at), _) if adding => moved(at, seconds),
                    (Some(later), _, Some(earlier), _) if !adding => {
                        Ok(crate::functions::duration((later - earlier).num_seconds()))
                    }
                    (_, Some(a), _, Some(b)) => Ok(crate::functions::duration(if adding { a + b } else { a - b })),
                    _ => Err(OQLError::FunctionError {
                        message: "a length of time is added to or taken from a timestamp, and one \
                                  timestamp less another is the length of time between them"
                            .to_string(),
                    }),
                }
            }
            // A length of time times or over a number.
            (length, Value::Integer(_) | Value::Float(_))
                if matches!(operator, BinaryOperator::Multiply | BinaryOperator::Divide)
                    && crate::functions::duration_seconds_of(length).is_some() =>
            {
                let seconds = crate::functions::duration_seconds_of(length).unwrap_or_default() as f64;
                let by = match right {
                    Value::Integer(by) => *by as f64,
                    Value::Float(by) => *by,
                    _ => 1.0,
                };
                match operator {
                    BinaryOperator::Divide if by == 0.0 => Err(OQLError::FunctionError {
                        message: "Division by zero".to_string(),
                    }),
                    BinaryOperator::Divide => Ok(crate::functions::duration((seconds / by) as i64)),
                    _ => Ok(crate::functions::duration((seconds * by) as i64)),
                }
            }
            // One length of time over another is how many times it goes:
            // `(now() - .joined) / days(1)` is the days since.
            (a, b)
                if matches!(operator, BinaryOperator::Divide)
                    && crate::functions::duration_seconds_of(a).is_some()
                    && crate::functions::duration_seconds_of(b).is_some() =>
            {
                let (a, b) = (
                    crate::functions::duration_seconds_of(a).unwrap_or_default(),
                    crate::functions::duration_seconds_of(b).unwrap_or_default(),
                );
                match b {
                    0 => Err(OQLError::FunctionError {
                        message: "Division by zero".to_string(),
                    }),
                    _ => Ok(Value::Float(a as f64 / b as f64)),
                }
            }
            _ => Err(OQLError::FunctionError {
                message: format!(
                    "Invalid binary operation: {:?} {:?} {:?}",
                    left, operator, right
                ),
            }),
        }
    }

    /// A timestamp, text that is one, or a length of time.
    fn is_time(value: &Value) -> bool {
        match value {
            Value::DateTime(_) => true,
            Value::String(text) => crate::value_semantics::parse_timestamp(text).is_some(),
            other => crate::functions::duration_seconds_of(other).is_some(),
        }
    }

    /// Evaluate array access
    fn evaluate_array_access(&self, array_value: &Value, index_value: &Value) -> OQLResult<Value> {
        match (array_value, index_value) {
            // A negative index counts from the end: `[-1]` is the last
            // element. Anything out of range has no element.
            (Value::List(list), Value::Integer(index)) => {
                Ok(Self::resolve_index(*index, list.len())
                    .map(|position| list[position].clone())
                    .unwrap_or(Value::Null))
            }
            (Value::String(s), Value::Integer(index)) => {
                let chars: Vec<char> = s.chars().collect();
                Ok(Self::resolve_index(*index, chars.len())
                    .map(|position| Value::String(chars[position].to_string().into()))
                    .unwrap_or(Value::Null))
            }
            // Indexing is a read, and reads are null-safe: an absent list
            // or an absent index has no element.
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            _ => Err(OQLError::FunctionError {
                message: format!(
                    "cannot index a {} with a {}",
                    array_value.type_name(),
                    index_value.type_name()
                ),
            }),
        }
    }

    fn resolve_index(index: i64, length: usize) -> Option<usize> {
        let position = if index < 0 {
            index.checked_add(i64::try_from(length).ok()?)?
        } else {
            index
        };
        usize::try_from(position)
            .ok()
            .filter(|position| *position < length)
    }

    /// Get a field from a value (for chained access)
    fn get_field_from_value(&self, value: &Value, field_name: &str) -> OQLResult<Value> {
        match value {
            Value::Object(obj) => Ok(obj.get(field_name).cloned().unwrap_or(Value::Null)),
            // A row reached through a reference is read where it is kept.
            Value::Reference(reference) => match self.resolve_objref_target(reference)? {
                Some(target) => self.get_field_value(
                    &target,
                    &FieldAccess { path: vec![field_name.to_string()] },
                ),
                None => Ok(Value::Null),
            },
            // The rows a nested `where`, `sort` or `last` left: the field
            // of each, as a path through a collection gives it. Values
            // that are absent are left out.
            Value::List(rows)
                if rows.is_empty()
                    || rows
                        .iter()
                        .any(|row| matches!(row, Value::Object(_) | Value::Reference(_))) =>
            {
                let mut values = Vec::with_capacity(rows.len());
                for row in rows {
                    match self.get_field_from_value(row, field_name)? {
                        Value::Null => {}
                        Value::List(more) => values.extend(more),
                        value => values.push(value),
                    }
                }
                MANY_VALUED.with(|flag| flag.set(true));
                Ok(Value::List(values))
            }
            _ => Ok(Value::Null),
        }
    }

    /// Evaluate a match expression
    fn evaluate_match_expression(
        &self,
        document: &Document,
        expr_value: &Value,
        arms: &[crate::parser::MatchArm],
    ) -> OQLResult<Value> {
        for arm in arms {
            if self.pattern_matches(&arm.pattern, expr_value)? {
                // Check guard condition if present
                if let Some(guard) = &arm.guard {
                    if !self.evaluate_condition(document, guard)? {
                        continue;
                    }
                }

                return self.evaluate_expression(document, &arm.body);
            }
        }

        Err(OQLError::Generic {
            message: "No matching pattern found in match expression".to_string(),
        })
    }

    /// Check if a pattern matches a value
    fn pattern_matches(
        &self,
        pattern: &crate::parser::MatchPattern,
        value: &Value,
    ) -> OQLResult<bool> {
        match pattern {
            crate::parser::MatchPattern::Literal(literal) => {
                let pattern_value = self.literal_to_value(literal);
                Ok(self.values_equal(value, &pattern_value))
            }
            crate::parser::MatchPattern::Wildcard => Ok(true),
            crate::parser::MatchPattern::Variable(_) => Ok(true), // Variables always match
            crate::parser::MatchPattern::Guard(_condition) => Err(OQLError::Generic {
                message: "Guard pattern syntax is not supported in match patterns".to_string(),
            }),
        }
    }

    /// Convert a value to boolean for logical operations
    fn value_to_bool(&self, value: &Value) -> OQLResult<bool> {
        match value {
            Value::Boolean(b) => Ok(*b),
            Value::Integer(i) => Ok(*i != 0),
            Value::Float(f) => Ok(*f != 0.0),
            Value::String(s) => Ok(!s.is_empty()),
            Value::Null => Ok(false),
            Value::List(items) => Ok(!items.is_empty()),
            // Any other present value (object, timestamp, reference) is
            // truthy, so truthiness is defined for every value.
            _ => Ok(true),
        }
    }

    /// Get field value from document using field access path with implicit null handling
    /// This is the core implementation of OWL's migration-friendly field access
    pub fn get_field_value(
        &self,
        document: &Document,
        field_access: &FieldAccess,
    ) -> OQLResult<Value> {
        profile_call!("get_field_value", {
            if field_access.path.is_empty() {
                // The empty path is `.`: the current row or value itself.
                return Ok(match document.fields.get(SCALAR_ROW_FIELD) {
                    Some(value) => value.clone(),
                    None => Self::row_as_value(document),
                });
            }

            // Handle single-level field access directly with optimized lookup
            if field_access.path.len() == 1 {
                let field_name = &field_access.path[0];

                // Handle special fields. A group is not a row of the
                // collection: `.id` on one is the ids of its rows, read
                // below like any other field the group does not key on.
                let of_group = document.schema == "group" && document.fields.contains_key("_group_rows");
                if let Some(system_field) = DocumentSystemField::from_name(field_name).filter(|_| !of_group) {
                    return Ok(system_field.value(document));
                }
                // Use optimized field access with caching.
                // Read the document itself. A cache keyed by document id
                // and field name cannot tell two versions of a document,
                // or two collections, apart.
                return match document.get_field(field_name) {
                    Some(value) => Ok(value.clone()),
                    // A name the row does not hold may be a relationship:
                    // then its value is the rows that refer to this one.
                    None if document.schema == "group"
                        || self.is_relationship(&document.schema, field_name)? =>
                    {
                        Ok(self
                            .many_valued(document, &field_access.path)?
                            .unwrap_or(Value::Null))
                    }
                    None => Ok(Value::Null),
                };
            }

            // Grouped rows flatten grouped key paths into underscore-separated fields
            // like `team_id` and `team_name`. Allow `.team.id` to resolve against
            // those synthetic fields during the subsequent select phase.
            if document.schema == "group" {
                let flattened_field_name = field_access.path.join("_");
                if let Some(value) = document.get_field(&flattened_field_name).cloned() {
                    return Ok(value);
                }
            }

            // Handle multi-level field access with implicit null handling
            match self.resolve_nested_field_path(document, &field_access.path)? {
                // A path that came to nothing may have met a collection on
                // the way, which the single-valued walk does not go through.
                Value::Null => Ok(self
                    .many_valued(document, &field_access.path)?
                    .unwrap_or(Value::Null)),
                value => Ok(value),
            }
        })
    }

    /// The value of a path that passes through a collection: a list with
    /// what the rest of the path gives for each row reached.
    ///
    /// `.assignments.project.id` on a person is the id of the project of
    /// each of that person's assignments, and `.worklog.minutes` on a task
    /// is the minutes of each entry. Values that are absent are left out.
    /// `None` when the path meets no collection, so it has a single value.
    fn many_valued(&self, document: &Document, path: &[String]) -> OQLResult<Option<Value>> {
        // On a group row, a path that is not one of the group's keys is
        // read from the rows the group stands for.
        if document.schema == "group" {
            if document.fields.contains_key(&path[0])
                || document.fields.contains_key(&path.join("_"))
                || !document.fields.contains_key("_group_rows")
            {
                return Ok(None);
            }
            let rows = Self::group_rows(document)?;
            let access = FieldAccess { path: path.to_vec() };
            let mut values = Vec::with_capacity(rows.len());
            for row in rows.iter() {
                match self.get_field_value(row, &access)? {
                    Value::Null => {}
                    Value::List(more) => values.extend(more),
                    value => values.push(value),
                }
            }
            MANY_VALUED.with(|flag| flag.set(true));
            return Ok(Some(Value::List(values)));
        }
        // Where the path first meets a collection: a relationship, or a
        // list with more of the path to follow.
        let mut held: Option<Arc<Document>> = None;
        let mut fans_at = None;
        for (position, segment) in path.iter().enumerate() {
            let row: &Document = held.as_deref().unwrap_or(document);
            if DocumentSystemField::from_name(segment).is_some() {
                break;
            }
            match row.fields.get(segment) {
                Some(Value::List(_)) if position + 1 < path.len() => {
                    fans_at = Some(position);
                    break;
                }
                Some(Value::Reference(reference)) => match self.referenced_document(reference)? {
                    Some(target) => held = Some(target),
                    None => break,
                },
                Some(_) => break,
                None => {
                    if self.is_relationship(&row.schema, segment)? {
                        fans_at = Some(position);
                    }
                    break;
                }
            }
        }
        let Some(fans_at) = fans_at else {
            return Ok(None);
        };
        let (rows, _) = self.path_source_rows(document, &path[..=fans_at])?;
        let rest = &path[fans_at + 1..];
        let mut values = Vec::with_capacity(rows.len());
        for row in &rows {
            if rest.is_empty() {
                values.push(match row.fields.get(SCALAR_ROW_FIELD) {
                    Some(scalar) => scalar.clone(),
                    None => Self::row_as_value(row),
                });
                continue;
            }
            match self.get_field_value(row, &FieldAccess { path: rest.to_vec() })? {
                Value::Null => {}
                // A list at the end, or a further collection on the way:
                // each step through many rows flattens.
                Value::List(more) => values.extend(more),
                value => values.push(value),
            }
        }
        MANY_VALUED.with(|flag| flag.set(true));
        Ok(Some(Value::List(values)))
    }

    /// Whether `name`, which a row of `schema` does not hold, is a
    /// relationship to it. Asked for every row that lacks a field, so the
    /// answer is kept for the statement and found without copying a name.
    fn is_relationship(&self, schema: &str, name: &str) -> OQLResult<bool> {
        if !StatementGuard::active() || schema.is_empty() {
            return Ok(false);
        }
        if let Some(known) = STATEMENT.with(|scope| {
            scope
                .borrow()
                .relationship_names
                .get(schema)
                .and_then(|names| names.get(name))
                .copied()
        }) {
            return Ok(known);
        }
        let related = matches!(
            self.reverse_relationship(schema, name)?,
            ReverseRelationship::Declared { .. }
        );
        STATEMENT.with(|scope| {
            scope
                .borrow_mut()
                .relationship_names
                .entry(schema.to_string())
                .or_default()
                .insert(name.to_string(), related)
        });
        Ok(related)
    }

    fn resolve_path_state(&self, document: &Document, path: &[String]) -> OQLResult<PathState> {
        if path.is_empty() {
            return Ok(PathState::Missing);
        }

        let value = match DocumentSystemField::from_name(&path[0]) {
            Some(system_field) => Some(system_field.value(document)),
            None => document.get_field(&path[0]).cloned(),
        };
        let Some(value) = value else {
            return Ok(PathState::Missing);
        };
        self.resolve_value_path_state(value, &path[1..])
    }

    fn resolve_object_path_state(
        &self,
        object: &crate::document::Fields,
        path: &[String],
    ) -> OQLResult<PathState> {
        if path.is_empty() {
            return Ok(PathState::Present(Value::Object(object.clone())));
        }
        let Some(value) = object.get(&path[0]).cloned() else {
            return Ok(PathState::Missing);
        };
        self.resolve_value_path_state(value, &path[1..])
    }

    fn resolve_value_path_state(&self, value: Value, remaining: &[String]) -> OQLResult<PathState> {
        match value {
            Value::Null if remaining.is_empty() => Ok(PathState::Null),
            Value::Null => Ok(PathState::Missing),
            Value::Object(object) => self.resolve_object_path_state(&object, remaining),
            Value::Reference(reference) => {
                // The row referred to is read where the store holds it.
                if let Some(target) = self.referenced_document(&reference)? {
                    return if remaining.is_empty() {
                        Ok(PathState::Present(Value::Reference(reference)))
                    } else {
                        self.resolve_path_state(&target, remaining)
                    };
                }
                let Some(target) = self.resolve_objref_target(&reference)? else {
                    return Ok(PathState::BrokenReference);
                };
                if remaining.is_empty() {
                    Ok(PathState::Present(Value::Reference(reference)))
                } else {
                    self.resolve_path_state(&target, remaining)
                }
            }
            Value::GlobalReference(reference) => {
                if reference.is_null() {
                    return Ok(PathState::BrokenReference);
                }
                let Some(target) = self.store.navigate_global_reference(&reference)? else {
                    return Ok(PathState::BrokenReference);
                };
                if remaining.is_empty() {
                    Ok(PathState::Present(Value::GlobalReference(reference)))
                } else {
                    self.resolve_path_state(&target, remaining)
                }
            }
            other if remaining.is_empty() => Ok(PathState::Present(other)),
            _ => Ok(PathState::Missing),
        }
    }

    /// The document a reference points at, fetched once per statement.
    /// Many rows usually refer to few targets (orders to their customers),
    /// so traversing `.customer.country` for every row need not decode the
    /// same customer again each time.
    fn referenced_document(&self, reference: &ObjRef) -> OQLResult<Option<Arc<Document>>> {
        // A null reference points nowhere, and a missing target is left to the
        // slower lookup by id; real storage errors must propagate.
        let follow = || -> OQLResult<Option<Arc<Document>>> {
            if reference.is_null() {
                return Ok(None);
            }
            self.store.navigate_reference_shared(reference)
        };
        if !StatementGuard::active() {
            return follow();
        }
        if let Some(known) =
            STATEMENT.with(|scope| scope.borrow().referenced.get(reference).cloned())
        {
            return Ok(known);
        }
        let document = follow()?;
        STATEMENT.with(|scope| {
            scope
                .borrow_mut()
                .referenced
                .insert(*reference, document.clone())
        });
        Ok(document)
    }

    fn resolve_objref_target(&self, reference: &ObjRef) -> OQLResult<Option<Document>> {
        if let Some(document) = self.referenced_document(reference)? {
            return Ok(Some(document.as_ref().clone()));
        }

        let reference_id = reference.to_string_id();
        let Some((schema, document_id)) = reference_id.split_once('#') else {
            return Ok(None);
        };
        self.store.get_document(schema, &document_id.to_string())
    }

    /// Resolve nested field path with implicit null handling at every level
    /// This enables migration-free schema evolution by never throwing errors for missing fields
    fn resolve_nested_field_path(&self, document: &Document, path: &[String]) -> OQLResult<Value> {
        if path.is_empty() {
            return Ok(Value::Null);
        }

        let field_name = &path[0];
        let remaining_path = &path[1..];

        // Get the field value from the current document
        let field_value = match DocumentSystemField::from_name(field_name) {
            Some(system_field) => system_field.value(document),
            None => {
                // Regular field access - return null if field doesn't exist
                match document.get_field(field_name) {
                    Some(value) => value.clone(),
                    None => Value::Null, // Field doesn't exist - return null gracefully
                }
            }
        };

        // If this is the final field in the path, return its value
        if remaining_path.is_empty() {
            return Ok(field_value);
        }

        // We need to navigate deeper - handle different value types
        match field_value {
            Value::Reference(objref) => {
                // This is a reference - resolve it and continue navigation
                self.resolve_reference_and_continue(&objref, remaining_path)
            }
            Value::GlobalReference(objref) => {
                self.resolve_global_reference_and_continue(&objref, remaining_path)
            }
            Value::Object(nested_object) => {
                // This is a nested object - navigate into it
                self.resolve_object_field_path(&nested_object, remaining_path)
            }
            Value::Null => {
                // Field is null - any deeper navigation also returns null
                Ok(Value::Null)
            }
            _ => {
                // Trying to navigate into a non-reference, non-object value
                // In traditional systems this would be an error, but we return null gracefully
                Ok(Value::Null)
            }
        }
    }

    /// Resolve nested object field path with implicit null handling
    /// This enables deep navigation into nested objects like .profile.preferences.theme
    fn resolve_object_field_path(
        &self,
        object: &crate::document::Fields,
        path: &[String],
    ) -> OQLResult<Value> {
        if path.is_empty() {
            return Ok(Value::Null);
        }

        let field_name = &path[0];
        let remaining_path = &path[1..];

        // Get the field value from the nested object
        let field_value = match object.get(field_name) {
            Some(value) => value.clone(),
            None => Value::Null, // Field doesn't exist in nested object - return null gracefully
        };

        // If this is the final field in the path, return its value
        if remaining_path.is_empty() {
            return Ok(field_value);
        }

        // We need to navigate deeper - handle different value types
        match field_value {
            Value::Object(nested_object) => {
                // Navigate deeper into nested object
                self.resolve_object_field_path(&nested_object, remaining_path)
            }
            Value::Reference(objref) => {
                // This is a reference within a nested object - resolve it
                self.resolve_reference_and_continue(&objref, remaining_path)
            }
            Value::GlobalReference(objref) => {
                self.resolve_global_reference_and_continue(&objref, remaining_path)
            }
            Value::Null => {
                // Field is null - any deeper navigation also returns null
                Ok(Value::Null)
            }
            _ => {
                // Trying to navigate into a non-object, non-reference value
                // Return null gracefully instead of error
                Ok(Value::Null)
            }
        }
    }

    /// Resolve a reference and continue field path navigation
    ///
    /// This implements O(1) pointer-based navigation when the store resolves references directly.
    /// For other storage backends, falls back to document lookup.
    fn resolve_reference_and_continue(
        &self,
        objref: &ObjRef,
        remaining_path: &[String],
    ) -> OQLResult<Value> {
        if let Some(referenced_doc) = self.referenced_document(objref)? {
            return self.resolve_nested_field_path(&referenced_doc, remaining_path);
        }

        // Fallback path: Convert ObjRef to string ID for compatibility
        let ref_id = objref.to_string_id();

        // Parse the reference to get schema and document ID
        let (schema, doc_id) = if ref_id.contains('#') {
            let parts: Vec<&str> = ref_id.splitn(2, '#').collect();
            (parts[0], parts[1])
        } else if ref_id.starts_with("ref_") {
            // This is a hashed reference - we can't resolve it without a mapping
            // Return null gracefully for now
            return Ok(Value::Null);
        } else {
            // If no schema prefix, we can't resolve - return null gracefully
            return Ok(Value::Null);
        };

        // Try to load the referenced document
        match self.store.get_document(schema, &doc_id.to_string())? {
            Some(referenced_doc) => {
                // Successfully loaded - continue navigation
                self.resolve_nested_field_path(&referenced_doc, remaining_path)
            }
            None => {
                // Referenced document doesn't exist - return null gracefully
                Ok(Value::Null)
            }
        }
    }

    fn resolve_global_reference_and_continue(
        &self,
        objref: &GlobalObjRef,
        remaining_path: &[String],
    ) -> OQLResult<Value> {
        if objref.is_null() {
            return Ok(Value::Null);
        }

        match self.store.navigate_global_reference(objref)? {
            Some(referenced_doc) => {
                self.resolve_nested_field_path(&referenced_doc, remaining_path)
            }
            None => Ok(Value::Null),
        }
    }

    /// Convert a literal to a Value
    fn literal_to_value(&self, literal: &Literal) -> Value {
        match literal {
            Literal::String(s) => Value::String(s.clone().into()),
            Literal::Integer(i) => Value::Integer(*i),
            Literal::Float(f) => Value::Float(*f),
            Literal::Boolean(b) => Value::Boolean(*b),
            Literal::Null => Value::Null,
            Literal::Timestamp(instant) => Value::DateTime(*instant),
        }
    }


    /// Compare two values using the given operator.
    ///
    /// Comparison semantics live in [`crate::value_semantics`] so that this
    /// executor and the physical read pipeline cannot disagree. A comparison
    /// never fails; an undecidable one does not match.
    fn compare_values(
        &self,
        left: &Value,
        operator: &ComparisonOperator,
        right: &Value,
    ) -> OQLResult<bool> {
        // A reference is the document it points at, and a document is
        // identified by its id, so `.user == "u1"` asks whether the
        // reference targets that document.
        if matches!(
            (left, right),
            (
                Value::Reference(_) | Value::GlobalReference(_),
                Value::String(_) | Value::List(_) | Value::Object(_)
            ) | (
                Value::String(_) | Value::Object(_),
                Value::Reference(_) | Value::GlobalReference(_) | Value::List(_)
            )
        ) {
            // A row is likewise identified by its id, so a reference may be
            // compared with a row, and looked for among the rows of a
            // query: `.customer in customers.where { .city == "Lagos" }`.
            let referring = |value: &Value| matches!(value, Value::Reference(_) | Value::GlobalReference(_));
            let rows = referring(left) || referring(right);
            let left = Self::row_as_id(self.reference_as_id(left)?, rows);
            let right = Self::row_as_id(self.reference_as_id(right)?, rows);
            // `.customer == customers.where { .name == "Bob" }`: a query
            // that gives one row stands for that row when a reference is
            // asked whether it is it.
            let one_row = rows && matches!(operator, ComparisonOperator::Equal | ComparisonOperator::NotEqual);
            let the_one = |value: Value, other_is_an_id: bool| match value {
                Value::List(mut items) if one_row && other_is_an_id && items.len() == 1 => items.remove(0),
                value => value,
            };
            let (left_is_an_id, right_is_an_id) = (matches!(left, Value::String(_)), matches!(right, Value::String(_)));
            let (left, right) = (the_one(left, right_is_an_id), the_one(right, left_is_an_id));
            return Ok(crate::value_semantics::matches(&left, operator, &right));
        }
        // A list of references, as a path through a collection gives, is
        // likewise the ids of the documents referred to.
        if let (Value::List(items), Value::String(_)) = (left, right) {
            if items
                .iter()
                .any(|item| matches!(item, Value::Reference(_) | Value::GlobalReference(_)))
            {
                let left = self.reference_as_id(left)?;
                return Ok(crate::value_semantics::matches(&left, operator, right));
            }
        }
        Ok(crate::value_semantics::matches(left, operator, right))
    }

    /// A row, or each row of a list, as its id, when `rows` are being
    /// compared with a reference. Anything else is left as it is.
    fn row_as_id(value: Value, rows: bool) -> Value {
        if !rows {
            return value;
        }
        match value {
            Value::Object(fields) => match fields.get("id") {
                Some(id @ Value::String(_)) => id.clone(),
                _ => Value::Object(fields),
            },
            Value::List(items) => Value::List(items.into_iter().map(|item| Self::row_as_id(item, true)).collect()),
            other => other,
        }
    }

    /// Replace a reference, or references inside a list, with the id of the
    /// document referred to. A broken reference has no id.
    /// `value` as a client outside the process can hold it: every
    /// reference, at any depth, replaced by the id of the document it
    /// points at, which is also how a reference is written when inserting.
    /// A reference to a document that no longer exists becomes null.
    pub fn with_reference_ids(&self, value: &Value) -> OQLResult<Value> {
        Ok(match value {
            Value::Reference(_) | Value::GlobalReference(_) => self.reference_as_id(value)?,
            Value::List(items) => Value::List(
                items
                    .iter()
                    .map(|item| self.with_reference_ids(item))
                    .collect::<OQLResult<_>>()?,
            ),
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(name, value)| Ok((name.clone(), self.with_reference_ids(value)?)))
                    .collect::<OQLResult<_>>()?,
            ),
            other => other.clone(),
        })
    }

    fn reference_as_id(&self, value: &Value) -> OQLResult<Value> {
        Ok(match value {
            Value::Reference(reference) => match self.referenced_document(reference)? {
                Some(document) => Value::String(document.id.clone().into()),
                None => self
                    .resolve_objref_target(reference)?
                    .map(|document| Value::String(document.id.into()))
                    .unwrap_or(Value::Null),
            },
            Value::GlobalReference(reference) => self
                .store
                .navigate_global_reference(reference)?
                .map(|document| Value::String(document.id.into()))
                .unwrap_or(Value::Null),
            Value::List(items) => Value::List(
                items
                    .iter()
                    .map(|item| self.reference_as_id(item))
                    .collect::<OQLResult<_>>()?,
            ),
            other => other.clone(),
        })
    }

    /// Check if two values are equal
    fn values_equal(&self, left: &Value, right: &Value) -> bool {
        crate::value_semantics::equal(left, right)
    }

    /// Test the natural order of two values. Unordered pairs (a null, or
    /// unrelated types) satisfy no ordering.
    fn compare_ordered_values<F>(
        &self,
        left: &Value,
        right: &Value,
        compare_fn: F,
    ) -> OQLResult<bool>
    where
        F: Fn(std::cmp::Ordering) -> bool,
    {
        Ok(crate::value_semantics::compare(left, right).is_some_and(compare_fn))
    }

    /// Apply SELECT projection to documents
    fn apply_select_projection(
        &self,
        documents: Vec<Document>,
        select_block: &SelectBlock,
    ) -> OQLResult<Vec<Document>> {
        // Check if any field is an aggregation function
        let has_aggregation = select_block
            .fields
            .iter()
            .any(|field| Self::expression_contains_aggregate(&field.expression));

        // Check if we're dealing with grouped data (documents with schema "group")
        let is_grouped_data = documents.iter().any(|doc| doc.schema == "group");

        // After `partition_by` a select keeps every row, and an aggregate
        // in it is over the row's partition.
        if documents
            .first()
            .is_some_and(|row| row.fields.contains_key(PARTITION_FIELD))
        {
            return self.select_by_position(documents, select_block);
        }

        // A select with a total and a row's own value beside it, as in
        // `select { id, share: .total / sum(.total) }`, is every row with
        // the total over all of them: one partition that holds every row.
        if has_aggregation
            && !is_grouped_data
            && select_block.fields.iter().any(|field| Self::reads_the_row(&field.expression))
        {
            let all_rows = GroupByBlock {
                fields: Vec::new(),
                computed: Vec::new(),
            };
            let documents = self.apply_partition_by(documents, &all_rows)?;
            return self.select_by_position(documents, select_block);
        }

        if has_aggregation && !is_grouped_data {
            // Handle aggregation over all documents - return single result document
            let mut projected_fields = crate::document::Fields::default();

            // A path or a library statistic in such a select ranges over
            // every row, as it does over the rows of a group. The rows are
            // then held as one group, where the statement can keep them.
            let needs_whole = StatementGuard::active()
                && select_block
                    .fields
                    .iter()
                    .any(|field| Self::expression_reads_whole_input(&field.expression));
            let (documents, _whole) = if needs_whole {
                let mut fields = crate::document::Fields::default();
                fields.insert(
                    "_group_schema".to_string(),
                    Value::String(documents.first().map(|row| row.schema.to_string()).unwrap_or_default().into()),
                );
                fields.insert("group_count".to_string(), Value::Integer(documents.len() as i64));
                let key = StatementScope::keep_group_rows(documents);
                let rows = StatementScope::group_rows(&key).expect("just kept");
                fields.insert("_group_rows".to_string(), Value::String(key.into()));
                WHOLE_INPUT.with(|whole| {
                    whole.borrow_mut().push(Document::with_id(
                        "group_0".to_string(),
                        "group".to_string(),
                        fields,
                    ))
                });
                (rows, Some(WholeInputGuard))
            } else {
                (Arc::new(documents), None)
            };

            for select_field in &select_block.fields {
                let field_name = match &select_field.alias {
                    Some(alias) => alias.clone(),
                    None => match &select_field.expression {
                        Expression::FunctionCall { name, .. } => name.clone(),
                        Expression::FieldAccess(field_access) => field_access
                            .path
                            .last()
                            .unwrap_or(&"unknown".to_string())
                            .clone(),
                        _ => "computed".to_string(),
                    },
                };

                let value = self.evaluate_collection_aggregate_expression(
                    &documents,
                    &select_field.expression,
                )?;

                projected_fields.insert(field_name, value);
            }

            let projected_doc = Document::with_id(
                "aggregation_result".to_string(),
                "aggregation".to_string(),
                projected_fields,
            );

            Ok(vec![projected_doc])
        } else {
            if select_block
                .fields
                .iter()
                .any(|field| Self::expression_uses_position(&field.expression))
            {
                return self.select_by_position(documents, select_block);
            }
            // Handle regular projection - return one document per input document
            let mut projected_documents = Vec::with_capacity(documents.len());
            let planned = Self::plan_select(select_block);
            for document in documents {
                let projected_fields = match &planned {
                    Some(shape) => self.select_row_planned(&document, select_block, shape)?,
                    None => self.select_row(&document, select_block)?,
                };
                projected_documents.push(document.into_projected_fields(projected_fields));
            }
            Ok(projected_documents)
        }
    }

    /// Whether an expression reads a value of the row in hand, outside any
    /// aggregate and any chain over a collection.
    fn reads_the_row(expression: &Expression) -> bool {
        let any = |parts: &[&Expression]| parts.iter().any(|part| Self::reads_the_row(part));
        match expression {
            Expression::FieldAccess(access) => !access.path.is_empty() && access.path[0] != "*",
            Expression::Identifier(name) => {
                !name.starts_with('$')
                    && CallFrame::value(name).is_none()
                    && CallFrame::row(name).is_none()
                    && CallFrame::collection(name).is_none()
            }
            Expression::FunctionCall { name, .. } if Self::is_aggregate_name(name) => false,
            Expression::FunctionCall { name, args } => {
                !Self::is_library_statistic_of_a_path(name, args) && args.iter().any(Self::reads_the_row)
            }
            Expression::BinaryOp { left, right, .. }
            | Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right) => any(&[left, right]),
            Expression::LogicalNot(inner) => Self::reads_the_row(inner),
            Expression::IfThenElse { then_expr, else_expr, .. } => any(&[then_expr, else_expr]),
            Expression::ChainedAccess { base, .. } => Self::reads_the_row(base),
            Expression::ArrayAccess { array, index } => any(&[array, index]),
            Expression::ArrayLiteral(items) | Expression::Block(items) => items.iter().any(Self::reads_the_row),
            Expression::ObjectLiteral(fields) => fields.iter().any(|field| Self::reads_the_row(&field.value)),
            // A chain over a collection, a query, a comparison, a literal.
            _ => false,
        }
    }

    /// A `select` that uses position functions: every row is shaped with
    /// the rows around it in reach.
    fn select_by_position(
        &self,
        documents: Vec<Document>,
        select_block: &SelectBlock,
    ) -> OQLResult<Vec<Document>> {
        // The rows of one frame are shaped, each with the others in reach,
        // and the frame is let go.
        let shape = |rows: Vec<Document>, projected: &mut Vec<Document>| -> OQLResult<()> {
            self.shape_frame(WindowFrame::new(rows)?, select_block, &[], projected)
        };
        let mut documents = documents;
        let mut projected = Vec::with_capacity(documents.len());
        match WindowFrame::partitions_in_turn(&documents) {
            // Each partition's rows come together, one partition after
            // another, as they do when the rows were sorted by what they
            // are partitioned by. A row's reach is its own partition, so
            // each is shaped on its own and let go before the next is
            // begun: the rows as they came and the rows as they are shaped
            // are then never both held in full.
            Some(lengths) if lengths.len() > 1 => {
                // Taken from the end, so that what is left can shrink.
                documents.reverse();
                for length in lengths {
                    let mut rows = documents.split_off(documents.len() - length);
                    rows.reverse();
                    if documents.capacity() > 2 * documents.len() + 1_024 {
                        documents.shrink_to_fit();
                    }
                    shape(rows, &mut projected)?;
                }
            }
            _ => shape(documents, &mut projected)?,
        }
        Ok(projected)
    }

    /// Shape the rows of one frame, each with the others in reach.
    fn shape_frame(
        &self,
        frame: WindowFrame,
        select_block: &SelectBlock,
        compiled: &[Option<crate::compiled::WindowValue<'_>>],
        projected: &mut Vec<Document>,
    ) -> OQLResult<()> {
        let frame = std::rc::Rc::new(frame);
        WINDOWS.with(|frames| frames.borrow_mut().push(frame.clone()));
        let _guard = WindowGuard;
        let planned = Self::plan_select(select_block);
        for position in 0..frame.rows.len() {
            let row = &frame.rows[position];
            frame.position.set(position);
            let fields = match &planned {
                Some(shape) if !compiled.is_empty() => {
                    let mut values = Vec::with_capacity(select_block.fields.len());
                    for (field, compiled) in select_block.fields.iter().zip(compiled) {
                        let known = compiled.as_ref().and_then(|value| value(&*frame, position));
                        values.push(match known {
                            Some(value) => value.into_owned(),
                            None => self.evaluate_expression(row, &field.expression)?,
                        });
                    }
                    COMPILED_ROWS.with(|count| count.set(count.get() + 1));
                    crate::document::Fields::from_shape(shape.clone(), values)
                }
                Some(shape) => self.select_row_planned(row, select_block, shape)?,
                None => self.select_row(row, select_block)?,
            };
            projected.push(row.with_projected_fields(fields));
        }
        Ok(())
    }

    /// `sort`, `partition_by` and a `select` of plain named entries over a
    /// whole collection the store holds: the stored rows are passed on where
    /// they are, their partitions noted beside them, and the only rows made
    /// are the ones the select gives. `None` when the store does not hold
    /// the rows.
    fn select_over_stored(
        &self,
        collection: &str,
        sort: &SortBlock,
        partition: &GroupByBlock,
        select_block: &SelectBlock,
    ) -> OQLResult<Option<Vec<Document>>> {
        let Some(stored) = self.store.scan_documents_shared(collection)? else {
            return Ok(None);
        };
        within_budget(stored.len())?;
        self.check_sort_functions(sort)?;
        let lent: Vec<&Arc<Document>> = stored.iter().collect();
        let sorted: Vec<Arc<Document>> = self
            .sorted_positions_of_stored(&lent, sort, None)
            .into_iter()
            .map(|position| lent[position].clone())
            .collect();
        let mut known: HashMap<Vec<u8>, u32> = HashMap::new();
        let mut numbers = Vec::with_capacity(sorted.len());
        let mut key = Vec::with_capacity(partition.fields.len() + partition.computed.len());
        let mut encoded = Vec::new();
        // The rows are usually sorted by what they are partitioned on, so
        // most have the values of the row before and take its number with
        // no key to make. Only a value the row holds under a plain name is
        // compared so: it is what reading the field would give.
        fn held<'a>(document: &'a Document, field: &FieldAccess) -> Option<&'a Value> {
            match field.path.as_slice() {
                [name] if DocumentSystemField::from_name(name).is_none() => document.fields.get(name),
                _ => None,
            }
        }
        let mut previous: Option<&Arc<Document>> = None;
        for document in &sorted {
            let same = partition.computed.is_empty()
                && previous.replace(document).is_some_and(|before| {
                    partition.fields.iter().all(|field| {
                        let value = held(document, field);
                        value.is_some() && held(before, field) == value
                    })
                });
            if same {
                numbers.extend_from_within(numbers.len() - 1..);
                continue;
            }
            key.clear();
            for field in &partition.fields {
                key.push(Self::canonical_key_value(&self.get_field_value(document, field)?));
            }
            for computed in &partition.computed {
                key.push(Self::canonical_key_value(
                    &self.evaluate_expression(document, &computed.expression)?,
                ));
            }
            encoded.clear();
            bincode::serialize_into(&mut encoded, &key).map_err(|error| OQLError::Generic {
                message: format!("Failed to encode partition key: {error}"),
            })?;
            let number = match known.get(encoded.as_slice()) {
                Some(number) => *number,
                None => {
                    let next = known.len() as u32;
                    known.insert(encoded.clone(), next);
                    next
                }
            };
            numbers.push(number);
        }
        let mut projected = Vec::with_capacity(sorted.len());
        // The select's entries, turned into closures where they can be.
        let literal = |literal: &Literal| self.literal_to_value(literal);
        let id_of = |reference: &ObjRef| {
            let target = self.referenced_document(reference).ok().flatten()?;
            Some(Value::String(target.id.clone().into()))
        };
        let names_row = |operation: &Operation| Self::operation_names(operation, collection);
        let user_defined = |name: &str| self.functions.get_user_function(name).is_some();
        let scope = crate::compiled::WindowScope {
            schema: self.schema_of(collection)?,
            literal: &literal,
            id_of: &id_of,
            names_row: &names_row,
            user_defined: &user_defined,
        };
        let mut compiled: Vec<Option<crate::compiled::WindowValue<'_>>> = Vec::new();
        if COMPILED_FILTERS.with(std::cell::Cell::get) && !CallFrame::any_active() {
            compiled = select_block
                .fields
                .iter()
                .map(|field| crate::compiled::window_value(&field.expression, &scope))
                .collect();
            if compiled.iter().all(Option::is_none) {
                compiled.clear();
            }
        }
        // Numbers are given in the order partitions are first met, so they
        // only rise when each partition's rows are together.
        if numbers.is_sorted() {
            let mut rows = sorted.into_iter();
            for run in numbers.chunk_by(|left, right| left == right) {
                let frame = WindowFrame::over_stored(rows.by_ref().take(run.len()).collect(), run);
                self.shape_frame(frame, select_block, &compiled, &mut projected)?;
            }
        } else {
            let frame = WindowFrame::over_stored(sorted, &numbers);
            self.shape_frame(frame, select_block, &compiled, &mut projected)?;
        }
        SELECTS_IN_PLACE_RUN.with(|count| count.set(count.get() + 1));
        Ok(Some(projected))
    }

    /// Whether an expression calls a position function on the rows of the
    /// select it is written in. A nested query or collection has its own
    /// rows, so it is not looked into.
    fn expression_uses_position(expression: &Expression) -> bool {
        let any = |expressions: &[Expression]| expressions.iter().any(Self::expression_uses_position);
        match expression {
            Expression::FunctionCall { name, args } => {
                WindowFrame::is_position_function(name) || any(args)
            }
            Expression::IfThenElse { condition, then_expr, else_expr } => {
                Self::condition_uses_position(condition)
                    || Self::expression_uses_position(then_expr)
                    || Self::expression_uses_position(else_expr)
            }
            Expression::Match { expr, arms } => {
                Self::expression_uses_position(expr)
                    || arms.iter().any(|arm| {
                        arm.guard.as_ref().is_some_and(Self::condition_uses_position)
                            || Self::expression_uses_position(&arm.body)
                    })
            }
            Expression::LogicalAnd(left, right) | Expression::LogicalOr(left, right) => {
                Self::expression_uses_position(left) || Self::expression_uses_position(right)
            }
            Expression::BinaryOp { left, right, .. } => {
                Self::expression_uses_position(left) || Self::expression_uses_position(right)
            }
            Expression::LogicalNot(inner) => Self::expression_uses_position(inner),
            Expression::ArrayAccess { array, index } => {
                Self::expression_uses_position(array) || Self::expression_uses_position(index)
            }
            Expression::ChainedAccess { base, .. } => Self::expression_uses_position(base),
            Expression::Block(items) | Expression::ArrayLiteral(items) => any(items),
            Expression::ObjectLiteral(fields) => fields
                .iter()
                .any(|field| Self::expression_uses_position(&field.value)),
            Expression::ConditionExpr(condition) => Self::condition_uses_position(condition),
            // `so_far()` is the rows up to this one.
            Expression::CollectionExpression { source, .. } => {
                matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR)
            }
            Expression::Identifier(_)
            | Expression::FieldAccess(_)
            | Expression::Literal(_)
            | Expression::QueryExpression { .. } => false,
        }
    }

    /// Whether an expression calls the function `wanted` on the rows of the
    /// select it is written in. Anything this cannot see into counts.
    fn expression_calls(expression: &Expression, wanted: &str) -> bool {
        let calls = |node: &Expression| Self::expression_calls(node, wanted);
        fn condition(node: &Condition, wanted: &str, calls: &dyn Fn(&Expression) -> bool) -> bool {
            match node {
                Condition::Comparison { left, right, .. } => calls(left) || calls(right),
                Condition::And(left, right) | Condition::Or(left, right) => {
                    condition(left, wanted, calls) || condition(right, wanted, calls)
                }
                Condition::Not(inner) => condition(inner, wanted, calls),
            }
        }
        match expression {
            Expression::FunctionCall { name, args } => name == wanted || args.iter().any(calls),
            Expression::IfThenElse { condition: test, then_expr, else_expr } => {
                condition(test, wanted, &calls) || calls(then_expr) || calls(else_expr)
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => calls(left) || calls(right),
            Expression::LogicalNot(inner) => calls(inner),
            Expression::ArrayAccess { array, index } => calls(array) || calls(index),
            Expression::ChainedAccess { base, .. } => calls(base),
            Expression::Block(items) | Expression::ArrayLiteral(items) => items.iter().any(calls),
            Expression::ObjectLiteral(fields) => fields.iter().any(|field| calls(&field.value)),
            Expression::ConditionExpr(test) => condition(test, wanted, &calls),
            // A chain on the rows so far may call it for those rows.
            Expression::CollectionExpression { source, operations }
                if matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::ROWS_SO_FAR) =>
            {
                serde_json::to_string(operations)
                    .map_or(true, |text| text.contains(&format!("\"{wanted}\"")))
            }
            Expression::Identifier(_)
            | Expression::FieldAccess(_)
            | Expression::Literal(_)
            | Expression::QueryExpression { .. }
            | Expression::CollectionExpression { .. } => false,
            Expression::Match { .. } => true,
        }
    }

    fn condition_uses_position(condition: &Condition) -> bool {
        match condition {
            Condition::Comparison { left, right, .. } => {
                Self::expression_uses_position(left) || Self::expression_uses_position(right)
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::condition_uses_position(left) || Self::condition_uses_position(right)
            }
            Condition::Not(inner) => Self::condition_uses_position(inner),
        }
    }

    /// Evaluate a position function for the row its select is shaping.
    fn evaluate_position_function(&self, name: &str, args: &[Expression]) -> OQLResult<Value> {
        let Some(frame) = WINDOWS.with(|frames| frames.borrow().last().cloned()) else {
            return Err(OQLError::FunctionError {
                message: format!(
                    "{name}() depends on a row's position among the rows being selected, so it \
                     belongs in a select"
                ),
            });
        };
        let arity = |expected: std::ops::RangeInclusive<usize>, form: &str| {
            if expected.contains(&args.len()) {
                Ok(())
            } else {
                Err(OQLError::FunctionError {
                    message: format!("{name} is written {form}"),
                })
            }
        };
        let position = frame.position.get();
        let (partition, place) = frame.place[position];
        let members = &frame.members[partition];
        // Evaluate for another row of the frame as if it were being shaped.
        let at = |row: usize, expression: &Expression| {
            frame.position.set(row);
            let value = self.evaluate_expression(&frame.rows[row], expression);
            frame.position.set(position);
            value
        };
        match name {
            "row_number" => {
                arity(0..=0, "row_number()")?;
                Ok(Value::Integer(place as i64 + 1))
            }
            // The rows of the partition dealt into `n` buckets as evenly as
            // they go, the earlier buckets taking what is left over.
            "ntile" => {
                arity(1..=1, "ntile(buckets)")?;
                let buckets = (self.evaluate_row_count(name, &args[0])? as usize).max(1);
                let (size, over) = (members.len() / buckets, members.len() % buckets);
                let bucket = match place < over * (size + 1) {
                    true => place / (size + 1),
                    false => over + (place - over * (size + 1)) / size.max(1),
                };
                Ok(Value::Integer(bucket as i64 + 1))
            }
            // The share of the partition's rows at or before this one's
            // value: rows with the same value share it.
            "cume_dist" => {
                arity(1..=1, "with the value the rows are ordered by, as in cume_dist(.score)")?;
                let mine = at(members[place], &args[0])?;
                let mut end = place + 1;
                while end < members.len() && self.values_equal(&mine, &at(members[end], &args[0])?) {
                    end += 1;
                }
                Ok(Value::Float(end as f64 / members.len() as f64))
            }
            "prev" | "next" => {
                arity(1..=2, "prev(value) or prev(value, rows)")?;
                let distance = match args.get(1) {
                    Some(distance) => self.evaluate_row_count(name, distance)? as usize,
                    None => 1,
                };
                let target = if name == "prev" {
                    place.checked_sub(distance)
                } else {
                    place.checked_add(distance)
                };
                match target.and_then(|target| members.get(target)) {
                    Some(row) => at(*row, &args[0]),
                    None => Ok(Value::Null),
                }
            }
            _ => {
                arity(1..=1, "with the value to rank by, as in rank(.score)")?;
                // One state per call site and partition. The call is known
                // by where its name is held, which the query keeps in place.
                let key = (name.as_ptr() as usize, partition);
                let mut state = frame.running.borrow_mut().remove(&key).unwrap_or_default();
                // An earlier row asked after a later one: start over.
                if state.taken > place + 1 {
                    state = Running::default();
                }
                while state.taken <= place {
                    let value = at(members[state.taken], &args[0])?;
                    // Rows that follow one another with equal values share
                    // a rank.
                    let tied = match &state.last {
                        Some(last) => self.values_equal(last, &value),
                        None => false,
                    };
                    if !tied {
                        state.rank = state.taken as i64 + 1;
                        state.dense_rank += 1;
                    }
                    state.last = Some(value);
                    state.taken += 1;
                }
                let answer = if name == "dense_rank" { state.dense_rank } else { state.rank };
                frame.running.borrow_mut().insert(key, state);
                // How far through the partition the rank is, from 0 to 1.
                if name == "percent_rank" {
                    return Ok(Value::Float(match members.len() {
                        0 | 1 => 0.0,
                        rows => (answer - 1) as f64 / (rows - 1) as f64,
                    }));
                }
                Ok(Value::Integer(answer))
            }
        }
    }

    /// `so_far()` and what is chained on it: the rows of the partition from
    /// its first row to the one being shaped, in order.
    ///
    /// A reduction of all of them (`so_far().amount.sum()`) is kept as a
    /// running state, so each row adds itself to what the rows before it
    /// gave. One of the last few (`so_far().last(7).amount.avg()`) reads
    /// those few. Only a chain that is neither copies the rows.
    #[inline(never)]
    fn rows_so_far(
        &self,
        scope_document: &Document,
        operations: &[Operation],
        collection_scope: &str,
    ) -> OQLResult<Value> {
        let frame = WINDOWS
            .with(|frames| frames.borrow().last().cloned())
            .filter(|frame| {
                frame
                    .rows
                    .get(frame.position.get())
                    .is_some_and(|row| std::ptr::eq(row, scope_document))
            })
            .ok_or_else(|| OQLError::FunctionError {
                message: "so_far() is the rows up to the one a select is shaping, so it belongs \
                          in a select, as in events.sort { .at.asc }.select { total: \
                          so_far().amount.sum() }"
                    .to_string(),
            })?;
        let position = frame.position.get();
        let (partition, place) = frame.place[position];
        let members = &frame.members[partition][..=place];
        let schema = scope_document.schema.as_str();

        // Filters that ask only about the row they test run against the
        // rows where they are, each as if it were the row being shaped, so
        // `prev` in one is that row's own neighbour.
        let filters_from = |from: usize| {
            operations[from..]
                .iter()
                .take_while(|operation| {
                    matches!(operation, Operation::Where(_)) && !Self::operation_names(operation, schema)
                })
                .count()
        };
        let passes = |row: usize, filters: &[Operation]| -> OQLResult<bool> {
            frame.position.set(row);
            let mut passed = Ok(true);
            for operation in filters {
                if let Operation::Where(block) = operation {
                    match self.evaluate_condition(&frame.rows[row], &block.condition) {
                        Ok(true) => {}
                        other => {
                            passed = other;
                            break;
                        }
                    }
                }
            }
            frame.position.set(position);
            passed
        };
        let lead = filters_from(0);
        let window = match operations.get(lead) {
            Some(Operation::Last(count)) => Some(self.evaluate_row_count("last", count)? as usize),
            _ => None,
        };
        let after = lead + usize::from(window.is_some());
        let trail = filters_from(after);
        let rest = &operations[after + trail..];
        let reduction = self
            .reduction_of_rows(schema, rest)?
            .filter(|(_, input)| !input.as_ref().is_some_and(|input| Self::expression_names(input, schema)));
        // Take one row into a reduction. `false` when its value is not one
        // a running state can hold, and the rows must be read the long way.
        let take = |state: &mut Running, name: &str, input: Option<&Expression>, row: usize| -> OQLResult<bool> {
            let value = match input {
                Some(expression) => {
                    frame.position.set(row);
                    let value = self.evaluate_expression(&frame.rows[row], expression);
                    frame.position.set(position);
                    value?
                }
                None => Value::Boolean(true),
            };
            if matches!(value, Value::List(_) | Value::Object(_)) {
                return Ok(false);
            }
            self.take_into_running(name, state, value)?;
            Ok(true)
        };

        // Every row so far, reduced: carried from row to row.
        if let (None, Some((name, input))) = (window, &reduction) {
            let key = (operations.as_ptr() as usize, partition);
            let mut state = frame.running.borrow_mut().remove(&key).unwrap_or_default();
            if state.taken > place + 1 {
                state = Running::default();
            }
            while !state.unfit && state.taken <= place {
                let row = members[state.taken];
                if passes(row, &operations[..lead])? && !take(&mut state, name, input.as_ref(), row)? {
                    state.unfit = true;
                }
                state.taken += 1;
            }
            let answer = (!state.unfit).then(|| state.answer(name));
            frame.running.borrow_mut().insert(key, state);
            if let Some(answer) = answer {
                return Ok(answer);
            }
        }

        // The rows the chain narrows to, by where they are.
        let mut chosen: Vec<usize> = Vec::new();
        if lead == 0 {
            let from = window.map_or(0, |count| members.len().saturating_sub(count));
            chosen.extend_from_slice(&members[from..]);
        } else {
            for row in members {
                if passes(*row, &operations[..lead])? {
                    chosen.push(*row);
                }
            }
            if let Some(count) = window {
                chosen.drain(..chosen.len().saturating_sub(count));
            }
        }
        if trail > 0 {
            let mut kept = Vec::with_capacity(chosen.len());
            for row in chosen {
                if passes(row, &operations[after..after + trail])? {
                    kept.push(row);
                }
            }
            chosen = kept;
        }
        if let (Some(_), Some((name, input))) = (window, &reduction) {
            let mut state = Running::default();
            let mut fits = true;
            for row in &chosen {
                if !take(&mut state, name, input.as_ref(), *row)? {
                    fits = false;
                    break;
                }
            }
            if fits {
                return Ok(state.answer(name));
            }
        }
        self.run_collection_operations(
            chosen.into_iter().map(|row| frame.rows[row].clone()).collect(),
            false,
            rest,
            scope_document,
            collection_scope,
        )
    }

    /// The reduction that ends a chain over rows, as the aggregate's name
    /// and the value it takes from each row; `None` for a count of rows.
    /// `None` altogether when the chain does not end in one a running state
    /// can keep.
    fn reduction_of_rows(
        &self,
        schema: &str,
        operations: &[Operation],
    ) -> OQLResult<Option<(&'static str, Option<Expression>)>> {
        let named = |name: &str| match name {
            "sum" => Some("sum"),
            "avg" => Some("avg"),
            "min" => Some("min"),
            "max" => Some("max"),
            _ => None,
        };
        let one_field = |field: &FieldAccess| -> OQLResult<Option<Expression>> {
            Ok(match field.path.as_slice() {
                [name] if name != "*" && !self.is_relationship(schema, name)? => {
                    Some(Expression::FieldAccess(field.clone()))
                }
                _ => None,
            })
        };
        Ok(match operations {
            [Operation::Count] => Some(("count", None)),
            [Operation::Sum(field)] => one_field(field)?.map(|input| ("sum", Some(input))),
            [Operation::Avg(field)] => one_field(field)?.map(|input| ("avg", Some(input))),
            [Operation::Min(field)] => one_field(field)?.map(|input| ("min", Some(input))),
            [Operation::Max(field)] => one_field(field)?.map(|input| ("max", Some(input))),
            [Operation::AggregateExpr { function, input }]
                if !Self::expression_is_nested(input)
                    && !Self::expression_contains_aggregate(input) =>
            {
                named(function).map(|name| (name, Some(input.clone())))
            }
            // `.amount.sum()`: the values of one field, reduced.
            [Operation::Step(step), reduction] => match (one_field(step)?, step.path.as_slice()) {
                (Some(_), [field]) => match Self::reduction_naming(field, std::slice::from_ref(reduction)) {
                    Some(named) => self.reduction_of_rows(schema, &named)?,
                    None => None,
                },
                _ => None,
            },
            _ => None,
        })
    }

    /// Take one more row's value into a running reduction.
    fn take_into_running(&self, name: &str, state: &mut Running, value: Value) -> OQLResult<()> {
        if value.is_null() {
            return Ok(());
        }
        state.count += 1;
        match name {
            "sum" | "avg" => match value {
                Value::Integer(integer) => {
                    state.integer_sum = state.integer_sum.checked_add(integer).ok_or_else(|| {
                        OQLError::FunctionError {
                            message: format!("{name} overflowed a whole number"),
                        }
                    })?;
                }
                Value::Float(float) => {
                    state.float_sum += float;
                    state.has_float = true;
                }
                other => {
                    return Err(OQLError::TypeError {
                        expected: "numeric type".to_string(),
                        actual: other.type_name().to_string(),
                    })
                }
            },
            "min" | "max" => {
                let replaces = match &state.extreme {
                    None => true,
                    Some(current) => self.compare_ordered_values(&value, current, |order| {
                        if name == "min" {
                            order.is_lt()
                        } else {
                            order.is_gt()
                        }
                    })?,
                };
                if replaces {
                    state.extreme = Some(value);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The fields one row takes when a `select` without aggregates shapes
    /// it.
    /// What a select gives for every row, worked out once: when each entry is one plain value
    /// under a name of its own, the shape of the rows it makes, so that no row looks the names up
    /// again.
    fn plan_select(select_block: &SelectBlock) -> Option<Arc<crate::fields::Shape>> {
        let mut names = Vec::with_capacity(select_block.fields.len());
        for field in &select_block.fields {
            if field.alias.is_none() && Self::is_all_fields(&field.expression) {
                return None;
            }
            if let Expression::FunctionCall { name, .. } = &field.expression {
                if name == crate::parser::SPREAD_FIELDS {
                    return None;
                }
            }
            if matches!(&field.expression, Expression::Identifier(marker) if marker == crate::parser::OMITTED_FIELD) {
                return None;
            }
            names.push(match &field.alias {
                Some(alias) => alias.as_str(),
                None => match &field.expression {
                    Expression::FieldAccess(access) => access.path.last().map_or("unknown", String::as_str),
                    Expression::FunctionCall { name, .. } => name.as_str(),
                    _ => "computed",
                },
            });
        }
        // One entry over a plain-value row keeps the plain value; that is left to `select_row`.
        if names.len() == 1 {
            return None;
        }
        crate::fields::Shape::of_names(names)
    }

    /// [`Self::select_row`] for a select that [`Self::plan_select`] gave a shape.
    fn select_row_planned(
        &self,
        document: &Document,
        select_block: &SelectBlock,
        shape: &Arc<crate::fields::Shape>,
    ) -> OQLResult<crate::document::Fields> {
        let mut values = Vec::with_capacity(select_block.fields.len());
        for select_field in &select_block.fields {
            values.push(self.evaluate_expression(document, &select_field.expression)?);
        }
        Ok(crate::document::Fields::from_shape(shape.clone(), values))
    }

    fn select_row(
        &self,
        document: &Document,
        select_block: &SelectBlock,
    ) -> OQLResult<crate::document::Fields> {
        let mut projected_fields = crate::document::Fields::with_capacity_and_hasher(select_block.fields.len(), Default::default());

        for select_field in &select_block.fields {
            // `*` stands for every field of the row. Entries written
            // after it add to, or replace, what it brought in.
            if select_field.alias.is_none() && Self::is_all_fields(&select_field.expression)
            {
                projected_fields.extend(
                    document
                        .fields
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                );
                continue;
            }
            // `...address` puts the fields of an object in the row.
            if let Expression::FunctionCall { name, args } = &select_field.expression {
                if name == crate::parser::SPREAD_FIELDS {
                    let spread = match args.first() {
                        Some(of) => self.with_reference_rows(self.evaluate_expression(document, of)?)?,
                        None => Value::Null,
                    };
                    match spread {
                        Value::Object(fields) => projected_fields
                            .extend(fields.iter().map(|(name, value)| (name.clone(), value.clone()))),
                        Value::Null => {}
                        other => {
                            return Err(OQLError::TypeError {
                                expected: "an object to take the fields of".to_string(),
                                actual: other.type_name().to_string(),
                            })
                        }
                    }
                    continue;
                }
            }
            // `-name` leaves out a field that `*` brought in.
            if matches!(&select_field.expression, Expression::Identifier(marker) if marker == crate::parser::OMITTED_FIELD)
            {
                if let Some(name) = &select_field.alias {
                    projected_fields.remove(name);
                }
                continue;
            }
            let field_name = match &select_field.alias {
                Some(alias) => alias.clone(),
                None => {
                    // Extract field name from expression
                    match &select_field.expression {
                        Expression::FieldAccess(field_access) => field_access
                            .path
                            .last()
                            .unwrap_or(&"unknown".to_string())
                            .clone(),
                        Expression::FunctionCall { name, .. } => name.clone(),
                        _ => "computed".to_string(),
                    }
                }
            };

            let value = self.evaluate_expression(document, &select_field.expression)?;

            projected_fields.insert(field_name, value);
        }
        // Plain values shaped by one unnamed entry are still plain values:
        // `.tags.select { upper(.) }` is a list of text, not of objects.
        if let ([only], true) = (select_block.fields.as_slice(), document.fields.contains_key(SCALAR_ROW_FIELD)) {
            let named = match &only.expression {
                Expression::FieldAccess(access) => !access.path.is_empty(),
                _ => false,
            };
            if only.alias.is_none() && !named && projected_fields.len() == 1 {
                if let Some(value) = projected_fields.values().next().cloned() {
                    return Ok(crate::document::Fields::from_iter([(SCALAR_ROW_FIELD.to_string(), value)]));
                }
            }
        }
        Ok(projected_fields)
    }

    /// A reference as the row it is to, for the fields of that row to be
    /// read; anything else as it is.
    fn with_reference_rows(&self, value: Value) -> OQLResult<Value> {
        Ok(match &value {
            Value::Reference(reference) => match self.referenced_document(reference)? {
                Some(document) => Self::row_as_value(&document),
                None => Value::Null,
            },
            _ => value,
        })
    }

    /// `created_at` and `updated_at` are kept by Owl on every row, so a value written to them
    /// would be read back as something else. Say so, and point at a field of the writer's own.
    fn refuse_written_system_time(name: &str) -> OQLResult<()> {
        let when = match name.split('.').next().unwrap_or(name) {
            "created_at" => "when the row is inserted",
            "updated_at" => "each time the row changes",
            _ => return Ok(()),
        };
        Err(OQLError::SchemaValidation {
            message: format!(
                "'{}' is set by Owl {when} and cannot be written. Declare a field of your own, such as 'at', for a time of yours.",
                name.split('.').next().unwrap_or(name)
            ),
        })
    }

    /// Apply INSERT operation
    fn apply_insert_operation(
        &self,
        collection: &str,
        insert_block: &InsertBlock,
    ) -> OQLResult<Vec<Document>> {
        for insert_field in &insert_block.fields {
            Self::refuse_written_system_time(&insert_field.name)?;
        }
        // Convert insert fields to document fields
        let mut fields = crate::document::Fields::default();

        // Create a temporary empty document for expression evaluation context
        let temp_doc = Document::new(collection.to_string(), crate::document::Fields::default());

        // Get schema if it exists for type conversion
        let schema = self.store.get_schema(collection).ok().flatten();

        for insert_field in &insert_block.fields {
            let mut value = self.evaluate_expression(&temp_doc, &insert_field.value)?;

            // Convert value to match schema type if needed
            if let Some(ref schema) = schema {
                if let Some(field_type) = schema.get_field_type(&insert_field.name) {
                    value = self.convert_to_schema_type(value, field_type, collection)?;
                }
            }

            fields.insert(insert_field.name.clone(), value);
        }

        if let Some(ref schema) = schema {
            self.apply_defaults(schema, &mut fields)?;
            self.coerce_shapes(schema, &mut fields)?;
        }

        // Create new document
        let document = Self::document_for_insert(collection, fields)?;
        self.ensure_new_identity(&document, &mut HashSet::new())?;

        // Validate against schema if it exists
        if let Some(schema) = schema {
            schema.validate_document(&document.fields)?;
            self.validate_document_constraints(&schema, &document, None)?;
        }

        // Store the document
        self.store.put_document(&document)?;

        // Return the created document
        Ok(vec![document])
    }

    /// Declare a collection's schema, or change it.
    ///
    /// Redeclaring a schema is how it is altered. Changes that cannot
    /// invalidate existing documents are applied: adding an optional field,
    /// adding a field with a default (existing documents receive it), making
    /// a field optional, widening `Integer` to `Float`, renaming with
    /// `new: Type from old`, and dropping with `old: removed`. Any other
    /// change is refused with the reason, and nothing is written.
    pub fn define_schema(
        &self,
        definition: &crate::parser::SchemaDefinition,
        schema: Schema,
    ) -> OQLResult<()> {
        let refuse = |reason: String| OQLError::SchemaValidation {
            message: format!("cannot change schema '{}': {reason}", schema.name),
        };
        let existing = self.store.get_schema(&schema.name)?;
        let mut rewritten = Vec::new();
        // Declared again exactly as it stands, as an application does each
        // time it starts, a schema is not written again.
        let unchanged = existing.as_ref() == Some(&schema);

        if let Some(old) = existing.filter(|old| old != &schema) {
            let rows = self.store.scan_documents(&schema.name)?;
            let renames: HashMap<&str, &str> = definition
                .fields
                .iter()
                .filter_map(|field| Some((field.renamed_from.as_deref()?, field.name.as_str())))
                .collect();
            let removed: HashSet<&str> = definition
                .fields
                .iter()
                .filter(|field| field.removed)
                .map(|field| field.name.as_str())
                .collect();

            for name in old.fields.keys() {
                if schema.fields.contains_key(name)
                    || renames.contains_key(name.as_str())
                    || removed.contains(name.as_str())
                {
                    continue;
                }
                let holders = rows
                    .iter()
                    .filter(|row| row.fields.get(name).is_some_and(|value| !value.is_null()))
                    .count();
                if holders > 0 {
                    return Err(refuse(format!(
                        "field '{name}' is no longer declared but {holders} document(s) have a \
                         value for it. Keep the field, rename it with 'new_name: Type from \
                         {name}', or drop it with '{name}: removed'"
                    )));
                }
            }
            for (name, new_type) in &schema.fields {
                let source = renames
                    .iter()
                    .find(|(_, renamed)| **renamed == name.as_str())
                    .map(|(original, _)| *original);
                let Some(old_type) = old.fields.get(source.unwrap_or(name.as_str())) else {
                    let has_default = schema.constraints.iter().any(|constraint| {
                        matches!(constraint, SchemaConstraint::Default { field, .. } if field == name)
                    });
                    if !new_type.is_optional() && !has_default && !rows.is_empty() {
                        return Err(refuse(format!(
                            "new field '{name}' is required, and existing documents have no \
                             value for it. Give it a default ('{name}: Type = value') or make \
                             it optional"
                        )));
                    }
                    continue;
                };
                if !Self::type_change_is_safe(old_type, new_type) && !rows.is_empty() {
                    return Err(refuse(format!(
                        "field '{name}' cannot change from {} to {}",
                        Self::describe_type(old_type),
                        Self::describe_type(new_type)
                    )));
                }
            }

            for mut row in rows {
                let before = row.fields.clone();
                for (original, renamed) in &renames {
                    if let Some(value) = row.fields.remove(*original) {
                        row.fields.insert(renamed.to_string(), value);
                    }
                }
                row.fields
                    .retain(|name, _| schema.fields.contains_key(name));
                self.apply_defaults(&schema, &mut row.fields)?;
                for (name, field_type) in &schema.fields {
                    if let Some(value) = row.fields.get(name).cloned() {
                        let widened = match (value, Self::scalar_field_type(field_type)) {
                            (Value::Integer(integer), FieldType::Float) => {
                                Value::Float(integer as f64)
                            }
                            (value, _) => value,
                        };
                        row.fields.insert(name.clone(), widened);
                    }
                }
                schema
                    .validate_document(&row.fields)
                    .map_err(|error| refuse(format!("document '{}' would not fit: {error}", row.id)))?;
                self.check_expressions(&schema, &row)
                    .map_err(|error| refuse(error.to_string()))?;
                if row.fields != before {
                    rewritten.push(row);
                }
            }
        }

        let (scalar_indexes, vector_indexes) =
            crate::parser::schema_definition_indexes(definition, &schema)?;
        if !unchanged {
            self.store.put_schema(&schema)?;
        }
        if !rewritten.is_empty() {
            self.store.put_documents(&rewritten)?;
        }

        // Indexes declared in the block are the collection's indexes. One
        // that an earlier declaration created and this one omits is dropped.
        let declared: HashSet<&str> = scalar_indexes
            .iter()
            .map(|index| index.name.as_str())
            .collect();
        for index in self.store.list_scalar_indexes(Some(&schema.name))? {
            let ours = index.name.starts_with(&format!("{}_by_", schema.name))
                || index.name.starts_with(&format!("{}_unique_", schema.name));
            if ours && !declared.contains(index.name.as_str()) {
                self.store.delete_scalar_index(&schema.name, &index.name)?;
            }
        }
        for index in scalar_indexes {
            self.store.upsert_scalar_index(index)?;
        }
        for index in vector_indexes {
            self.store.upsert_vector_index(index)?;
        }
        Ok(())
    }

    /// Remove a collection: its documents, its indexes and its schema. A
    /// collection that others still refer to is not dropped.
    pub fn drop_collection(&self, name: &str) -> OQLResult<usize> {
        for other in self.store.list_schemas()? {
            if other == name {
                continue;
            }
            let Some(schema) = self.store.get_schema(&other)? else {
                continue;
            };
            if let Some((field, _)) = schema
                .get_reference_fields()
                .into_iter()
                .find(|(_, reference)| reference.target_schema == name)
            {
                return Err(OQLError::SchemaValidation {
                    message: format!(
                        "cannot drop '{name}': '{other}.{field}' refers to it. Drop '{other}' \
                         first, or remove that field"
                    ),
                });
            }
        }
        let documents = self.store.scan_documents(name)?;
        if documents.is_empty() && self.store.get_schema(name)?.is_none() {
            return Err(OQLError::SchemaValidation {
                message: format!("cannot drop '{name}': there is no such collection"),
            });
        }
        for document in &documents {
            self.store.delete_document(name, &document.id)?;
        }
        for index in self.store.list_scalar_indexes(Some(name))? {
            self.store.delete_scalar_index(name, &index.name)?;
        }
        self.store.delete_schema(name)?;
        Ok(documents.len())
    }

    fn scalar_field_type(field_type: &FieldType) -> &FieldType {
        match field_type {
            FieldType::Optional(inner) => Self::scalar_field_type(inner),
            other => other,
        }
    }

    /// Whether every value valid under `old` is valid, or can be made valid
    /// without loss, under `new`.
    fn type_change_is_safe(old: &FieldType, new: &FieldType) -> bool {
        match (old, new) {
            // Required may become optional, never the reverse.
            (FieldType::Optional(old), FieldType::Optional(new)) => {
                Self::type_change_is_safe(old, new)
            }
            (FieldType::Optional(_), _) => false,
            (old, FieldType::Optional(new)) => Self::type_change_is_safe(old, new),
            (FieldType::Integer, FieldType::Float) => true,
            (FieldType::List(old), FieldType::List(new)) => Self::type_change_is_safe(old, new),
            // Rules attached to a reference may change; its target may not.
            (FieldType::Reference(old), FieldType::Reference(new)) => {
                old.target_schema == new.target_schema
            }
            (old, new) => old == new,
        }
    }

    fn describe_type(field_type: &FieldType) -> String {
        match field_type {
            FieldType::Optional(inner) => format!("Optional({})", Self::describe_type(inner)),
            FieldType::List(inner) => format!("List({})", Self::describe_type(inner)),
            FieldType::Reference(reference) => format!("Ref({})", reference.target_schema),
            FieldType::Vector { dim } => format!("Vector({dim})"),
            other => other.type_name().to_string(),
        }
    }

    /// Evaluate a schema's `check(..)` declarations for one document.
    fn check_expressions(&self, schema: &Schema, document: &Document) -> OQLResult<()> {
        let checks = Schema::new_with_constraints(
            schema.name.clone(),
            HashMap::new(),
            schema
                .constraints
                .iter()
                .filter(|constraint| matches!(constraint, SchemaConstraint::CheckExpression { .. }))
                .cloned()
                .collect(),
        );
        self.validate_document_constraints(&checks, document, None)
    }

    /// Fill in declared defaults for fields an insert left out. A default
    /// is an expression, evaluated against the fields written so far, so it
    /// may be computed: `created: DateTime = now()`.
    fn apply_defaults(&self, schema: &Schema, fields: &mut crate::document::Fields) -> OQLResult<()> {
        for constraint in &schema.constraints {
            let SchemaConstraint::Default { field, expression } = constraint else {
                continue;
            };
            if fields.contains_key(field) {
                continue;
            }
            let parsed = crate::parser::parse_stored_expression(expression).map_err(|error| {
                OQLError::SchemaValidation {
                    message: format!(
                        "default of '{}.{field}' is not valid: {error}",
                        schema.name
                    ),
                }
            })?;
            let scope = Document::with_id(String::new(), schema.name.clone(), fields.clone());
            let mut value = self.evaluate_expression(&scope, &parsed)?;
            if let Some(field_type) = schema.get_field_type(field) {
                value = self.convert_to_schema_type(value, field_type, &schema.name)?;
            }
            fields.insert(field.clone(), value);
        }
        Ok(())
    }

    /// Bring the values inside declared embedded objects to their declared
    /// types, exactly as top-level fields are: timestamp text becomes a
    /// timestamp and an id becomes a reference.
    fn coerce_shapes(&self, schema: &Schema, fields: &mut crate::document::Fields) -> OQLResult<()> {
        for constraint in &schema.constraints {
            let SchemaConstraint::Shape { path, .. } = constraint else {
                continue;
            };
            if path.contains('.') {
                continue;
            }
            if let Some(value) = fields.get_mut(path.trim_end_matches("[]")) {
                self.coerce_shaped_value(schema, path, value)?;
            }
        }
        Ok(())
    }

    fn coerce_shaped_value(&self, schema: &Schema, path: &str, value: &mut Value) -> OQLResult<()> {
        let Some(shape) = schema.shape(path) else {
            return Ok(());
        };
        let objects: Vec<&mut crate::document::Fields> = match value {
            Value::Object(object) => vec![object],
            Value::List(items) => items
                .iter_mut()
                .filter_map(|item| match item {
                    Value::Object(object) => Some(object),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let base = path.trim_end_matches("[]");
        for object in objects {
            for (name, field_type) in shape {
                let Some(nested) = object.get_mut(name) else {
                    continue;
                };
                *nested = self.convert_to_schema_type(nested.clone(), field_type, &schema.name)?;
                self.coerce_shaped_value(schema, &format!("{base}.{name}"), nested)?;
                self.coerce_shaped_value(schema, &format!("{base}.{name}[]"), nested)?;
            }
        }
        Ok(())
    }

    /// Build the document for an insert.
    ///
    /// The `id` a user writes is the document's identity: it is the key the
    /// collection stores the document under and the target that references
    /// resolve to. A document inserted without an `id` is given one.
    fn document_for_insert(
        collection: &str,
        fields: crate::document::Fields,
    ) -> OQLResult<Document> {
        let id = match fields.get("id") {
            None | Some(Value::Null) => {
                return Ok(Document::new(collection.to_string(), fields));
            }
            Some(Value::String(id)) if !id.is_empty() => id.clone(),
            Some(Value::Integer(id)) => id.to_string().into(),
            Some(other) => {
                return Err(OQLError::SchemaValidation {
                    message: format!(
                        "'{collection}' id must be a non-empty String or an Integer, found {}",
                        other.type_name()
                    ),
                });
            }
        };
        Ok(Document::with_id(id.to_string(), collection.to_string(), fields))
    }

    /// Reject an insert whose id is already taken, in the collection or
    /// earlier in the same batch. Replacing a document is `upsert`'s job.
    fn ensure_new_identity(
        &self,
        document: &Document,
        batch_ids: &mut HashSet<String>,
    ) -> OQLResult<()> {
        if !document.fields.contains_key("id") {
            return Ok(());
        }
        if !batch_ids.insert(document.id.clone())
            || self
                .store
                .document_exists(&document.schema, &document.id)?
        {
            return Err(OQLError::SchemaValidation {
                message: format!(
                    "a '{}' document with id '{}' already exists; use upsert to replace it",
                    document.schema, document.id
                ),
            });
        }
        Ok(())
    }

    /// Apply INSERT MANY operation (batch insert)
    fn apply_insert_many_operation(
        &self,
        collection: &str,
        insert_blocks: &[InsertBlock],
    ) -> OQLResult<Vec<Document>> {
        // Create a temporary empty document for expression evaluation context
        let temp_doc = Document::new(collection.to_string(), crate::document::Fields::default());
        self.insert_rows(
            collection,
            insert_blocks.len(),
            insert_blocks.iter().map(|block| {
                block.fields.iter().map(|field| {
                    Ok((
                        field.name.clone(),
                        self.evaluate_expression(&temp_doc, &field.value)?,
                    ))
                })
            }),
        )
    }

    /// `archive.insert(orders.where { .. })`: insert the rows of a query.
    /// Each row goes in with the fields it has and under the id it has, and
    /// is typed and checked against this collection's schema like any other
    /// insert. One durable write for all of them.
    fn apply_insert_from(&self, collection: &str, rows: &Expression) -> OQLResult<Vec<Document>> {
        let scope = Document::new(collection.to_string(), crate::document::Fields::default());
        let rows = self.rows_of_expression(&scope, rows)?;
        self.insert_rows(
            collection,
            rows.len(),
            rows.iter().map(|row| {
                let id = (!row.fields.contains_key("id") && !row.id.is_empty())
                    .then(|| Ok(("id".to_string(), Value::String(row.id.clone().into()))));
                id.into_iter()
                    .chain(row.fields.iter().map(|(name, value)| Ok((name.clone(), value.clone()))))
            }),
        )
    }

    /// Insert documents given as field values rather than as OQL text.
    ///
    /// This is `collection.insert [ .. ]` without the parse: the same type
    /// conversion, defaults, validation and constraints, and one durable
    /// write for the whole batch. A reference is given as the id it points
    /// at and a timestamp may be given as text, as in OQL. It is the way to
    /// load data in bulk.
    pub fn insert_documents(
        &self,
        collection: &str,
        rows: Vec<crate::document::Fields>,
    ) -> OQLResult<Vec<Document>> {
        let mut inserted = Vec::new();
        self.store.run_atomically(&mut || {
            let _statement = StatementGuard::enter();
            inserted = self.insert_rows(
                collection,
                rows.len(),
                rows.iter().map(|row| {
                    row.iter()
                        .map(|(name, value)| Ok((name.clone(), value.clone())))
                }),
            )?;
            Ok(())
        })?;
        Ok(inserted)
    }

    /// The one implementation of a batch insert. Each row yields its fields
    /// in turn, so a value is computed, typed and checked before the next
    /// one is looked at.
    fn insert_rows<Row>(
        &self,
        collection: &str,
        expected: usize,
        rows: impl Iterator<Item = Row>,
    ) -> OQLResult<Vec<Document>>
    where
        Row: Iterator<Item = OQLResult<(String, Value)>>,
    {
        let mut documents = Vec::with_capacity(expected);
        let mut batch_ids = HashSet::new();
        // How many of `documents` are already written.
        let mut stored = 0;

        // Get schema once for all documents
        let schema = self.store.get_schema(collection).ok().flatten();

        // The names of the last row laid out, and the row in hand.
        let mut layout = None;
        let mut pairs = Vec::new();

        for row in rows {
            for field in row {
                let (name, mut value) = field?;
                Self::refuse_written_system_time(&name)?;

                // Convert value to match schema type if needed
                if let Some(ref schema) = schema {
                    if let Some(field_type) = schema.get_field_type(&name) {
                        // A row may refer to an earlier row of its own
                        // batch, as the rows of a tree do. A reference is
                        // resolved against what is stored, so the earlier
                        // rows are written first; the statement still
                        // commits as a whole.
                        if !documents.is_empty()
                            && Self::refers_into(&value, field_type, collection, &batch_ids)
                        {
                            self.validate_insert_batch_constraints(schema, &documents[stored..])?;
                            self.store.put_documents(&documents[stored..])?;
                            stored = documents.len();
                        }
                        value = self.convert_to_schema_type(value, field_type, collection)?;
                    }
                }

                pairs.push((name, value));
            }
            let mut fields = crate::document::Fields::laid_out_as(&mut pairs, &mut layout);

            if let Some(ref schema) = schema {
                self.apply_defaults(schema, &mut fields)?;
                self.coerce_shapes(schema, &mut fields)?;
            }

            // Create new document
            let document = Self::document_for_insert(collection, fields)?;
            self.ensure_new_identity(&document, &mut batch_ids)?;

            // Validate against schema if it exists
            if let Some(ref schema) = schema {
                schema.validate_document(&document.fields)?;
            }

            documents.push(document);
        }

        if let Some(ref schema) = schema {
            self.validate_insert_batch_constraints(schema, &documents[stored..])?;
        }

        // RustStore commits this as one WAL frame and one sync. Compatibility
        // stores retain the DocumentStore default while they migrate.
        self.store.put_documents(&documents[stored..])?;

        // Return all created documents
        Ok(documents)
    }

    /// Whether a value being written holds a reference to one of `ids` in
    /// `collection`: a row of the batch that is being inserted.
    fn refers_into(
        value: &Value,
        field_type: &crate::schema::FieldType,
        collection: &str,
        ids: &HashSet<String>,
    ) -> bool {
        use crate::schema::FieldType;
        match (value, field_type) {
            (_, FieldType::Optional(inner)) => Self::refers_into(value, inner, collection, ids),
            (Value::String(id), FieldType::Reference(reference)) => {
                reference.target_schema == collection && ids.contains(id.as_str())
            }
            (Value::List(items), FieldType::List(inner)) => items
                .iter()
                .any(|item| Self::refers_into(item, inner, collection, ids)),
            _ => false,
        }
    }

    fn apply_upsert_operation(
        &self,
        documents: Vec<Document>,
        collection: &str,
        upsert: &UpsertBlock,
    ) -> OQLResult<Vec<Document>> {
        let insert = InsertBlock {
            fields: upsert.fields.clone(),
        };
        let schema = self.store.get_schema(collection).ok().flatten();
        let temp_doc = Document::new(collection.to_string(), crate::document::Fields::default());
        let mut values = HashMap::with_capacity(upsert.fields.len());
        for field in &upsert.fields {
            Self::refuse_written_system_time(&field.name)?;
            let mut value = self.evaluate_expression(&temp_doc, &field.value)?;
            if let Some(field_type) = schema
                .as_ref()
                .and_then(|schema| schema.get_field_type(&field.name))
            {
                value = self.convert_to_schema_type(value, field_type, collection)?;
            }
            values.insert(field.name.clone(), value);
        }
        let key_value = values.get(&upsert.key).ok_or_else(|| OQLError::Generic {
            message: format!("Upsert document is missing key '{}'", upsert.key),
        })?;
        let mut matches = documents.into_iter().filter(|document| {
            let existing = document
                .get_field(&upsert.key)
                .cloned()
                .or_else(|| (upsert.key == "id").then_some(Value::String(document.id.clone().into())));
            existing.is_some_and(|existing| self.values_equal(&existing, key_value))
        });
        let matched = matches.next();
        if matches.next().is_some() {
            return Err(OQLError::SchemaValidation {
                message: format!(
                    "Upsert key '{}={}' matched more than one '{}' document",
                    upsert.key,
                    key_value.to_string_repr(),
                    collection
                ),
            });
        }

        let Some(mut document) = matched else {
            return self.apply_insert_operation(collection, &insert);
        };
        for (name, value) in values {
            document.set_field(name, value);
        }
        if let Some(schema) = schema {
            self.coerce_shapes(&schema, &mut document.fields)?;
            schema.validate_document(&document.fields)?;
            self.validate_document_constraints(&schema, &document, Some(&document.id))?;
        }
        self.store.put_documents(std::slice::from_ref(&document))?;
        Ok(vec![document])
    }

    fn validate_insert_batch_constraints(
        &self,
        schema: &Schema,
        documents: &[Document],
    ) -> OQLResult<()> {
        for document in documents {
            self.validate_document_constraints(schema, document, None)?;
        }
        for constraint in &schema.constraints {
            let SchemaConstraint::Unique { fields, name } = constraint else {
                continue;
            };
            let violated = || OQLError::SchemaValidation {
                message: format!(
                    "Unique constraint '{}' violated within insert batch on schema '{}' fields {:?}",
                    name.clone().unwrap_or_else(|| "unnamed_unique".to_string()),
                    schema.name,
                    fields
                ),
            };
            // Text, whole numbers, booleans and instants are equal exactly
            // when their encodings are, so one pass finds a repeat. A key
            // holding anything else is compared with every other key.
            let keys: Vec<Vec<Option<Value>>> = documents
                .iter()
                .map(|document| {
                    fields
                        .iter()
                        .map(|field| self.extract_field_path_value(&document.fields, field))
                        .collect()
                })
                .collect();
            let plain = keys.iter().flatten().all(|value| {
                matches!(
                    value,
                    None | Some(
                        Value::Null
                            | Value::String(_)
                            | Value::Integer(_)
                            | Value::Boolean(_)
                            | Value::DateTime(_)
                    )
                )
            });
            if plain {
                let mut seen = HashSet::with_capacity(keys.len());
                for key in &keys {
                    let encoded = bincode::serialize(key).map_err(|error| OQLError::Generic {
                        message: format!("Failed to encode unique key: {}", error),
                    })?;
                    if !seen.insert(encoded) {
                        return Err(violated());
                    }
                }
            } else {
                for left_index in 0..keys.len() {
                    for right_index in left_index + 1..keys.len() {
                        if keys[left_index] == keys[right_index] {
                            return Err(violated());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Convert a value to match the expected schema type
    fn convert_to_schema_type(
        &self,
        value: Value,
        field_type: &crate::schema::FieldType,
        _current_collection: &str,
    ) -> OQLResult<Value> {
        use crate::schema::FieldType;

        match (value, field_type) {
            // A reference may be given as the row it is to: the row itself,
            // or a query that gives exactly one.
            (Value::Object(row), FieldType::Reference(_)) if matches!(row.get("id"), Some(Value::String(_))) => {
                let id = row.get("id").cloned().unwrap_or(Value::Null);
                self.convert_to_schema_type(id, field_type, _current_collection)
            }
            (Value::List(mut rows), FieldType::Reference(ref_type)) => match rows.len() {
                1 => self.convert_to_schema_type(rows.remove(0), field_type, _current_collection),
                0 if !ref_type.required => Ok(Value::Null),
                found => Err(OQLError::ReferenceError {
                    message: format!(
                        "a reference to '{}' is to one row, and the query given for it has {found}. \
                         Narrow it, or take first()",
                        ref_type.target_schema
                    ),
                }),
            },
            // If we have a string but schema expects a reference, convert it
            (Value::String(ref_id), FieldType::Reference(ref_type)) => {
                let target_schema = &ref_type.target_schema;

                // A document is stored under its id, so the target is one
                // lookup away.
                if self.store.document_exists(target_schema, &ref_id.to_string())? {
                    if let Some(objref) = self.store.get_global_objref(target_schema, &ref_id.to_string())? {
                        return Ok(Value::GlobalReference(objref));
                    }
                    if let Some(objref) = self.store.get_objref(target_schema, &ref_id.to_string())? {
                        return Ok(Value::Reference(objref));
                    }
                }

                // Document not found - return error or null based on whether reference is required
                if ref_type.required {
                    Err(OQLError::ReferenceError {
                        message: format!(
                            "Referenced document not found: {} in {}",
                            ref_id, target_schema
                        ),
                    })
                } else {
                    Ok(Value::Null)
                }
            }
            // A whole number is a float when a float is what the field
            // holds, as long as the float can hold it exactly. JSON, and so
            // every client that speaks it, writes 40.0 as 40.
            (Value::Integer(integer), FieldType::Float)
                if (integer as f64) as i64 == integer
                    && integer.unsigned_abs() <= 9_007_199_254_740_992 =>
            {
                Ok(Value::Float(integer as f64))
            }
            // A timestamp may be written as text: RFC 3339, or a bare date
            // meaning midnight UTC.
            (Value::String(text), FieldType::DateTime) => {
                crate::value_semantics::parse_timestamp(&text)
                    .map(Value::DateTime)
                    .ok_or_else(|| OQLError::TypeError {
                        expected:
                            "a timestamp such as \"2026-01-05T10:00:00Z\" or \"2026-01-05\""
                                .to_string(),
                        actual: format!("\"{text}\""),
                    })
            }
            (Value::List(items), FieldType::List(inner_type)) => Ok(Value::List(
                items
                    .into_iter()
                    .map(|item| self.convert_to_schema_type(item, inner_type, _current_collection))
                    .collect::<OQLResult<_>>()?,
            )),
            // A vector is written as a list of numbers and kept packed. A
            // list that is not one is left for validation to refuse, with
            // the name of the field.
            (value @ Value::List(_), FieldType::Vector { dim }) => {
                Ok(match value.as_vector() {
                    Some(numbers)
                        if numbers.len() == *dim as usize
                            && numbers.iter().all(|number| number.is_finite()) =>
                    {
                        Value::Vector(numbers.into_owned())
                    }
                    _ => value,
                })
            }
            // Handle optional types
            (v, FieldType::Optional(inner_type)) => {
                if v.is_null() {
                    Ok(Value::Null)
                } else {
                    self.convert_to_schema_type(v, inner_type, _current_collection)
                }
            }
            // Pass through if types already match or no conversion needed
            (v, _) => Ok(v),
        }
    }

    /// Apply UPDATE operation to documents
    fn apply_update_operation(
        &self,
        documents: Vec<Document>,
        update_block: &UpdateBlock,
    ) -> OQLResult<Vec<Document>> {
        let updated_documents = self.materialize_updated_documents(documents, update_block)?;
        // Materialize and validate the whole update set before publishing any
        // document. RustStore persists the batch in one WAL frame.
        self.store.put_documents(&updated_documents)?;
        Ok(updated_documents)
    }

    pub fn materialize_updated_documents(
        &self,
        documents: Vec<Document>,
        update_block: &UpdateBlock,
    ) -> OQLResult<Vec<Document>> {
        let mut updated_documents = Vec::with_capacity(documents.len());
        for document in documents {
            updated_documents.push(self.materialize_updated_document(document, update_block)?);
        }
        Ok(updated_documents)
    }

    fn materialize_updated_document(
        &self,
        mut document: Document,
        update_block: &UpdateBlock,
    ) -> OQLResult<Document> {
        let schema = self.schema_of(&document.schema).ok().flatten();

        for update_field in &update_block.fields {
            Self::refuse_written_system_time(&update_field.name)?;
            let path: Vec<&str> = update_field.name.split('.').collect();
            // `-email`: the field is taken off the row.
            if matches!(&update_field.value, Expression::Identifier(marker) if marker == crate::parser::REMOVED_FIELD)
            {
                if update_field.name == "id" {
                    return Err(OQLError::SchemaValidation {
                        message: "a row cannot be without its id".to_string(),
                    });
                }
                Self::take_off(&mut document.fields, &path);
                continue;
            }
            let mut new_value = self.evaluate_expression(&document, &update_field.value)?;
            if path.len() == 1 {
                if update_field.name == "id"
                    && !self.values_equal(&new_value, &Value::String(document.id.clone().into()))
                {
                    return Err(OQLError::SchemaValidation {
                        message: format!(
                            "cannot change the id of '{}' document '{}': an id is a document's \
                             identity",
                            document.schema, document.id
                        ),
                    });
                }
                if let Some(ref schema) = schema {
                    if let Some(field_type) = schema.get_field_type(&update_field.name) {
                        new_value =
                            self.convert_to_schema_type(new_value, field_type, &document.schema)?;
                    }
                }
                document.set_field(update_field.name.clone(), new_value);
            } else {
                let root = path[0];
                let root_may_be_created = schema
                    .as_ref()
                    .and_then(|schema| schema.get_field_type(root))
                    .is_some_and(Self::field_type_is_object);
                Self::set_nested_update_value(
                    &mut document.fields,
                    &path,
                    new_value,
                    root_may_be_created,
                    &update_field.name,
                )?;
            }
        }

        if let Some(schema) = schema {
            self.coerce_shapes(&schema, &mut document.fields)?;
            schema.validate_document(&document.fields)?;
            self.validate_document_constraints(&schema, &document, Some(&document.id))?;
        }

        Ok(document)
    }

    /// Take the field at `path` off, if it is there.
    fn take_off(fields: &mut crate::document::Fields, path: &[&str]) {
        match path {
            [] => {}
            [name] => {
                fields.remove(name);
            }
            [name, rest @ ..] => {
                if let Some(Value::Object(inner)) = fields.get_mut(name) {
                    Self::take_off(inner, rest);
                }
            }
        }
    }

    fn field_type_is_object(field_type: &crate::schema::FieldType) -> bool {
        match field_type {
            crate::schema::FieldType::Object => true,
            crate::schema::FieldType::Optional(inner) => Self::field_type_is_object(inner),
            _ => false,
        }
    }

    fn set_nested_update_value(
        object: &mut crate::document::Fields,
        path: &[&str],
        value: Value,
        allow_missing_here: bool,
        full_path: &str,
    ) -> OQLResult<()> {
        let Some((head, tail)) = path.split_first() else {
            return Err(OQLError::Generic {
                message: "Update path cannot be empty".to_string(),
            });
        };
        if tail.is_empty() {
            object.insert((*head).to_string(), value);
            return Ok(());
        }

        if !object.contains_key(*head) {
            if !allow_missing_here {
                return Err(OQLError::SchemaValidation {
                    message: format!(
                        "Cannot update '{}': missing intermediate object '{}'",
                        full_path, head
                    ),
                });
            }
            object.insert((*head).to_string(), Value::Object(crate::document::Fields::default()));
        }

        match object.get_mut(*head) {
            Some(Value::Object(nested)) => {
                Self::set_nested_update_value(nested, tail, value, true, full_path)
            }
            Some(Value::Reference(_)) | Some(Value::GlobalReference(_)) => {
                Err(OQLError::SchemaValidation {
                    message: format!(
                        "Cannot update '{}': writes cannot traverse reference '{}'",
                        full_path, head
                    ),
                })
            }
            Some(other) => Err(OQLError::SchemaValidation {
                message: format!(
                    "Cannot update '{}': '{}' is {}, not an object",
                    full_path,
                    head,
                    other.type_name()
                ),
            }),
            None => unreachable!("missing nested update entry was handled above"),
        }
    }

    fn validate_document_constraints(
        &self,
        schema: &Schema,
        document: &Document,
        current_document_id: Option<&String>,
    ) -> OQLResult<()> {
        if schema.constraints.is_empty() {
            return Ok(());
        }

        for constraint in &schema.constraints {
            match constraint {
                SchemaConstraint::CheckExpression { expression } => {
                    // The same text always parses to the same condition, so
                    // it is parsed once, not once per document checked.
                    let known = CHECK_CONDITIONS
                        .with(|conditions| conditions.borrow().get(expression).cloned());
                    let condition = match known {
                        Some(condition) => condition,
                        None => {
                            let condition = Arc::new(
                                crate::parser::parse_check_condition(expression).map_err(
                                    |error| OQLError::SchemaValidation {
                                        message: format!(
                                            "check({expression}) on '{}' is not valid: {error}",
                                            schema.name
                                        ),
                                    },
                                )?,
                            );
                            CHECK_CONDITIONS.with(|conditions| {
                                conditions
                                    .borrow_mut()
                                    .insert(expression.clone(), condition.clone())
                            });
                            condition
                        }
                    };
                    if !self.evaluate_condition(document, &condition)? {
                        return Err(OQLError::SchemaValidation {
                            message: format!(
                                "'{}' document '{}' fails check({expression})",
                                schema.name, document.id
                            ),
                        });
                    }
                }
                // Applied when a document is built, not checked afterwards.
                SchemaConstraint::Default { .. }
                | SchemaConstraint::Shape { .. }
                | SchemaConstraint::ReverseName { .. } => {}
                SchemaConstraint::Unique { fields, name } => {
                    // A unique index over the same fields already enforces
                    // this inside the storage engine, without a scan.
                    if self
                        .store
                        .list_scalar_indexes(Some(&schema.name))?
                        .iter()
                        .any(|index| index.unique && &index.fields == fields)
                    {
                        continue;
                    }
                    let docs = self.store.scan_documents(&schema.name)?;
                    for existing in docs {
                        if let Some(current_id) = current_document_id {
                            if &existing.id == current_id {
                                continue;
                            }
                        }
                        let mut same = true;
                        for field in fields {
                            let left = self.extract_field_path_value(&document.fields, field);
                            let right = self.extract_field_path_value(&existing.fields, field);
                            if left != right {
                                same = false;
                                break;
                            }
                        }
                        if same {
                            return Err(OQLError::SchemaValidation {
                                message: format!(
                                    "Unique constraint '{}' violated on schema '{}' fields {:?}",
                                    name.clone().unwrap_or_else(|| "unnamed_unique".to_string()),
                                    schema.name,
                                    fields
                                ),
                            });
                        }
                    }
                }
                SchemaConstraint::Check {
                    field,
                    op,
                    value,
                    name,
                } => {
                    let observed = self.extract_field_path_value(&document.fields, field);
                    let Some(observed) = observed else {
                        return Err(OQLError::SchemaValidation {
                            message: format!(
                                "Check constraint '{}' failed: field '{}' missing",
                                name.clone().unwrap_or_else(|| "unnamed_check".to_string()),
                                field
                            ),
                        });
                    };
                    if !self.check_constraint_holds(&observed, op, value) {
                        return Err(OQLError::SchemaValidation {
                            message: format!(
                                "Check constraint '{}' failed for field '{}'",
                                name.clone().unwrap_or_else(|| "unnamed_check".to_string()),
                                field
                            ),
                        });
                    }
                }
                SchemaConstraint::RefIntegrity {
                    field,
                    target_schema,
                    target_field,
                    required,
                    name,
                } => {
                    let observed = self.extract_field_path_value(&document.fields, field);
                    let Some(observed) = observed else {
                        if *required {
                            return Err(OQLError::ReferenceError {
                                message: format!(
                                    "Ref constraint '{}' failed: field '{}' missing",
                                    name.clone().unwrap_or_else(|| "unnamed_ref".to_string()),
                                    field
                                ),
                            });
                        }
                        continue;
                    };

                    if observed.is_null() {
                        if *required {
                            return Err(OQLError::ReferenceError {
                                message: format!(
                                    "Ref constraint '{}' failed: '{}' is null",
                                    name.clone().unwrap_or_else(|| "unnamed_ref".to_string()),
                                    field
                                ),
                            });
                        }
                        continue;
                    }

                    let target_docs = self.store.scan_documents(target_schema)?;
                    let target_key = target_field.clone().unwrap_or_else(|| "id".to_string());
                    let exists = target_docs.iter().any(|target| {
                        if target_key == "id" {
                            return self.reference_matches_document(&observed, target);
                        }
                        target
                            .fields
                            .get(&target_key)
                            .map(|v| *v == observed)
                            .unwrap_or(false)
                    });
                    if !exists {
                        return Err(OQLError::ReferenceError {
                            message: format!(
                                "Ref constraint '{}' failed: '{}' does not match target {}.{}",
                                name.clone().unwrap_or_else(|| "unnamed_ref".to_string()),
                                field,
                                target_schema,
                                target_key
                            ),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn extract_field_path_value(
        &self,
        fields: &crate::document::Fields,
        path: &str,
    ) -> Option<Value> {
        let mut parts = path.split('.');
        let first = parts.next()?;
        let mut current = fields.get(first)?.clone();
        for part in parts {
            match current {
                Value::Object(map) => {
                    current = map.get(part)?.clone();
                }
                _ => return None,
            }
        }
        Some(current)
    }

    fn check_constraint_holds(
        &self,
        observed: &Value,
        op: &CheckOperator,
        expected: &Value,
    ) -> bool {
        match op {
            CheckOperator::Eq => observed == expected,
            CheckOperator::Ne => observed != expected,
            CheckOperator::Gt => self
                .compare_numeric(observed, expected)
                .map(|o| o > 0.0)
                .unwrap_or(false),
            CheckOperator::Gte => self
                .compare_numeric(observed, expected)
                .map(|o| o >= 0.0)
                .unwrap_or(false),
            CheckOperator::Lt => self
                .compare_numeric(observed, expected)
                .map(|o| o < 0.0)
                .unwrap_or(false),
            CheckOperator::Lte => self
                .compare_numeric(observed, expected)
                .map(|o| o <= 0.0)
                .unwrap_or(false),
        }
    }

    fn compare_numeric(&self, left: &Value, right: &Value) -> Option<f64> {
        fn as_f64(v: &Value) -> Option<f64> {
            match v {
                Value::Integer(i) => Some(*i as f64),
                Value::Float(f) => Some(*f),
                _ => None,
            }
        }
        Some(as_f64(left)? - as_f64(right)?)
    }

    fn reference_matches_document(&self, observed: &Value, target: &Document) -> bool {
        match observed {
            Value::String(id) => &target.id == id || target.fields.get("id") == Some(observed),
            Value::Reference(objref) => self
                .store
                .get_objref(&target.schema, &target.id)
                .ok()
                .flatten()
                .map(|v| v == *objref)
                .unwrap_or(false),
            Value::GlobalReference(objref) => self
                .store
                .get_global_objref(&target.schema, &target.id)
                .ok()
                .flatten()
                .map(|v| v == *objref)
                .unwrap_or(false),
            _ => false,
        }
    }

    /// Apply DELETE operation to documents
    fn apply_delete_operation(&self, documents: Vec<Document>) -> OQLResult<Vec<Document>> {
        // Decide everything before changing anything: a `restrict` anywhere
        // in the cascade must leave the database untouched.
        let mut plan = DeletePlan::default();
        for document in &documents {
            self.plan_delete(document, &mut plan)?;
        }

        if !plan.nullified.is_empty() {
            let survivors: Vec<Document> = plan
                .nullified
                .into_values()
                .filter(|document| {
                    !plan
                        .deleted
                        .contains(&(document.schema.to_string(), document.id.clone()))
                })
                .collect();
            self.store.put_documents(&survivors)?;
        }
        for document in &plan.cascaded {
            self.store.delete_document(&document.schema, &document.id)?;
        }

        let mut deleted_documents = Vec::new();
        for document in documents {
            if self.store.delete_document(&document.schema, &document.id)? {
                deleted_documents.push(document);
            }
        }
        Ok(deleted_documents)
    }

    /// Work out what deleting `document` entails for the documents that
    /// refer to it, following each reference's `on delete` rule.
    fn plan_delete(&self, document: &Document, plan: &mut DeletePlan) -> OQLResult<()> {
        if !plan
            .deleted
            .insert((document.schema.to_string(), document.id.clone()))
        {
            return Ok(());
        }
        for source in self.schema_names()?.iter().cloned() {
            let Some(source_schema) = self.schema_of(&source)? else {
                continue;
            };
            for (field, reference) in source_schema.get_reference_fields() {
                if reference.target_schema != document.schema {
                    continue;
                }
                let referring = self.store.scan_referencing_documents(
                    &document.schema,
                    &document.id,
                    Some(&source),
                    Some(field),
                )?;
                for referrer in referring {
                    let key = (referrer.schema.to_string(), referrer.id.clone());
                    if plan.deleted.contains(&key) {
                        continue;
                    }
                    match reference.on_delete {
                        crate::schema::CascadeBehavior::Restrict => {
                            return Err(OQLError::ReferenceError {
                                message: format!(
                                    "cannot delete '{}' document '{}': '{}' document '{}' refers \
                                     to it through '{}'. Delete or repoint that document first, \
                                     or declare the reference 'on delete cascade' or \
                                     'on delete nullify'",
                                    document.schema, document.id, source, referrer.id, field
                                ),
                            });
                        }
                        crate::schema::CascadeBehavior::Cascade => {
                            self.plan_delete(&referrer, plan)?;
                            plan.cascaded.push(referrer);
                        }
                        crate::schema::CascadeBehavior::SetNull => {
                            let entry = plan.nullified.entry(key).or_insert(referrer);
                            let cleared = match entry.fields.get(field) {
                                Some(Value::List(items)) => {
                                    let mut kept = Vec::new();
                                    for item in items {
                                        if self.reference_as_id(item)?
                                            != Value::String(document.id.clone().into())
                                        {
                                            kept.push(item.clone());
                                        }
                                    }
                                    Value::List(kept)
                                }
                                _ => Value::Null,
                            };
                            entry.fields.insert(field.clone(), cleared);
                        }
                        crate::schema::CascadeBehavior::NoAction => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Evaluate a function call expression
    fn evaluate_function_call(
        &self,
        document: &Document,
        name: &str,
        args: &[Expression],
    ) -> OQLResult<Value> {
        // A function's local name, worked out once for the call.
        if name == crate::parser::LOCAL_VALUE {
            return self.evaluate_local(document, args);
        }
        if document.schema == "group" {
            if let Some(input) = Self::aggregate_input(name, args)? {
                return self.execute_group_aggregation(document, name, &input);
            }
        } else if let Some((frame, partition)) = WindowFrame::partition_of(document) {
            // `sum(.hours)` after `partition_by`: over the row's partition,
            // worked out once for the partition.
            if let Some(input) = Self::aggregate_input(name, args)? {
                let key = (name.as_ptr() as usize, partition);
                if let Some(known) = frame.totals.borrow().get(&key).cloned() {
                    return Ok(known);
                }
                let total = self.aggregate_rows(&frame.rows_of(partition), name, &input)?;
                frame.totals.borrow_mut().insert(key, total.clone());
                return Ok(total);
            }
        }

        // Handle aggregation functions specially (they need document context)
        // But only if they have the right number of arguments for aggregation
        match name {
            "exists" | "is_null" | "is_missing" | "is_broken_ref" => {
                if args.len() != 1 {
                    return Err(OQLError::FunctionError {
                        message: format!("{} expects exactly one path argument", name),
                    });
                }
                let Expression::FieldAccess(path) = &args[0] else {
                    return Err(OQLError::FunctionError {
                        message: format!("{} expects a field path", name),
                    });
                };
                let state = self.resolve_path_state(document, &path.path)?;
                // `exists(.orders)` on a relationship asks whether there are
                // any related rows, the same question as `.orders.exists()`.
                if name == "exists" && matches!(state, PathState::Missing) {
                    let (rows, _) = self.path_source_rows(document, &path.path)?;
                    return Ok(Value::Boolean(!rows.is_empty()));
                }
                let result = match name {
                    "exists" => matches!(state, PathState::Present(_) | PathState::Null),
                    "is_null" => matches!(state, PathState::Null),
                    "is_missing" => matches!(state, PathState::Missing),
                    "is_broken_ref" => matches!(state, PathState::BrokenReference),
                    _ => unreachable!(),
                };
                Ok(Value::Boolean(result))
            }
            // A function the user defined under one of these names is theirs.
            name if WindowFrame::is_position_function(name)
                && self.functions.get_user_function(name).is_none() =>
            {
                self.evaluate_position_function(name, args)
            }
            // The library's statistics may be computed directly. This is an
            // arm of its own so that every other call's frame is as it was.
            "variance" | "stddev" | "variance_pop" | "stddev_pop" => {
                self.library_or_user_function(document, name, args)
            }
            // `avg(orders.total)`: an aggregate given a collection, or the
            // rows of a query, is over those rows.
            "count" | "sum" | "avg" | "min" | "max" | "median" | "product"
                if args.len() == 1 && self.rows_named_by(&args[0])?.is_some() =>
            {
                let query = self.rows_named_by(&args[0])?.expect("just seen");
                self.evaluate_expression(document, &Expression::QueryExpression { query: query.with(name) })
            }
            "median" | "percentile" | "product" => Err(OQLError::FunctionError {
                message: format!(
                    "{name}() has no collection here; use it in select or having, or call it \
                     on a collection as in .orders.{name}(..)"
                ),
            }),
            // `sum(.items.qty)`: over the values a path through a list gives.
            "sum" | "avg" | "min" | "max" if args.len() == 1 && self.gives_many(document, &args[0])? => {
                let Value::List(values) = self.evaluate_expression(document, &args[0])? else {
                    unreachable!("just seen to be a list");
                };
                Self::reduce_values(name, &values)
            }
            // An aggregate of one row's own value, as in
            // `where { .total > avg(.total) }`, is that value: it says
            // nothing, and what was meant is the average over a collection.
            "sum" | "avg" | "min" | "max" if args.len() == 1 => Err(OQLError::FunctionError {
                message: format!(
                    "{name}(..) here is given one row, so there is nothing to take the {name} over. \
                     Name the rows, as in {}.{name}(.field), or use it in a select",
                    match document.schema.as_str() {
                        "" => "collection",
                        schema => schema,
                    }
                ),
            }),
            "count" => self.evaluate_count_function(document, args),
            _ => {
                // Check if it's a built-in function
                if let Some(func) = self.functions.get_function(name) {
                    // Evaluate arguments first
                    // The vector functions take a vector as it is; every
                    // other function is given the list of its numbers.
                    let packed = crate::vector::is_vector_function(name) || name == "type_of";
                    let mut arg_values = Vec::new();
                    for arg in args {
                        let value = self.evaluate_expression(document, arg)?;
                        arg_values.push(if packed { value } else { value.vector_as_list() });
                    }

                    // Call the built-in function
                    func(&arg_values)
                } else if let Some(user_func) = self.functions.get_user_function(name) {
                    // Handle user-defined function
                    self.evaluate_user_function(document, &user_func, args)
                } else {
                    Err(self.unknown_function(&name))
                }
            }
        }
    }

    /// The query an expression names the rows of: `orders.total` is the
    /// totals of every order. `None` for anything that is about the row in
    /// hand.
    fn rows_named_by(&self, expression: &Expression) -> OQLResult<Option<NamedRows>> {
        let mut path = Vec::new();
        let mut at = expression;
        loop {
            match at {
                Expression::ChainedAccess { base, field } => {
                    path.push(field.clone());
                    at = base;
                }
                Expression::Identifier(name)
                    if CallFrame::value(name).is_none()
                        && CallFrame::row(name).is_none()
                        && CallFrame::collection(name).is_none()
                        && !name.starts_with('$')
                        && self.schema_of(name)?.is_some() =>
                {
                    path.reverse();
                    return Ok(Some(NamedRows {
                        collection: name.clone(),
                        operations: Vec::new(),
                        path,
                    }));
                }
                Expression::QueryExpression { query } if !path.is_empty() => {
                    path.reverse();
                    return Ok(Some(NamedRows {
                        collection: query.collection.clone(),
                        operations: query.operations.clone(),
                        path,
                    }));
                }
                _ => return Ok(None),
            }
        }
    }

    /// Whether an expression gives a list for this row.
    fn gives_many(&self, document: &Document, expression: &Expression) -> OQLResult<bool> {
        Ok(match expression {
            Expression::FieldAccess(_) | Expression::ChainedAccess { .. } => {
                matches!(self.evaluate_expression(document, expression)?, Value::List(_))
            }
            _ => false,
        })
    }

    /// The sum, average, least or greatest of a list of numbers.
    fn reduce_values(name: &str, values: &[Value]) -> OQLResult<Value> {
        let mut numbers = Vec::with_capacity(values.len());
        let mut whole = true;
        for value in values {
            whole &= matches!(value, Value::Integer(_) | Value::Null);
            if let Some(number) = Self::number_for_aggregate(value)? {
                numbers.push(number);
            }
        }
        if numbers.is_empty() {
            return Ok(if name == "sum" { Value::Integer(0) } else { Value::Null });
        }
        let result = match name {
            "sum" => numbers.iter().sum::<f64>(),
            "avg" => return Ok(Value::Float(numbers.iter().sum::<f64>() / numbers.len() as f64)),
            "min" => numbers.iter().copied().fold(f64::INFINITY, f64::min),
            _ => numbers.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        };
        Ok(match whole {
            true => Value::Integer(result as i64),
            false => Value::Float(result),
        })
    }

    /// What an aggregate call such as `sum(.amount)` aggregates, or `None`
    /// when `name` is not an aggregate.
    fn aggregate_input(name: &str, args: &[Expression]) -> OQLResult<Option<AggregateInput>> {
        if !Self::is_aggregate_name(name) {
            return Ok(None);
        }
        // `min(a, b)` and `max(a, b)` are the lesser and greater of two
        // values, not an aggregate over rows.
        if matches!(name, "min" | "max") && args.len() == 2 {
            return Ok(None);
        }
        if name == "percentile" {
            // The value and the fraction travel together as a pair, so
            // every form of an aggregate carries both.
            return match args {
                [_, _] => Ok(Some(AggregateInput::Expression(Expression::ArrayLiteral(
                    args.to_vec(),
                )))),
                _ => Err(OQLError::FunctionError {
                    message: "percentile expects a value and a fraction, as in \
                              percentile(.salary, 0.9)"
                        .to_string(),
                }),
            };
        }
        match args {
            [] if name == "count" => Ok(Some(AggregateInput::AllRows)),
            [Expression::FieldAccess(field)] if field.path.len() == 1 && field.path[0] == "*" => {
                if name == "count" {
                    Ok(Some(AggregateInput::AllRows))
                } else {
                    Err(OQLError::FunctionError {
                        message: format!("{} does not accept '*'", name),
                    })
                }
            }
            [Expression::FieldAccess(field)] => Ok(Some(AggregateInput::Path(field.path.clone()))),
            // Any other expression is evaluated for each row and the
            // results aggregated: `sum(.price * .qty)`.
            [expression] => Ok(Some(AggregateInput::Expression(expression.clone()))),
            _ => Err(OQLError::FunctionError {
                message: format!(
                    "{} expects {}",
                    name,
                    if name == "count" {
                        "zero or one argument"
                    } else {
                        "exactly one argument"
                    }
                ),
            }),
        }
    }

    /// Functions that reduce a collection of rows to one value.
    fn is_aggregate_name(name: &str) -> bool {
        matches!(
            name,
            "count" | "sum" | "avg" | "min" | "max" | DISTINCT_COUNT | "median" | "percentile" | "product"
        )
    }

    /// The value at `fraction` of the way through the sorted numbers, between
    /// the two nearest when it falls between them. Null for no numbers.
    fn percentile_of(mut numbers: Vec<f64>, fraction: f64) -> OQLResult<Value> {
        if !(0.0..=1.0).contains(&fraction) {
            return Err(OQLError::FunctionError {
                message: format!("a percentile fraction is between 0 and 1, not {fraction}"),
            });
        }
        if numbers.is_empty() {
            return Ok(Value::Null);
        }
        numbers.sort_by(f64::total_cmp);
        let position = fraction * (numbers.len() - 1) as f64;
        let below = position.floor() as usize;
        let above = position.ceil() as usize;
        let share = position - below as f64;
        Ok(Value::Float(
            numbers[below] + (numbers[above] - numbers[below]) * share,
        ))
    }

    fn number_for_aggregate(value: &Value) -> OQLResult<Option<f64>> {
        match value {
            Value::Integer(integer) => Ok(Some(*integer as f64)),
            Value::Float(float) => Ok(Some(*float)),
            Value::Null => Ok(None),
            other => Err(OQLError::TypeError {
                expected: "numeric type".to_string(),
                actual: other.type_name().to_string(),
            }),
        }
    }

    fn aggregate_input_value(&self, row: &Document, input: &AggregateInput) -> OQLResult<Value> {
        match input {
            AggregateInput::AllRows => Ok(Value::Null),
            AggregateInput::Path(path) => {
                self.get_field_value(row, &FieldAccess { path: path.clone() })
            }
            AggregateInput::Expression(expression) => self.evaluate_expression(row, expression),
        }
    }

    /// The value one row gives an aggregate that takes one value a row.
    /// A list here means the path went through a list on each row, and a
    /// total over lists is no number: say how each meaning is written.
    fn one_value_to_aggregate(&self, name: &str, row: &Document, input: &AggregateInput) -> OQLResult<Value> {
        let value = self.aggregate_input_value(row, input)?;
        if let (Value::List(_), AggregateInput::Path(path)) = (&value, input) {
            let (last, before) = path.split_last().map(|(last, before)| (last.as_str(), before.join("."))).unwrap_or(("", String::new()));
            return Err(OQLError::FunctionError {
                message: format!(
                    "{name}(.{}) is over the rows, and each row holds a list there. \
                     For each row's own {name} write .{before}.{name}(.{last})",
                    path.join(".")
                ),
            });
        }
        Ok(value)
    }

    fn expression_contains_aggregate(expression: &Expression) -> bool {
        match expression {
            Expression::FunctionCall { name, args } => {
                let of_two_values = matches!(name.as_str(), "min" | "max") && args.len() == 2;
                (Self::is_aggregate_name(name) && !of_two_values)
                    || Self::is_library_statistic_of_a_path(name, args)
                    || args.iter().any(Self::expression_contains_aggregate)
            }
            Expression::IfThenElse {
                condition,
                then_expr,
                else_expr,
            } => {
                Self::condition_contains_aggregate(condition)
                    || Self::expression_contains_aggregate(then_expr)
                    || Self::expression_contains_aggregate(else_expr)
            }
            Expression::Match { expr, arms } => {
                Self::expression_contains_aggregate(expr)
                    || arms.iter().any(|arm| {
                        arm.guard
                            .as_ref()
                            .is_some_and(Self::condition_contains_aggregate)
                            || Self::expression_contains_aggregate(&arm.body)
                    })
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => {
                Self::expression_contains_aggregate(left)
                    || Self::expression_contains_aggregate(right)
            }
            Expression::LogicalNot(inner) => Self::expression_contains_aggregate(inner),
            Expression::ArrayAccess { array, index } => {
                Self::expression_contains_aggregate(array)
                    || Self::expression_contains_aggregate(index)
            }
            Expression::ChainedAccess { base, .. } => Self::expression_contains_aggregate(base),
            Expression::Block(expressions) | Expression::ArrayLiteral(expressions) => {
                expressions.iter().any(Self::expression_contains_aggregate)
            }
            Expression::ObjectLiteral(fields) => fields
                .iter()
                .any(|field| Self::expression_contains_aggregate(&field.value)),
            Expression::ConditionExpr(condition) => Self::condition_contains_aggregate(condition),
            // An operation with no receiver ranges over the select's input.
            Expression::CollectionExpression { source, .. }
                if matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::CURRENT_ROWS) =>
            {
                true
            }
            // Collection/query expressions have their own row scope. Their
            // terminal aggregates are correlated values, not aggregates over
            // the surrounding select input.
            Expression::QueryExpression { .. }
            | Expression::CollectionExpression { .. }
            | Expression::Identifier(_)
            | Expression::FieldAccess(_)
            | Expression::Literal(_) => false,
        }
    }

    /// Whether an expression, in a select that reduces its rows to one, is
    /// itself about all of those rows: a path through them that is then
    /// reduced, or a library statistic of one.
    fn reads_whole_input(expression: &Expression) -> bool {
        match expression {
            Expression::CollectionExpression { source, .. } => {
                matches!(source.as_ref(), Expression::FieldAccess(_))
            }
            Expression::FunctionCall { name, args } => {
                Self::is_library_statistic_of_a_path(name, args)
            }
            _ => false,
        }
    }

    /// `stddev(.pay)`: a library statistic of a path from the row, which
    /// is one answer for the rows together, as `sum(.pay)` is. Of anything
    /// else, as in `so_far().pay.stddev()`, it is a function of that value.
    fn is_library_statistic_of_a_path(name: &str, args: &[Expression]) -> bool {
        matches!(name, "variance" | "stddev" | "variance_pop" | "stddev_pop" | "mode")
            && matches!(args, [Expression::FieldAccess(_)])
    }

    /// Whether any part of an expression is about all the rows, looking
    /// where `evaluate_collection_aggregate_expression` looks.
    fn expression_reads_whole_input(expression: &Expression) -> bool {
        if Self::reads_whole_input(expression) {
            return true;
        }
        let any = |expressions: &[Expression]| expressions.iter().any(Self::expression_reads_whole_input);
        match expression {
            Expression::FunctionCall { args, .. } => any(args),
            Expression::IfThenElse { then_expr, else_expr, .. } => {
                Self::expression_reads_whole_input(then_expr)
                    || Self::expression_reads_whole_input(else_expr)
            }
            Expression::LogicalAnd(left, right)
            | Expression::LogicalOr(left, right)
            | Expression::BinaryOp { left, right, .. } => {
                Self::expression_reads_whole_input(left) || Self::expression_reads_whole_input(right)
            }
            Expression::LogicalNot(inner) => Self::expression_reads_whole_input(inner),
            Expression::ArrayAccess { array, index } => {
                Self::expression_reads_whole_input(array) || Self::expression_reads_whole_input(index)
            }
            Expression::ChainedAccess { base, .. } => Self::expression_reads_whole_input(base),
            Expression::Block(expressions) | Expression::ArrayLiteral(expressions) => any(expressions),
            Expression::ObjectLiteral(fields) => fields
                .iter()
                .any(|field| Self::expression_reads_whole_input(&field.value)),
            _ => false,
        }
    }

    fn condition_contains_aggregate(condition: &Condition) -> bool {
        match condition {
            Condition::Comparison { left, right, .. } => {
                Self::expression_contains_aggregate(left)
                    || Self::expression_contains_aggregate(right)
            }
            Condition::And(left, right) | Condition::Or(left, right) => {
                Self::condition_contains_aggregate(left)
                    || Self::condition_contains_aggregate(right)
            }
            Condition::Not(inner) => Self::condition_contains_aggregate(inner),
        }
    }

    fn evaluate_collection_aggregate_expression(
        &self,
        documents: &[Document],
        expression: &Expression,
    ) -> OQLResult<Value> {
        if let Expression::FunctionCall { name, args } = expression {
            if let Some(input) = Self::aggregate_input(name, args)? {
                return self.aggregate_rows(documents, name, &input);
            }
        }

        match expression {
            Expression::CollectionExpression { source, operations }
                if matches!(source.as_ref(), Expression::Identifier(name) if name == crate::parser::CURRENT_ROWS) =>
            {
                let scope = Document::with_id(String::new(), "$aggregate".to_string(), crate::document::Fields::default());
                self.run_collection_operations(
                    documents.to_vec(),
                    false,
                    operations,
                    &scope,
                    documents.first().map_or("$aggregate", |row| row.schema.as_str()),
                )
            }
            Expression::BinaryOp {
                left,
                operator,
                right,
            } => {
                let left = self.evaluate_collection_aggregate_expression(documents, left)?;
                let right = self.evaluate_collection_aggregate_expression(documents, right)?;
                self.evaluate_binary_operation(&left, operator, &right)
            }
            Expression::LogicalAnd(left, right) => {
                let left = self.evaluate_collection_aggregate_expression(documents, left)?;
                if !self.value_to_bool(&left)? {
                    return Ok(Value::Boolean(false));
                }
                let right = self.evaluate_collection_aggregate_expression(documents, right)?;
                Ok(Value::Boolean(self.value_to_bool(&right)?))
            }
            Expression::LogicalOr(left, right) => {
                let left = self.evaluate_collection_aggregate_expression(documents, left)?;
                if self.value_to_bool(&left)? {
                    return Ok(Value::Boolean(true));
                }
                let right = self.evaluate_collection_aggregate_expression(documents, right)?;
                Ok(Value::Boolean(self.value_to_bool(&right)?))
            }
            Expression::LogicalNot(inner) => Ok(Value::Boolean(!self.value_to_bool(
                &self.evaluate_collection_aggregate_expression(documents, inner)?,
            )?)),
            Expression::IfThenElse {
                condition,
                then_expr,
                else_expr,
            } => {
                if self.evaluate_collection_aggregate_condition(documents, condition)? {
                    self.evaluate_collection_aggregate_expression(documents, then_expr)
                } else {
                    self.evaluate_collection_aggregate_expression(documents, else_expr)
                }
            }
            Expression::Match { expr, arms } => {
                let value = self.evaluate_collection_aggregate_expression(documents, expr)?;
                for arm in arms {
                    if self.pattern_matches(&arm.pattern, &value)?
                        && match &arm.guard {
                            Some(guard) => {
                                self.evaluate_collection_aggregate_condition(documents, guard)?
                            }
                            None => true,
                        }
                    {
                        return self.evaluate_collection_aggregate_expression(documents, &arm.body);
                    }
                }
                Err(OQLError::Generic {
                    message: "No matching pattern found in aggregate expression".to_string(),
                })
            }
            Expression::ArrayAccess { array, index } => {
                let array = self.evaluate_collection_aggregate_expression(documents, array)?;
                let index = self.evaluate_collection_aggregate_expression(documents, index)?;
                self.evaluate_array_access(&array, &index)
            }
            Expression::ChainedAccess { base, field } => {
                let base = self.evaluate_collection_aggregate_expression(documents, base)?;
                self.get_field_from_value(&base, field)
            }
            // `.customer.distinct().count()` and `stddev(.stock)` range
            // over every row, as they do over the rows of a group.
            _ if Self::reads_whole_input(expression)
                && WHOLE_INPUT.with(|whole| !whole.borrow().is_empty()) =>
            {
                let whole = WHOLE_INPUT.with(|whole| whole.borrow().last().cloned());
                self.evaluate_expression(&whole.expect("checked"), expression)
            }
            Expression::Block(expressions) => {
                let mut value = Value::Null;
                for expression in expressions {
                    value = self.evaluate_collection_aggregate_expression(documents, expression)?;
                }
                Ok(value)
            }
            Expression::ArrayLiteral(expressions) => expressions
                .iter()
                .map(|expression| {
                    self.evaluate_collection_aggregate_expression(documents, expression)
                })
                .collect::<OQLResult<Vec<_>>>()
                .map(Value::List),
            Expression::ObjectLiteral(fields) => fields
                .iter()
                .map(|field| {
                    Ok((
                        field.name.clone(),
                        self.evaluate_collection_aggregate_expression(documents, &field.value)?,
                    ))
                })
                .collect::<OQLResult<crate::document::Fields>>()
                .map(Value::Object),
            Expression::ConditionExpr(condition) => Ok(Value::Boolean(
                self.evaluate_collection_aggregate_condition(documents, condition)?,
            )),
            Expression::FunctionCall { name, args }
                if args.iter().any(Self::expression_contains_aggregate) =>
            {
                let context = documents
                    .first()
                    .cloned()
                    .unwrap_or_else(|| Document::new("$aggregate".to_string(), crate::document::Fields::default()));
                let materialized_args = args
                    .iter()
                    .map(|arg| {
                        self.evaluate_collection_aggregate_expression(documents, arg)
                            .and_then(Self::value_as_expression)
                    })
                    .collect::<OQLResult<Vec<_>>>()?;
                self.evaluate_function_call(&context, name, &materialized_args)
            }
            _ => match documents.first() {
                Some(document) => self.evaluate_expression(document, expression),
                None => match expression {
                    Expression::Literal(literal) => Ok(self.literal_to_value(literal)),
                    _ => Ok(Value::Null),
                },
            },
        }
    }

    fn evaluate_collection_aggregate_condition(
        &self,
        documents: &[Document],
        condition: &Condition,
    ) -> OQLResult<bool> {
        match condition {
            Condition::Comparison {
                left,
                operator,
                right,
            } => {
                let left = self.evaluate_collection_aggregate_expression(documents, left)?;
                let right = self.evaluate_collection_aggregate_expression(documents, right)?;
                self.compare_values(&left, operator, &right)
            }
            Condition::And(left, right) => Ok(self
                .evaluate_collection_aggregate_condition(documents, left)?
                && self.evaluate_collection_aggregate_condition(documents, right)?),
            Condition::Or(left, right) => Ok(self
                .evaluate_collection_aggregate_condition(documents, left)?
                || self.evaluate_collection_aggregate_condition(documents, right)?),
            Condition::Not(inner) => {
                Ok(!self.evaluate_collection_aggregate_condition(documents, inner)?)
            }
        }
    }

    fn value_as_expression(value: Value) -> OQLResult<Expression> {
        match value {
            // A vector is written as the list of its numbers, and is taken
            // for a vector again wherever one is wanted.
            Value::Vector(numbers) => Ok(Expression::ArrayLiteral(
                numbers
                    .into_iter()
                    .map(|number| Expression::Literal(Literal::Float(crate::vector::widened(number))))
                    .collect(),
            )),
            Value::String(value) => Ok(Expression::Literal(Literal::String(value.to_string()))),
            Value::Integer(value) => Ok(Expression::Literal(Literal::Integer(value))),
            Value::Float(value) => Ok(Expression::Literal(Literal::Float(value))),
            Value::Boolean(value) => Ok(Expression::Literal(Literal::Boolean(value))),
            Value::Null => Ok(Expression::Literal(Literal::Null)),
            Value::List(values) => values
                .into_iter()
                .map(Self::value_as_expression)
                .collect::<OQLResult<Vec<_>>>()
                .map(Expression::ArrayLiteral),
            Value::Object(fields) => fields
                .into_iter()
                .map(|(name, value)| {
                    Ok(crate::parser::ObjectField {
                        name,
                        value: Self::value_as_expression(value)?,
                    })
                })
                .collect::<OQLResult<Vec<_>>>()
                .map(Expression::ObjectLiteral),
            Value::DateTime(instant) => Ok(Expression::Literal(Literal::Timestamp(instant))),
            other => Err(OQLError::TypeError {
                expected: "literal-compatible aggregate result".to_string(),
                actual: other.type_name().to_string(),
            }),
        }
    }

    /// Evaluate COUNT function
    fn evaluate_count_function(
        &self,
        _document: &Document,
        args: &[Expression],
    ) -> OQLResult<Value> {
        if args.is_empty() {
            // Reaching here means `count()` was evaluated for one row with
            // no collection to count: for example inside `where`.
            Err(Self::count_of_nothing())
        } else if args.len() == 1 {
            // count(field) - count non-null values
            match &args[0] {
                Expression::FieldAccess(_) => {
                    let field_value = self.evaluate_expression(_document, &args[0])?;
                    if field_value.is_null() {
                        Ok(Value::Integer(0))
                    } else {
                        Ok(Value::Integer(1))
                    }
                }
                _ => Ok(Value::Integer(1)), // count of literal values is always 1
            }
        } else {
            Err(OQLError::Generic {
                message: "COUNT function expects 0 or 1 arguments".to_string(),
            })
        }
    }

    /// Execute aggregation over a collection of documents
    pub fn execute_aggregation(
        &self,
        documents: &[Document],
        function_name: &str,
        field_path: &[String],
    ) -> OQLResult<Value> {
        let input = if field_path.is_empty() {
            AggregateInput::AllRows
        } else {
            AggregateInput::Path(field_path.to_vec())
        };
        self.aggregate_rows(documents, function_name, &input)
    }

    /// The one implementation of every aggregate, shared by the terminal
    /// form (`.sum(.x)`), the function form in a `select` or `having`, and
    /// grouped queries.
    fn aggregate_rows(
        &self,
        documents: &[Document],
        function_name: &str,
        input: &AggregateInput,
    ) -> OQLResult<Value> {
        match function_name {
            "count" => {
                if matches!(input, AggregateInput::AllRows) {
                    // count(*) - count all documents
                    Ok(Value::Integer(documents.len() as i64))
                } else {
                    // count(field) - count non-null values
                    let mut count = 0i64;
                    for doc in documents {
                        let value = self.aggregate_input_value(doc, input)?;
                        if !value.is_null() {
                            count += 1;
                        }
                    }
                    Ok(Value::Integer(count))
                }
            }
            "sum" => {
                let mut sum_int = 0i64;
                let mut sum_float = 0.0f64;
                let mut has_float = false;
                let mut count = 0;

                for doc in documents {
                    let value = self.one_value_to_aggregate(function_name, doc, input)?;

                    match value {
                        Value::Integer(i) => {
                            if has_float {
                                sum_float += i as f64;
                            } else {
                                sum_int = sum_int.checked_add(i).ok_or_else(|| {
                                    OQLError::FunctionError {
                                        message: "Integer overflow evaluating sum()".to_string(),
                                    }
                                })?;
                            }
                            count += 1;
                        }
                        Value::Float(f) => {
                            if !has_float {
                                sum_float = sum_int as f64 + f;
                                has_float = true;
                            } else {
                                sum_float += f;
                            }
                            count += 1;
                        }
                        Value::Null => {} // Skip null values
                        _ => {
                            return Err(OQLError::TypeError {
                                expected: "numeric type".to_string(),
                                actual: value.type_name().to_string(),
                            })
                        }
                    }
                }

                if count == 0 {
                    Ok(Value::Integer(0))
                } else if has_float {
                    Ok(Value::Float(sum_float))
                } else {
                    Ok(Value::Integer(sum_int))
                }
            }
            "avg" => {
                let mut sum_float = 0.0f64;
                let mut count = 0;

                for doc in documents {
                    let value = self.one_value_to_aggregate(function_name, doc, input)?;

                    match value {
                        Value::Integer(i) => {
                            sum_float += i as f64;
                            count += 1;
                        }
                        Value::Float(f) => {
                            sum_float += f;
                            count += 1;
                        }
                        Value::Null => {} // Skip null values
                        _ => {
                            return Err(OQLError::TypeError {
                                expected: "numeric type".to_string(),
                                actual: value.type_name().to_string(),
                            })
                        }
                    }
                }

                if count == 0 {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Float(sum_float / count as f64))
                }
            }
            "min" => {
                let mut min_value: Option<Value> = None;

                for doc in documents {
                    let value = self.one_value_to_aggregate(function_name, doc, input)?;

                    if value.is_null() {
                        continue;
                    }

                    match &min_value {
                        None => min_value = Some(value),
                        Some(current_min) => {
                            if self
                                .compare_ordered_values(&value, current_min, |ord| ord.is_lt())?
                            {
                                min_value = Some(value);
                            }
                        }
                    }
                }

                Ok(min_value.unwrap_or(Value::Null))
            }
            "max" => {
                let mut max_value: Option<Value> = None;

                for doc in documents {
                    let value = self.one_value_to_aggregate(function_name, doc, input)?;

                    if value.is_null() {
                        continue;
                    }

                    match &max_value {
                        None => max_value = Some(value),
                        Some(current_max) => {
                            if self
                                .compare_ordered_values(&value, current_max, |ord| ord.is_gt())?
                            {
                                max_value = Some(value);
                            }
                        }
                    }
                }

                Ok(max_value.unwrap_or(Value::Null))
            }
            DISTINCT_COUNT => {
                if matches!(input, AggregateInput::AllRows) {
                    return Err(OQLError::FunctionError {
                        message: "a count of distinct values needs the values to tell apart".to_string(),
                    });
                }
                let mut seen = HashSet::new();
                for doc in documents {
                    let value = self.aggregate_input_value(doc, input)?;
                    if value.is_null() {
                        continue;
                    }
                    let key = bincode::serialize(&Self::canonical_key_value(&value)).map_err(
                        |error| OQLError::Generic {
                            message: format!("Failed to compare values for a distinct count: {error}"),
                        },
                    )?;
                    seen.insert(key);
                }
                Ok(Value::Integer(seen.len() as i64))
            }
            // Every value multiplied together; 1 when there are none, as
            // a sum of none is 0. Whole numbers stay whole.
            "product" => {
                let mut whole: i64 = 1;
                let mut fraction: Option<f64> = None;
                for doc in documents {
                    match self.aggregate_input_value(doc, input)? {
                        Value::Null => {}
                        Value::Integer(integer) => match &mut fraction {
                            Some(product) => *product *= integer as f64,
                            None => {
                                whole = whole.checked_mul(integer).ok_or_else(|| {
                                    OQLError::FunctionError {
                                        message: "product overflowed a whole number".to_string(),
                                    }
                                })?;
                            }
                        },
                        Value::Float(float) => {
                            fraction = Some(fraction.unwrap_or(whole as f64) * float);
                        }
                        other => {
                            return Err(OQLError::TypeError {
                                expected: "numeric type".to_string(),
                                actual: other.type_name().to_string(),
                            })
                        }
                    }
                }
                Ok(match fraction {
                    Some(product) => Value::Float(product),
                    None => Value::Integer(whole),
                })
            }
            "median" => {
                let mut numbers = Vec::with_capacity(documents.len());
                for doc in documents {
                    let value = self.one_value_to_aggregate(function_name, doc, input)?;
                    numbers.extend(Self::number_for_aggregate(&value)?);
                }
                Self::percentile_of(numbers, 0.5)
            }
            "percentile" => {
                let mut numbers = Vec::with_capacity(documents.len());
                let mut fraction = None;
                for doc in documents {
                    let Value::List(pair) = self.aggregate_input_value(doc, input)? else {
                        return Err(OQLError::FunctionError {
                            message: "percentile expects a value and a fraction".to_string(),
                        });
                    };
                    let [value, wanted] = pair.as_slice() else {
                        return Err(OQLError::FunctionError {
                            message: "percentile expects a value and a fraction".to_string(),
                        });
                    };
                    numbers.extend(Self::number_for_aggregate(value)?);
                    fraction = Self::number_for_aggregate(wanted)?;
                }
                match fraction {
                    Some(fraction) => Self::percentile_of(numbers, fraction),
                    None if documents.is_empty() => Ok(Value::Null),
                    None => Err(OQLError::FunctionError {
                        message: "percentile needs a fraction between 0 and 1".to_string(),
                    }),
                }
            }
            _ => Err(OQLError::Generic {
                message: format!("Unknown aggregation function: {}", function_name),
            }),
        }
    }

    /// `group_by { .. }.select { .. }`, with an optional `having` between
    /// them, over rows in hand, folded in one pass: each row goes straight
    /// into the running state of its group, so no group row is made and the
    /// rows of a group are never gathered or read again. It uses the plan
    /// and accumulators that fold columns, and gives the rows the general
    /// way gives. The rows the fold made and how many of the operations
    /// after the `group_by` it took; `None` when the shape is not one it
    /// knows, so that the general way answers.
    fn fold_group_in_hand(
        &self,
        documents: &[Document],
        group: &GroupByBlock,
        rest: &[Operation],
    ) -> OQLResult<Option<(Vec<Document>, usize)>> {
        if !COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            return Ok(None);
        }
        let (having, select, consumed) = match rest {
            [Operation::Select(select), ..] => (None, select, 1),
            [Operation::Having(having), Operation::Select(select), ..] => (Some(having), select, 2),
            _ => return Ok(None),
        };
        // Rows in hand have no declared fields: every path is read from the row.
        let schema = Schema::new("rows".to_string(), HashMap::new());
        let mut plan = FoldPlan::default();
        for field in &group.fields {
            let Some(input) = plan.input(&schema, &field.path) else {
                return Ok(None);
            };
            let position = plan.keys.len();
            plan.keys.push(input);
            plan.name_key(field.path.join("_"), position, true);
            if let Some(last) = field.path.last() {
                plan.name_key(last.clone(), position, false);
            }
        }
        for key in &group.computed {
            if Self::expression_contains_aggregate(&key.expression) {
                return Ok(None);
            }
            let position = plan.keys.len();
            plan.keys.push(RowInput::Expression(key.expression.clone()));
            plan.name_key(key.name.clone(), position, true);
        }
        if plan.keys.is_empty() {
            return Ok(None);
        }
        plan.key_names.retain(|(name, _)| {
            !matches!(name.as_str(), "group_count" | "_group_schema" | "_group_rows")
                && DocumentSystemField::from_name(name).is_none()
        });
        if let Some(having) = having {
            let Some(condition) = self.fold_condition(&mut plan, &schema, &having.condition) else {
                return Ok(None);
            };
            plan.having = Some(condition);
        }
        for entry in &select.fields {
            let Some(output) = Self::fold_output(&mut plan, &schema, entry, true) else {
                return Ok(None);
            };
            plan.outputs.push(output);
        }

        let mut groups: Vec<ColumnGroup> = Vec::new();
        let mut by_hash: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut memos: Vec<HashMap<ObjRef, usize>> = Vec::new();
        let mut remembered: Vec<Value> = Vec::new();
        let mut values: Vec<Value> = Vec::with_capacity(plan.keys.len());
        fn atom_of(value: &Value) -> Option<KeyAtom<'_>> {
            KeyAtom::of(Some(ProjectedValueRef::Value(value)))
        }
        for document in documents {
            values.clear();
            for key in &plan.keys {
                match self.fold_input(key, document, &[], &mut memos, &mut remembered)? {
                    Held::Owned(value) => values.push(value),
                    Held::Remembered(_) => return Ok(None),
                }
            }
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for value in &values {
                match atom_of(value) {
                    Some(atom) => std::hash::Hash::hash(&atom, &mut hasher),
                    // A list or object as a key: leave it to the general way.
                    None => return Ok(None),
                }
            }
            let candidates = by_hash.entry(std::hash::Hasher::finish(&hasher)).or_default();
            let found = candidates.iter().copied().find(|index| {
                groups[*index]
                    .atoms
                    .iter()
                    .zip(&values)
                    .all(|(owned, value)| atom_of(value).is_some_and(|atom| atom.same(owned)))
            });
            let index = match found {
                Some(index) => index,
                None => {
                    let index = groups.len();
                    groups.push(ColumnGroup {
                        key: values.clone(),
                        atoms: values.iter().filter_map(|value| atom_of(value).map(|atom| atom.owned())).collect(),
                        accumulators: plan
                            .aggregates
                            .iter()
                            .map(|aggregate| Accumulator::new(aggregate.kind))
                            .collect(),
                    });
                    candidates.push(index);
                    index
                }
            };
            'aggregates: for (aggregate, accumulator) in
                plan.aggregates.iter().zip(&mut groups[index].accumulators)
            {
                for condition in &aggregate.filters {
                    if !self.evaluate_condition(document, condition)? {
                        continue 'aggregates;
                    }
                }
                match &aggregate.input {
                    RowInput::Rows => accumulator.count += 1,
                    evaluated => match self.fold_input(evaluated, document, &[], &mut memos, &mut remembered)? {
                        Held::Owned(value) => accumulator.push(Some(ProjectedValueRef::Value(&value)))?,
                        Held::Remembered(at) => {
                            accumulator.push(Some(ProjectedValueRef::Value(&remembered[at])))?
                        }
                    },
                }
            }
        }

        // Groups come out in the order the general way gives them.
        let mut ordered: Vec<(Vec<u8>, ColumnGroup)> = groups
            .into_iter()
            .map(|group| {
                let canonical: Vec<Value> = group.key.iter().map(Self::canonical_key_value).collect();
                bincode::serialize(&canonical)
                    .map(|encoded| (encoded, group))
                    .map_err(|error| OQLError::Generic {
                        message: format!("Failed to encode group key: {}", error),
                    })
            })
            .collect::<OQLResult<_>>()?;
        ordered.sort_by(|left, right| left.0.cmp(&right.0));
        let mut rows = Vec::with_capacity(ordered.len());
        for (index, (_, group)) in ordered.into_iter().enumerate() {
            let values: Vec<Value> = group.accumulators.into_iter().map(Accumulator::finish).collect();
            if let Some(having) = &plan.having {
                if !self.fold_condition_holds(having, &group.key, &values)? {
                    continue;
                }
            }
            let mut row = crate::document::Fields::with_capacity_and_hasher(plan.outputs.len(), Default::default());
            for (name, output) in &plan.outputs {
                let value = match output {
                    FoldOutput::Key(position) => group.key[*position].clone(),
                    FoldOutput::Aggregate(position) => values[*position].clone(),
                };
                row.insert(name.clone(), value);
            }
            rows.push(Document::with_id(format!("group_{index}"), "group".to_string(), row));
        }
        COLUMN_FOLDS_RUN.with(|count| count.set(count.get() + 1));
        Ok(Some((rows, consumed)))
    }

    /// Apply GROUP BY operation to documents
    fn apply_group_by_operation(
        &self,
        documents: Vec<Document>,
        group_by_block: &GroupByBlock,
    ) -> OQLResult<Vec<Document>> {
        use std::collections::BTreeMap;

        // Group documents by the specified fields
        let mut groups: BTreeMap<Vec<u8>, (Vec<Value>, Vec<Document>)> = BTreeMap::new();

        for document in documents {
            // Create group key by concatenating field values
            let mut group_values = Vec::new();

            for field_access in &group_by_block.fields {
                let value = self.get_field_value(&document, field_access)?;
                group_values.push(value);
            }
            for key in &group_by_block.computed {
                group_values.push(self.evaluate_expression(&document, &key.expression)?);
            }

            // A typed composite encoding cannot collide when strings contain a
            // delimiter and keeps Integer(1) distinct from String("1").
            // Keys group by OQL equality, under which `1` and `1.0` are the
            // same value.
            let canonical_key: Vec<Value> = group_values
                .iter()
                .map(Self::canonical_key_value)
                .collect();
            let group_key =
                bincode::serialize(&canonical_key).map_err(|error| OQLError::Generic {
                    message: format!("Failed to encode group key: {}", error),
                })?;
            groups
                .entry(group_key)
                .or_insert_with(|| (group_values, Vec::new()))
                .1
                .push(document);
        }

        // Create a document for each group
        let mut grouped_documents = Vec::new();

        for (_group_key, (group_values, group_documents)) in groups {
            let mut fields = crate::document::Fields::default();

            // Add group key fields.
            // For nested paths like `.team.id`, expose the grouped key as `team_id`
            // so shorthand projections like `select { team_id }` work naturally.
            for (i, field_access) in group_by_block.fields.iter().enumerate() {
                let field_value = group_values.get(i).cloned().unwrap_or(Value::Null);
                let joined_field_name = if field_access.path.is_empty() {
                    "group_key".to_string()
                } else {
                    field_access.path.join("_")
                };
                fields.insert(joined_field_name, field_value.clone());

                if let Some(last) = field_access.path.last() {
                    fields.entry(last.clone()).or_insert(field_value);
                }
            }

            for (offset, key) in group_by_block.computed.iter().enumerate() {
                let value = group_values
                    .get(group_by_block.fields.len() + offset)
                    .cloned()
                    .unwrap_or(Value::Null);
                fields.insert(key.name.clone(), value);
            }

            // Add group count
            fields.insert(
                "group_count".to_string(),
                Value::Integer(group_documents.len() as i64),
            );
            let group_schema = group_documents
                .first()
                .map(|d| d.schema.clone())
                .unwrap_or_default();
            fields.insert("_group_schema".to_string(), Value::String(group_schema.to_string().into()));

            // The group's source rows stay as they are, shared by every
            // aggregate that reads them, and are found again by this key.
            let rows_key = StatementScope::keep_group_rows(group_documents);
            fields.insert("_group_rows".to_string(), Value::String(rows_key.into()));

            // Create group document
            let group_doc = Document::with_id(
                format!("group_{}", grouped_documents.len()),
                "group".to_string(),
                fields,
            );

            grouped_documents.push(group_doc);
        }

        Ok(grouped_documents)
    }

    /// The step in front of a grouping with subtotals: each row once for
    /// every level, carrying the keys as that level sees them.
    fn apply_subtotals(&self, documents: Vec<Document>, keys: &[Expression], cube: bool) -> OQLResult<Vec<Document>> {
        use crate::parser::{SUBTOTAL_KEY, SUBTOTAL_LEVEL};
        // A level is the set of keys it leaves out, one bit a key.
        let levels: Vec<u32> = match cube {
            true => (0..1u32 << keys.len()).collect(),
            // A rollup leaves out the last key, then the last two, ...
            false => (0..=keys.len()).map(|left_out| ((1u32 << left_out) - 1) << (keys.len() - left_out)).collect(),
        };
        let mut rows = Vec::with_capacity(documents.len() * levels.len());
        for document in documents {
            let mut values = Vec::with_capacity(keys.len());
            for key in keys {
                values.push(self.evaluate_expression(&document, key)?);
            }
            for level in &levels {
                let mut row = document.clone();
                for (at, value) in values.iter().enumerate() {
                    let kept = level & (1 << at) == 0;
                    row.fields.insert(
                        format!("{SUBTOTAL_KEY}{at}"),
                        if kept { value.clone() } else { Value::Null },
                    );
                }
                let level = match cube {
                    true => *level as i64,
                    false => level.count_ones() as i64,
                };
                row.fields.insert(SUBTOTAL_LEVEL.to_string(), Value::Integer(level));
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// Apply HAVING operation to grouped documents
    fn apply_having_operation(
        &self,
        documents: Vec<Document>,
        having_block: &HavingBlock,
    ) -> OQLResult<Vec<Document>> {
        // HAVING filters grouped documents based on aggregate conditions
        // For now, we'll implement a simple version that filters based on the condition
        self.apply_where_filter(documents, &having_block.condition)
    }

    /// Apply COUNT operation to documents
    fn apply_count_operation(&self, documents: Vec<Document>) -> OQLResult<Vec<Document>> {
        Ok(Self::count_result(documents.len()))
    }

    /// The row `count()` leaves.
    fn count_result(rows: usize) -> Vec<Document> {
        let count = rows as i64;
        let mut fields = crate::document::Fields::default();
        fields.insert("count".to_string(), Value::Integer(count));

        let result_doc =
            Document::with_id("count_result".to_string(), "aggregate".to_string(), fields);

        vec![result_doc]
    }

    /// A terminal aggregate such as `orders.sum(.amount)`.
    ///
    /// It is the same computation as the aggregate function inside a
    /// `select`, so both forms share [`Self::execute_aggregation`] and agree
    /// on result types, null handling, and empty input.
    fn apply_terminal_aggregate(
        &self,
        documents: Vec<Document>,
        function: &str,
        field_access: &FieldAccess,
    ) -> OQLResult<Vec<Document>> {
        self.aggregate_result_row(
            &documents,
            function,
            &AggregateInput::Path(field_access.path.clone()),
        )
    }

    fn aggregate_result_row(
        &self,
        documents: &[Document],
        function: &str,
        input: &AggregateInput,
    ) -> OQLResult<Vec<Document>> {
        let value = self.aggregate_rows(documents, function, input)?;
        let mut fields = crate::document::Fields::default();
        fields.insert(function.to_string(), value);
        Ok(vec![Document::with_id(
            format!("{function}_result"),
            "aggregate".to_string(),
            fields,
        )])
    }

    /// `distinct()`: rows are the same when all their fields are equal.
    /// The first of each set is kept, so the order of the input survives.
    fn apply_distinct_operation(&self, documents: Vec<Document>) -> OQLResult<Vec<Document>> {
        let mut seen = HashSet::new();
        let mut distinct = Vec::new();
        for document in documents {
            if seen.insert(Self::row_key(&document)?) {
                distinct.push(document);
            }
        }
        Ok(distinct)
    }

    /// Bytes that are the same for two rows exactly when all their fields
    /// are equal.
    fn row_key(document: &Document) -> OQLResult<Vec<u8>> {
        let mut fields: Vec<(&String, Value)> = document
            .fields
            .iter()
            .map(|(name, value)| (name, Self::canonical_key_value(value)))
            .collect();
        fields.sort_by(|left, right| left.0.cmp(right.0));
        bincode::serialize(&fields).map_err(|error| OQLError::Generic {
            message: format!("Failed to compare rows: {error}"),
        })
    }

    /// `union`, `intersect` and `except`: these rows and another query's,
    /// as sets. The result keeps the order of the rows it is called on,
    /// then, for a union, the order of the other query's.
    fn apply_combine(
        &self,
        documents: Vec<Document>,
        how: &str,
        other: &Expression,
        collection: &str,
        by_identity: bool,
    ) -> OQLResult<Vec<Document>> {
        // Whole rows of one collection are the same row exactly when they
        // have the same id, which is far less to compare than every field.
        let row_key = |document: &Document| -> OQLResult<Vec<u8>> {
            if by_identity {
                Ok(document.id.as_bytes().to_vec())
            } else {
                Self::row_key(document)
            }
        };
        let others: Vec<Document> = match other {
            // Rows of a query keep their collection and identity, so what
            // follows can still traverse from them.
            Expression::QueryExpression { query } => self.execute_query(query)?,
            // A bare name is a whole collection.
            Expression::Identifier(name) if CallFrame::value(name).is_none() => {
                self.execute_query(&OQLQuery {
                    collection: name.clone(),
                    operations: Vec::new(), ..Default::default()
                })?
            }
            other => {
                let scope = Document::with_id(String::new(), String::new(), crate::document::Fields::default());
                let mut rows = Vec::new();
                self.push_source_rows(self.evaluate_expression(&scope, other)?, collection, &mut rows)?;
                rows.into_iter().map(|row| row.document).collect()
            }
        };
        let mut seen = HashSet::new();
        let mut combined = Vec::new();
        match how {
            "union" => {
                for document in documents.into_iter().chain(others) {
                    if seen.insert(row_key(&document)?) {
                        combined.push(document);
                    }
                }
            }
            "intersect" | "except" => {
                let theirs = others
                    .iter()
                    .map(&row_key)
                    .collect::<OQLResult<HashSet<_>>>()?;
                for document in documents {
                    let key = row_key(&document)?;
                    if theirs.contains(&key) == (how == "intersect") && seen.insert(key) {
                        combined.push(document);
                    }
                }
            }
            other => {
                return Err(OQLError::Generic {
                    message: format!("Unknown set operation: {other}"),
                })
            }
        }
        Ok(combined)
    }

    /// `walk(.path)`: every row reached by following `path` from these rows
    /// one or more times. A row is returned once, at the fewest steps that
    /// reach it, so a cycle ends the walk rather than repeating it.
    ///
    /// With `every` this is `routes(.path)`: a row is returned once for
    /// every route to it. A route does not pass through a row twice, which
    /// is what ends it in a cycle.
    ///
    /// With `paths` each row carries the rows on the way to it, which
    /// includes the rows passed through when one step is through several
    /// relationships.
    fn apply_walk(
        &self,
        documents: Vec<Document>,
        path: &FieldAccess,
        depth: Option<&Expression>,
        read: Option<&[String]>,
        every: bool,
        paths: bool,
    ) -> OQLResult<Vec<Document>> {
        // The rows reached need the fields that are read of them, the field
        // the walk continues through, and what tells them apart. A row on
        // a path that is kept may be read of anything.
        let wanted: Option<Vec<String>> = read.filter(|_| !paths).map(|fields| {
            let mut wanted = fields.to_vec();
            wanted.extend(path.path.iter().cloned());
            wanted.push("id".to_string());
            wanted
        });
        let limit = match depth {
            Some(depth) => self.evaluate_row_count("walk", depth)?,
            None => u64::MAX,
        };
        // A stored row is known by its collection and id; a row with no id
        // of its own, by everything it holds.
        let identity = |row: &Document| -> OQLResult<Vec<u8>> {
            let key = match row.fields.get("id") {
                Some(id) => (row.schema.as_str(), Self::canonical_key_value(id), Vec::new()),
                None => (row.schema.as_str(), Value::String(row.id.clone().into()), Self::row_key(row)?),
            };
            bincode::serialize(&key).map_err(|error| OQLError::Generic {
                message: format!("Failed to compare rows for walk: {error}"),
            })
        };
        if WALK_BY_REFERENCE.with(std::cell::Cell::get) {
            if let Some(reached) = self.walk_by_reference(
                &documents,
                &path.path,
                limit,
                wanted.as_deref(),
                every,
                paths,
                None,
                None,
            )? {
                WALKS_BY_REFERENCE_RUN.with(|run| run.set(run.get() + 1));
                return Ok(reached);
            }
        }
        // The rows one step leads to. When the step is through several
        // relationships and the way is kept, each comes with the rows
        // passed through between: they are on the way too.
        let step = |row: &Document| -> OQLResult<Vec<(Document, Vec<Value>)>> {
            if !paths || path.path.len() < 2 {
                return Ok(self
                    .path_source_rows_reading(row, &path.path, wanted.as_deref())?
                    .0
                    .into_iter()
                    .map(|found| (found, Vec::new()))
                    .collect());
            }
            let mut at = vec![(row.clone(), Vec::new())];
            for (hop, name) in path.path.iter().enumerate() {
                let mut onward = Vec::new();
                for (from, between) in &at {
                    for found in self
                        .path_source_rows_reading(from, std::slice::from_ref(name), None)?
                        .0
                    {
                        let mut between = between.clone();
                        if hop + 1 < path.path.len() {
                            between.push(on_walk_path(&found));
                        }
                        onward.push((found, between));
                    }
                }
                at = onward;
            }
            Ok(at)
        };
        let mut seen = HashSet::new();
        // For `routes`: the rows each row of the last step came through.
        let mut through: Vec<std::rc::Rc<Vec<Vec<u8>>>> = Vec::new();
        if every {
            for row in &documents {
                through.push(std::rc::Rc::new(vec![identity(row)?]));
            }
        }
        // Every row reached so far; the last step's rows are at the end.
        let mut reached: Vec<Document> = Vec::new();
        let mut frontier = 0;
        let mut steps = 0u64;
        while steps < limit {
            steps += 1;
            let mut next = Vec::new();
            let mut next_through = Vec::new();
            let from = if steps == 1 { &documents[..] } else { &reached[frontier..] };
            for (position, row) in from.iter().enumerate() {
                for (mut found, between) in step(row)? {
                    let key = identity(&found)?;
                    if every {
                        if through[position].contains(&key) {
                            continue;
                        }
                        if reached.len() + next.len() >= MOST_ROUTES {
                            return Err(too_many_routes());
                        }
                        let mut came = through[position].as_ref().clone();
                        came.push(key);
                        next_through.push(std::rc::Rc::new(came));
                    } else if !seen.insert(key) {
                        continue;
                    }
                    // What the row the walk left from answers for, the
                    // rows it reaches answer for too.
                    if let Some(origin) = row.fields.get(ORIGIN_FIELD) {
                        found.fields.insert(ORIGIN_FIELD.to_string(), origin.clone());
                    }
                    if paths {
                        let way = walk_way(row, between, &found, None);
                        found.fields.insert(WALK_PATH_FIELD.to_string(), way);
                    }
                    found
                        .fields
                        .insert(WALK_DEPTH_FIELD.to_string(), Value::Integer(steps as i64));
                    next.push(found);
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = reached.len();
            reached.extend(next);
            through = next_through;
        }
        Ok(reached)
    }

    /// The steps a walk's path takes from a row of `schema`, when every one
    /// is a declared relationship or reference field, and where they end.
    fn walk_hops(&self, schema: &str, path: &[String]) -> OQLResult<Option<(Vec<Hop>, String)>> {
        let mut at = schema.to_string();
        let mut hops = Vec::with_capacity(path.len());
        for segment in path {
            if DocumentSystemField::from_name(segment).is_some() {
                return Ok(None);
            }
            let Some(declared) = self.schema_of(&at)? else {
                return Ok(None);
            };
            if let Some(field) = declared.fields.get(segment) {
                let target = match field {
                    FieldType::Reference(reference) => &reference.target_schema,
                    FieldType::Optional(inner) => match inner.as_ref() {
                        FieldType::Reference(reference) => &reference.target_schema,
                        _ => return Ok(None),
                    },
                    _ => return Ok(None),
                };
                hops.push(Hop::Reference(segment.clone()));
                at = target.clone();
            } else {
                let ReverseRelationship::Declared { source, field } =
                    self.reverse_relationship(&at, segment)?
                else {
                    return Ok(None);
                };
                at = source.clone();
                hops.push(Hop::Referrers { source, field });
            }
        }
        Ok(Some((hops, at)))
    }

    /// [`Self::apply_walk`] for stored rows and declared relationships: the
    /// walk goes from reference to reference, and a row is read only once
    /// it is known which rows the walk reaches. `None` leaves the walk to
    /// the route that reads each row as it goes, which answers the same.
    fn walk_by_reference(
        &self,
        documents: &[Document],
        path: &[String],
        limit: u64,
        wanted: Option<&[String]>,
        every: bool,
        paths: bool,
        answer: Option<(Option<&FieldAccess>, &Operation)>,
        mut on_path: Option<&mut KeptOnPath>,
    ) -> OQLResult<Option<Vec<Document>>> {
        let Some(first) = documents.first() else {
            return Ok(None);
        };
        // Between the rows of a longer step, a path is kept by the other
        // route only.
        if paths && path.len() > 1 {
            return Ok(None);
        }
        let Some((hops, end)) = self.walk_hops(&first.schema, path)? else {
            return Ok(None);
        };
        // Walking on from where a step ends takes the same steps again only
        // when it ends in the collection it started from.
        if limit > 1 && end.as_str() != first.schema.as_str() {
            return Ok(None);
        }
        // Every starting row has to be a stored row of that collection.
        let mut starts = Vec::with_capacity(documents.len());
        for document in documents {
            let own_id = matches!(
                document.fields.get("id"),
                Some(Value::String(id)) if &**id == document.id.as_str()
            );
            if document.schema != first.schema || !own_id {
                return Ok(None);
            }
            let Some(row) = self.store.object_ref_of(&document.schema, &document.id)? else {
                return Ok(None);
            };
            starts.push(row);
        }

        // Every row reached, and where it was reached from: a starting row,
        // or an earlier row reached. The last step's rows are at the end.
        let mut reached: Vec<(crate::document::ObjRef, Came)> = Vec::new();
        let mut depths: Vec<i64> = Vec::new();
        let mut seen = HashSet::new();
        let mut frontier: Vec<(crate::document::ObjRef, Came)> = starts
            .iter()
            .enumerate()
            .map(|(start, row)| (*row, Came::Start(start)))
            .collect();
        let mut steps = 0u64;
        while steps < limit && !frontier.is_empty() {
            steps += 1;
            // The rows one step leads to, each with its place in the
            // frontier.
            let mut found: Vec<(crate::document::ObjRef, usize)> = frontier
                .iter()
                .enumerate()
                .map(|(place, (row, _))| (*row, place))
                .collect();
            for (number, hop) in hops.iter().enumerate() {
                let rows: Vec<_> = found.iter().map(|(row, _)| *row).collect();
                found = match hop {
                    Hop::Referrers { source, field } => {
                        let Some(referrers) =
                            self.store.walk_referrers(&rows, source, field.as_deref())?
                        else {
                            return Ok(None);
                        };
                        referrers
                            .into_iter()
                            .zip(&found)
                            .flat_map(|(rows, (_, place))| {
                                rows.into_iter().map(|row| (row, *place))
                            })
                            .collect()
                    }
                    Hop::Reference(field) => {
                        let Some(targets) = self.store.walk_references(&rows, field)? else {
                            return Ok(None);
                        };
                        // A starting row is taken as it was handed in. One
                        // cut down, or given another row to refer to since
                        // it was read, is left to the other route.
                        if steps == 1 && number == 0 {
                            for (document, target) in documents.iter().zip(&targets) {
                                let agrees = match document.fields.get(field) {
                                    None | Some(Value::Null) => target.is_none(),
                                    Some(Value::Reference(held)) => Some(*held) == *target,
                                    Some(_) => false,
                                };
                                if !agrees {
                                    return Ok(None);
                                }
                            }
                        }
                        targets
                            .into_iter()
                            .zip(&found)
                            .filter_map(|(target, (_, place))| Some((target?, *place)))
                            .collect()
                    }
                };
            }
            let mut next = Vec::new();
            for (row, place) in found {
                let came = frontier[place].1;
                if every {
                    // A route does not pass through a row twice.
                    let (mut at, mut passed) = (came, false);
                    loop {
                        match at {
                            Came::Start(start) => {
                                passed |= starts[start] == row;
                                break;
                            }
                            Came::Row(index) => {
                                passed |= reached[index].0 == row;
                                at = reached[index].1;
                            }
                        }
                        if passed {
                            break;
                        }
                    }
                    if passed {
                        continue;
                    }
                    if reached.len() >= MOST_ROUTES {
                        return Err(too_many_routes());
                    }
                } else if !seen.insert(row) {
                    continue;
                }
                next.push((row, Came::Row(reached.len())));
                reached.push((row, came));
                depths.push(steps as i64);
            }
            frontier = next;
        }

        // A question about how many rows were reached, or how deep, is
        // answered without reading any of them.
        if let Some((step, asked)) = answer {
            // Of the rows related to those reached, only how many there are
            // is asked: the index says that without reading any.
            if let Some(step) = step {
                let Some((hops, _)) = self.walk_hops(&end, &step.path)? else {
                    return Ok(None);
                };
                let [hop] = hops.as_slice() else {
                    return Ok(None);
                };
                let rows: Vec<_> = reached.iter().map(|(row, _)| *row).collect();
                let related = match hop {
                    Hop::Referrers { source, field } => self
                        .store
                        .walk_referrers(&rows, source, field.as_deref())?
                        .map(|referrers| referrers.iter().map(Vec::len).sum::<usize>()),
                    Hop::Reference(field) => self
                        .store
                        .walk_references(&rows, field)?
                        .map(|targets| targets.iter().flatten().count()),
                };
                let Some(related) = related else {
                    return Ok(None);
                };
                return match asked {
                    Operation::Count => Ok(Some(Self::count_result(related))),
                    _ => {
                        let any = (related > 0).then(|| {
                            Document::with_id(String::new(), String::new(), Default::default())
                        });
                        self.apply_operation(any.into_iter().collect(), asked, &first.schema)
                            .map(Some)
                    }
                };
            }
            let depth = match asked {
                Operation::Count => return Ok(Some(Self::count_result(reached.len()))),
                Operation::Min(_) => depths.first(),
                _ => depths.last(),
            };
            // Rows are reached in order of depth, so one row holding the
            // end asked about answers as all of them would.
            let deepest = depth.map(|depth| {
                let fields = crate::document::Fields::from_iter([(
                    WALK_DEPTH_FIELD.to_string(),
                    Value::Integer(*depth),
                )]);
                Document::with_id(String::new(), end, fields)
            });
            return self
                .apply_operation(deepest.into_iter().collect(), asked, &first.schema)
                .map(Some);
        }

        // Each row is read once, however many routes reach it.
        let mut places = HashMap::with_capacity(reached.len());
        let mut unique = Vec::new();
        for (row, _) in &reached {
            places.entry(*row).or_insert_with(|| {
                unique.push(*row);
                unique.len() - 1
            });
        }
        let Some(rows) = self.store.walk_rows(&unique, wanted)? else {
            return Ok(None);
        };
        let mut result: Vec<Document> = Vec::with_capacity(reached.len());
        for ((row, came), depth) in reached.iter().zip(depths) {
            let mut document = rows[places[row]].clone();
            let from = match came {
                Came::Start(start) => &documents[*start],
                Came::Row(index) => &result[*index],
            };
            if let Some(origin) = from.fields.get(ORIGIN_FIELD) {
                document.fields.insert(ORIGIN_FIELD.to_string(), origin.clone());
            }
            if paths {
                let way = walk_way(from, Vec::new(), &document, on_path.as_deref_mut());
                document.fields.insert(WALK_PATH_FIELD.to_string(), way);
            }
            document
                .fields
                .insert(WALK_DEPTH_FIELD.to_string(), Value::Integer(depth));
            result.push(document);
        }
        Ok(Some(result))
    }

    /// A walk taken with what follows it in view, when it can go by
    /// reference. With the rows comes how many of the operations after the
    /// walk they already stand for.
    ///
    /// When what follows only asks how many rows there are, or how deep,
    /// none is read: `count()`, `exists()`, `max(._depth)` or `min(._depth)`
    /// of the walk, or `count()` or `exists()` of the rows related to those
    /// it reaches. When what follows reads only some fields, the rows, and
    /// the entries of their path, hold only those.
    fn walk_ahead(
        &self,
        documents: &[Document],
        operations: &[Operation],
        collection: &str,
    ) -> OQLResult<Option<(Vec<Document>, usize)>> {
        let [Operation::Walk { path, depth, every, paths }, after @ ..] = operations else {
            return Ok(None);
        };
        if !WALK_BY_REFERENCE.with(std::cell::Cell::get) {
            return Ok(None);
        }
        let question = match after {
            _ if *paths => None,
            [Operation::Step(step), asked @ (Operation::Count | Operation::Exists), ..] => {
                Some((Some(step), asked))
            }
            [asked @ (Operation::Count | Operation::Exists), ..] => Some((None, asked)),
            [asked @ (Operation::Min(field) | Operation::Max(field)), ..]
                if matches!(field.path.as_slice(), [name] if name == WALK_DEPTH_FIELD) =>
            {
                Some((None, asked))
            }
            _ => None,
        };
        let limit = |executor: &Self| match depth {
            Some(depth) => executor.evaluate_row_count("walk", depth),
            None => Ok(u64::MAX),
        };
        if let Some((step, _)) = question {
            let limit = limit(self)?;
            let answer = self.walk_by_reference(
                documents, &path.path, limit, None, *every, false, question, None,
            )?;
            if let Some(answer) = answer {
                WALKS_ANSWERED_RUN.with(|run| run.set(run.get() + 1));
                WALKS_BY_REFERENCE_RUN.with(|run| run.set(run.get() + 1));
                return Ok(Some((answer, 1 + usize::from(step.is_some()))));
            }
        }
        let Some(mut wanted) = self.fields_read_by_operations(collection, after) else {
            return Ok(None);
        };
        wanted.extend(path.path.iter().cloned());
        wanted.push("id".to_string());
        let mut on_path = if *paths {
            let Some(read) = walk_path_fields_read(after) else {
                return Ok(None);
            };
            wanted.extend(read.iter().cloned());
            Some(KeptOnPath {
                names: read,
                projection: None,
            })
        } else {
            None
        };
        let limit = limit(self)?;
        let rows = self.walk_by_reference(
            documents,
            &path.path,
            limit,
            Some(&wanted),
            *every,
            *paths,
            None,
            on_path.as_mut(),
        )?;
        Ok(rows.map(|rows| {
            WALKS_NARROWED_RUN.with(|run| run.set(run.get() + 1));
            WALKS_BY_REFERENCE_RUN.with(|run| run.set(run.get() + 1));
            (rows, 0)
        }))
    }

    /// `name in collection`: every row, once for each member of the
    /// collection as it stands for that row, with the member kept on the
    /// row under the name. A row with no member is dropped, or kept once
    /// with nothing under the name when the capture is `optional`. Rows
    /// keep their order, and each row's members theirs.
    ///
    /// A member that is a stored row is kept as a reference to it, so a
    /// path from the name reads it, follows its references and finds the
    /// rows that refer to it, as a path through any reference does. What a
    /// walk noted on it is kept beside the reference. Anything else is
    /// kept as it is: an object of a list, a row a `select` shaped, a
    /// plain value.
    fn apply_capture(
        &self,
        documents: Vec<Document>,
        name: &str,
        source: &Expression,
        optional: bool,
        stored: bool,
    ) -> OQLResult<Vec<Document>> {
        let field = crate::parser::capture_field(name);
        let mut combined = Vec::new();
        // A collection that reads nothing of an earlier capture is the
        // same for every combination of one starting row, and those stand
        // together. It is worked out for the first and kept for the rest.
        let once = stored
            && serde_json::to_string(source).is_ok_and(|text| !text.contains(crate::parser::CAPTURE_PREFIX));
        let mut held: Option<(String, Vec<Document>, bool)> = None;
        for document in documents {
            within_budget(combined.len())?;
            let (members, whole) = match &held {
                Some((id, members, whole)) if once && *id == document.id => (members.clone(), *whole),
                _ => {
                    let (members, whole) = self.capture_members(&document, source)?;
                    if once {
                        held = Some((document.id.clone(), members.clone(), whole));
                    }
                    (members, whole)
                }
            };
            // `name? in ..`: a row with no member is kept, once, and the
            // name is null: every path from it reads as absent.
            if optional && members.is_empty() {
                let mut row = document;
                row.fields.insert(field.clone(), Value::Null);
                combined.push(row);
                continue;
            }
            for member in members {
                let mut row = document.clone();
                for note in crate::parser::CAPTURE_NOTES {
                    if let Some(noted) = member.fields.get(note) {
                        row.fields
                            .insert(crate::parser::capture_note_field(&field, note), noted.clone());
                    }
                }
                let reference = match whole && !member.fields.contains_key(SCALAR_ROW_FIELD) {
                    true if self.schema_of(&member.schema)?.is_some() => {
                        self.store.object_ref_of(&member.schema, &member.id)?
                    }
                    _ => None,
                };
                let kept = match (reference, member.fields.get(SCALAR_ROW_FIELD)) {
                    (Some(reference), _) => Value::Reference(reference),
                    (None, Some(scalar)) => scalar.clone(),
                    (None, None) if whole => Self::row_as_value(&member),
                    (None, None) => Value::Object(member.fields),
                };
                row.fields.insert(field.clone(), kept);
                combined.push(row);
            }
        }
        Ok(combined)
    }

    /// Whether a block whose conditions were arranged must have its
    /// starting rows put back in the order a scan gives them. As written,
    /// nothing stood before its first capture, so its rows came from a
    /// scan, by id. Arranged, conditions stand there, and an index that
    /// serves them gives rows in the index's order.
    fn starts_in_scan_order(written: &OQLQuery, planned: &OQLQuery) -> bool {
        let first = |query: &OQLQuery| {
            query
                .operations
                .iter()
                .position(|operation| matches!(operation, Operation::Capture { .. }))
        };
        first(written) == Some(0) && first(planned).is_some_and(|at| at > 0)
    }

    /// Whether the rows these operations leave are still the collection's
    /// own stored rows, each with its id, however many captures have
    /// multiplied them.
    fn rows_are_stored(operations: &[Operation]) -> bool {
        operations.iter().all(|operation| {
            matches!(
                operation,
                Operation::Where(_)
                    | Operation::Sort(_)
                    | Operation::Limit(_)
                    | Operation::LimitExpr(_)
                    | Operation::Offset(_)
                    | Operation::OffsetExpr(_)
                    | Operation::Capture { .. }
            )
        })
    }

    /// A block's captures and the filters among them, arranged to do less
    /// work for the same answer in the same order. `None` when there is
    /// nothing to arrange.
    ///
    /// Captures stay in the order written, since a later one may read an
    /// earlier one and the order of the answer follows theirs. What moves
    /// is each condition:
    ///
    /// - A filter's conditions that must all hold are taken apart, and
    ///   each goes straight after the last capture it reads. A condition
    ///   that reads none goes ahead of the first capture, where it joins
    ///   the read of the starting rows and an index may serve it.
    /// - A condition on a row captured from a whole collection, or from a
    ///   query on one, becomes a filter of that collection: `p in people`
    ///   with `p.id == owner` reads the one person, not every person for
    ///   every row.
    ///
    /// A filter never reorders rows, so the answer is as it was.
    fn plan_captures(&self, query: &OQLQuery) -> OQLResult<Option<OQLQuery>> {
        if !CAPTURE_PLANNING.with(|flag| flag.get()) {
            return Ok(None);
        }
        let operations = &query.operations;
        let Some(at) = operations
            .iter()
            .position(|operation| matches!(operation, Operation::Capture { .. }))
        else {
            return Ok(None);
        };
        let end = at
            + operations[at..]
                .iter()
                .take_while(|operation| matches!(operation, Operation::Capture { .. } | Operation::Where(_)))
                .count();
        fn conjuncts(condition: &Condition, parts: &mut Vec<Condition>) {
            match condition {
                Condition::And(left, right) => {
                    conjuncts(left, parts);
                    conjuncts(right, parts);
                }
                other => parts.push(other.clone()),
            }
        }
        // Ahead of the first capture, and the captures with their filters.
        let mut lifted: Vec<Operation> = Vec::new();
        let mut arranged: Vec<Operation> = Vec::new();
        // Nothing moves to before a condition that must stay where it is.
        let mut fixed = 0;
        for operation in &operations[at..end] {
            let Operation::Where(block) = operation else {
                arranged.push(operation.clone());
                continue;
            };
            let mut parts = Vec::new();
            conjuncts(&block.condition, &mut parts);
            for part in parts {
                let filter = Operation::Where(WhereBlock { condition: part });
                let Operation::Where(WhereBlock { condition: part }) = &filter else { unreachable!() };
                match Self::captures_read(part) {
                    // It depends on the rows around a row, so it stays.
                    None => {
                        arranged.push(filter);
                        fixed = arranged.len();
                    }
                    // Ahead of the first capture only when nothing is
                    // written there: the read of the starting rows is then
                    // a scan, whose order can be given back (see
                    // `starts_in_scan_order`). Joined to a read that is
                    // already filtered, it could change which index serves
                    // that read, and so the order of the rows.
                    Some(names) if names.is_empty() && fixed == 0 && at == 0 => lifted.push(filter),
                    Some(names) => {
                        let after = arranged
                            .iter()
                            .rposition(|operation| {
                                matches!(operation, Operation::Capture { name, .. } if names.contains(name))
                            })
                            // A condition on the block's row alone goes
                            // straight after the first capture.
                            .map_or(1, |capture| capture + 1);
                        let mut place = after.max(fixed);
                        while matches!(arranged.get(place), Some(Operation::Where(_))) {
                            place += 1;
                        }
                        arranged.insert(place, filter);
                    }
                }
            }
        }

        // A condition on a captured row filters the collection it is
        // captured from. Only when that collection can be told now: the
        // names the condition reads of the row are checked against it
        // here, since a filter inside the collection may leave no row to
        // check them against later.
        let schema = self.schema_of(&query.collection)?;
        let mut known: HashMap<String, String> = HashMap::new();
        let mut position = 0;
        while position < arranged.len() {
            let Operation::Capture { name, source, optional } = &arranged[position] else {
                position += 1;
                continue;
            };
            let members = self.captured_collection(&query.collection, source, &known)?;
            if let Some(members) = &members {
                known.insert(name.clone(), members.clone());
            }
            let (Some(members), false) = (members, *optional) else {
                position += 1;
                continue;
            };
            let name = name.clone();
            // The collection as something a filter can be added to: a
            // query on a whole collection, or a path with its operations.
            // Its rows must still be whole rows when the filter is asked.
            let whole = |operations: &[Operation]| {
                operations.iter().all(|operation| {
                    matches!(
                        operation,
                        Operation::Where(_)
                            | Operation::Sort(_)
                            | Operation::Limit(_)
                            | Operation::LimitExpr(_)
                            | Operation::Offset(_)
                            | Operation::OffsetExpr(_)
                            | Operation::Distinct
                            | Operation::Step(_)
                            | Operation::Walk { .. }
                    )
                })
            };
            let (from, mut filters): (Option<Expression>, Vec<Operation>) = match source {
                Expression::Identifier(collection)
                    if CallFrame::value(collection).is_none()
                        && !schema.as_ref().is_some_and(|schema| schema.fields.contains_key(collection))
                        && self.schema_of(collection)?.is_some() =>
                {
                    (None, Vec::new())
                }
                Expression::QueryExpression { query }
                    if query.operations.iter().all(|operation| matches!(operation, Operation::Where(_))) =>
                {
                    (None, query.operations.clone())
                }
                Expression::FieldAccess(path) if !path.path.is_empty() => (Some(source.clone()), Vec::new()),
                Expression::CollectionExpression { source: path, operations }
                    if matches!(path.as_ref(), Expression::FieldAccess(path) if !path.path.is_empty())
                        && whole(operations) =>
                {
                    (Some(path.as_ref().clone()), operations.clone())
                }
                _ => {
                    position += 1;
                    continue;
                }
            };
            let collection = match source {
                Expression::Identifier(collection) => collection.clone(),
                Expression::QueryExpression { query } => query.collection.clone(),
                _ => String::new(),
            };
            // What a walk noted on a row is a field of it while it is
            // still in the walk's hands.
            let noted = filters.iter().any(|operation| matches!(operation, Operation::Walk { .. }));
            let mut next = position + 1;
            let mut filtered = false;
            while let Some(Operation::Where(block)) = arranged.get(next) {
                if Self::captures_read(&block.condition).is_none() {
                    break;
                }
                match Self::condition_of_member(&block.condition, &name, &query.collection, schema.as_deref(), noted) {
                    Some(condition) => {
                        let mut names = Vec::new();
                        if let Ok(tree) = serde_json::to_value(&block.condition) {
                            Self::names_read_of(&tree, &crate::parser::capture_field(&name), &mut names);
                        }
                        self.check_names_of(&name, &members, &names)?;
                        filters.push(Operation::Where(WhereBlock { condition }));
                        arranged.remove(next);
                        filtered = true;
                    }
                    None => next += 1,
                }
            }
            if filtered {
                arranged[position] = Operation::Capture {
                    name,
                    source: match from {
                        Some(path) => Expression::CollectionExpression { source: Box::new(path), operations: filters },
                        None => Expression::QueryExpression { query: OQLQuery { collection, operations: filters, ..Default::default() } },
                    },
                    optional: false,
                };
            }
            position += 1;
        }

        let mut planned = operations[..at].to_vec();
        planned.extend(lifted);
        planned.extend(arranged);
        planned.extend_from_slice(&operations[end..]);
        Ok((planned != *operations).then(|| OQLQuery {
            collection: query.collection.clone(),
            operations: planned, ..Default::default()
        }))
    }

    /// The captured names a condition reads. `None` when the condition
    /// depends on more than its own row, and so on which rows are there
    /// when it is asked: an aggregate, or a function of a row's position.
    fn captures_read(condition: &Condition) -> Option<Vec<String>> {
        fn read(node: &serde_json::Value, names: &mut Vec<String>) -> bool {
            match node {
                serde_json::Value::String(text) => {
                    if let Some(rest) = text.strip_prefix(crate::parser::CAPTURE_PREFIX) {
                        let name = rest.split(':').next().unwrap_or(rest).to_string();
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                    true
                }
                serde_json::Value::Object(fields) => {
                    if let Some(name) = fields
                        .get("FunctionCall")
                        .and_then(|call| call.get("name"))
                        .and_then(|name| name.as_str())
                    {
                        if QueryExecutor::<crate::storage::RustStore>::moves_with_rows(name) {
                            return false;
                        }
                    }
                    fields.values().all(|value| read(value, names))
                }
                serde_json::Value::Array(items) => items.iter().all(|value| read(value, names)),
                _ => true,
            }
        }
        let mut names = Vec::new();
        let tree = serde_json::to_value(condition).ok()?;
        read(&tree, &mut names).then_some(names)
    }

    /// Whether a function's answer for a row depends on the rows around it.
    fn moves_with_rows(name: &str) -> bool {
        Self::is_aggregate_name(name)
            || WindowFrame::is_position_function(name)
            || name == crate::parser::LOCAL_VALUE
    }

    /// A condition on the row captured as `name`, written as a filter of
    /// the collection it is captured from: what was `p.id` is `.id`, and
    /// what was read of the block's row is read of it by the name of its
    /// collection, as in any nested query. `None` when the condition
    /// cannot be said that way.
    fn condition_of_member(
        condition: &Condition,
        name: &str,
        root: &str,
        schema: Option<&Schema>,
        noted: bool,
    ) -> Option<Condition> {
        let field = crate::parser::capture_field(name);
        fn expression(
            node: &Expression,
            field: &str,
            root: &str,
            schema: Option<&Schema>,
            noted: bool,
            met: &mut bool,
        ) -> Option<Expression> {
            let mut inner = |node: &Expression| expression(node, field, root, schema, noted, met);
            Some(match node {
                Expression::Literal(_) => node.clone(),
                Expression::FieldAccess(access) => {
                    let first = access.path.first()?;
                    if first == field {
                        // The row itself has no spelling inside its own filter.
                        if access.path.len() == 1 {
                            return None;
                        }
                        *met = true;
                        Expression::FieldAccess(FieldAccess { path: access.path[1..].to_vec() })
                    } else if first.starts_with(field) && first[field.len()..].starts_with(':') {
                        // What a walk noted is a field of the row only
                        // while the walk still holds it.
                        if !noted {
                            return None;
                        }
                        *met = true;
                        let mut path = vec![first[field.len() + 1..].to_string()];
                        path.extend_from_slice(&access.path[1..]);
                        Expression::FieldAccess(FieldAccess { path })
                    } else {
                        access.path.iter().fold(Expression::Identifier(root.to_string()), |base, name| {
                            Expression::ChainedAccess { base: Box::new(base), field: name.clone() }
                        })
                    }
                }
                // A bare word is a field of the block's row when its
                // collection declares one; anything else is left unmoved.
                Expression::Identifier(word) if word.starts_with('$') => node.clone(),
                Expression::Identifier(word) => {
                    if word == root || !schema?.fields.contains_key(word) {
                        return None;
                    }
                    Expression::ChainedAccess {
                        base: Box::new(Expression::Identifier(root.to_string())),
                        field: word.clone(),
                    }
                }
                Expression::ChainedAccess { base, field: last } => {
                    let mut from = base.as_ref();
                    while let Expression::ChainedAccess { base, .. } = from {
                        from = base.as_ref();
                    }
                    match from {
                        // Already read of the block's row by name.
                        Expression::Identifier(word) if word == root => node.clone(),
                        Expression::Identifier(_) => return None,
                        _ => Expression::ChainedAccess { base: Box::new(inner(base)?), field: last.clone() },
                    }
                }
                Expression::BinaryOp { left, operator, right } => Expression::BinaryOp {
                    left: Box::new(inner(left)?),
                    operator: operator.clone(),
                    right: Box::new(inner(right)?),
                },
                Expression::LogicalAnd(left, right) => {
                    Expression::LogicalAnd(Box::new(inner(left)?), Box::new(inner(right)?))
                }
                Expression::LogicalOr(left, right) => {
                    Expression::LogicalOr(Box::new(inner(left)?), Box::new(inner(right)?))
                }
                Expression::LogicalNot(only) => Expression::LogicalNot(Box::new(inner(only)?)),
                Expression::ArrayLiteral(items) => {
                    Expression::ArrayLiteral(items.iter().map(&mut inner).collect::<Option<_>>()?)
                }
                Expression::FunctionCall { name, args } => Expression::FunctionCall {
                    name: name.clone(),
                    args: args.iter().map(&mut inner).collect::<Option<_>>()?,
                },
                _ => return None,
            })
        }
        fn rewritten(
            node: &Condition,
            field: &str,
            root: &str,
            schema: Option<&Schema>,
            noted: bool,
            met: &mut bool,
        ) -> Option<Condition> {
            Some(match node {
                Condition::Comparison { left, operator, right } => Condition::Comparison {
                    left: expression(left, field, root, schema, noted, met)?,
                    operator: operator.clone(),
                    right: expression(right, field, root, schema, noted, met)?,
                },
                Condition::And(left, right) => Condition::And(
                    Box::new(rewritten(left, field, root, schema, noted, met)?),
                    Box::new(rewritten(right, field, root, schema, noted, met)?),
                ),
                Condition::Or(left, right) => Condition::Or(
                    Box::new(rewritten(left, field, root, schema, noted, met)?),
                    Box::new(rewritten(right, field, root, schema, noted, met)?),
                ),
                Condition::Not(only) => {
                    Condition::Not(Box::new(rewritten(only, field, root, schema, noted, met)?))
                }
            })
        }
        let mut met = false;
        let condition = rewritten(condition, &field, root, schema, noted, &mut met)?;
        met.then_some(condition)
    }

    /// The collection a path of references and relationships leads to
    /// from a row of `start`, with each step as it is taken backwards.
    /// `None` when a step is not one reference to follow or one field to
    /// come back along: a list, an embedded object, an undeclared name.
    fn collection_by_path(&self, start: &str, path: &[String]) -> OQLResult<Option<(String, Vec<BackStep>)>> {
        let single = |declared: Option<&FieldType>| {
            let mut declared = declared;
            while let Some(FieldType::Optional(inner)) = declared {
                declared = Some(inner);
            }
            match declared {
                Some(FieldType::Reference(reference)) => Some(reference.target_schema.clone()),
                _ => None,
            }
        };
        let mut collection = start.to_string();
        let mut way = Vec::with_capacity(path.len());
        for name in path {
            let Some(schema) = self.schema_of(&collection)? else {
                return Ok(None);
            };
            if schema.fields.contains_key(name) {
                let Some(target) = single(schema.fields.get(name)) else {
                    return Ok(None);
                };
                way.push(BackStep::Holders {
                    source: collection.clone(),
                    field: name.clone(),
                    target: target.clone(),
                });
                collection = target;
                continue;
            }
            let ReverseRelationship::Declared { source, field } = self.reverse_relationship(&collection, name)? else {
                return Ok(None);
            };
            let Some(holder) = self.schema_of(&source)? else {
                return Ok(None);
            };
            // Reached by the referring collection's name: the one field
            // of it that refers here.
            let field = match field {
                Some(field) => field,
                None => {
                    let mut fields = holder
                        .fields
                        .iter()
                        .filter(|(_, declared)| single(Some(*declared)).as_deref() == Some(collection.as_str()))
                        .map(|(field, _)| field.clone());
                    match (fields.next(), fields.next()) {
                        (Some(field), None) => field,
                        _ => return Ok(None),
                    }
                }
            };
            if single(holder.fields.get(&field)).as_deref() != Some(collection.as_str()) {
                return Ok(None);
            }
            way.push(BackStep::Along { field });
            collection = source;
        }
        Ok(self.schema_of(&collection)?.is_some().then_some((collection, way)))
    }

    /// The collection whose rows a capture names, when its collection is
    /// written so that this can be told before it runs. `known` are the
    /// captures before it.
    fn captured_collection(
        &self,
        root: &str,
        source: &Expression,
        known: &HashMap<String, String>,
    ) -> OQLResult<Option<String>> {
        let from_path = |path: &[String]| -> OQLResult<Option<String>> {
            let Some(first) = path.first() else {
                return Ok(None);
            };
            let (start, rest) = match first.strip_prefix(crate::parser::CAPTURE_PREFIX) {
                Some(capture) => match known.get(capture) {
                    Some(collection) => (collection.as_str(), &path[1..]),
                    None => return Ok(None),
                },
                None => (root, path),
            };
            Ok(self.collection_by_path(start, rest)?.map(|(collection, _)| collection))
        };
        match source {
            Expression::Identifier(collection) => Ok(self.schema_of(collection)?.map(|_| collection.clone())),
            Expression::QueryExpression { query } => {
                Ok(self.schema_of(&query.collection)?.map(|_| query.collection.clone()))
            }
            Expression::FieldAccess(path) => from_path(&path.path),
            Expression::CollectionExpression { source, operations } => {
                let Expression::FieldAccess(path) = source.as_ref() else {
                    return Ok(None);
                };
                let Some(mut collection) = from_path(&path.path)? else {
                    return Ok(None);
                };
                for operation in operations {
                    let onward = match operation {
                        Operation::Step(step) => &step.path,
                        Operation::Walk { path, .. } => &path.path,
                        _ => continue,
                    };
                    match self.collection_by_path(&collection, onward)? {
                        Some((reached, _)) => collection = reached,
                        None => return Ok(None),
                    }
                }
                Ok(Some(collection))
            }
            _ => Ok(None),
        }
    }

    /// Refuse a name read of the row captured as `name` that `collection`
    /// does not have.
    fn check_names_of(&self, name: &str, collection: &str, names: &[String]) -> OQLResult<()> {
        let Some(schema) = self.schema_of(collection)? else {
            return Ok(());
        };
        for read in names {
            if schema.fields.contains_key(read)
                || read.starts_with('_')
                || read == "*"
                || DocumentSystemField::from_name(read).is_some()
                || self.is_relationship(collection, read)?
            {
                continue;
            }
            return Err(OQLError::SchemaValidation {
                message: format!(
                    "'{name}' is a row of '{collection}', which has no field '{read}', and no \
                     collection named '{read}' references it"
                ),
            });
        }
        Ok(())
    }

    /// The first name after a captured row's own, wherever `node` reads
    /// one: as a path from the row in hand, or inside a nested query,
    /// where the row in hand is named by its collection.
    fn names_read_of(node: &serde_json::Value, field: &str, names: &mut Vec<String>) {
        match node {
            serde_json::Value::Object(fields) => {
                if let Some(path) = fields
                    .get("FieldAccess")
                    .and_then(|access| access.get("path"))
                    .and_then(|path| path.as_array())
                {
                    if path.first().and_then(|first| first.as_str()) == Some(field) {
                        names.extend(path.get(1).and_then(|next| next.as_str()).map(str::to_string));
                    }
                }
                if let Some(access) = fields.get("ChainedAccess") {
                    let from = access.get("base").and_then(|base| base.get("ChainedAccess"));
                    if from.and_then(|from| from.get("field")).and_then(|name| name.as_str()) == Some(field) {
                        names.extend(access.get("field").and_then(|next| next.as_str()).map(str::to_string));
                    }
                }
                fields.values().for_each(|value| Self::names_read_of(value, field, names));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|value| Self::names_read_of(value, field, names)),
            _ => {}
        }
    }

    /// What follows the capture of `name` in a block as it was written.
    fn written_after<'a>(written: &'a OQLQuery, name: &str) -> &'a [Operation] {
        let at = written
            .operations
            .iter()
            .position(|operation| matches!(operation, Operation::Capture { name: captured, .. } if captured == name));
        match at {
            Some(at) => &written.operations[at + 1..],
            None => &[],
        }
    }

    /// The rows a block starts from, found from the other end: when its
    /// first capture is over a path and a condition on the captured row
    /// leaves only a few rows of that row's collection, those few are read
    /// first and the path is followed back from them. A block that asks
    /// for the tasks one named task blocks then reads that task and its
    /// links, not every task.
    ///
    /// Only the starting rows change, and only by leaving out rows the
    /// first capture would have found no member for. They are given in the
    /// order a scan gives them, so the block's answer and its order are as
    /// written. `None` when the block is not of this shape, or too many
    /// rows pass the condition for this to be the cheaper end.
    fn rows_reached_back(&self, query: &OQLQuery, at: usize) -> OQLResult<Option<ReachedBack>> {
        /// Past this many rows at the captured end, start as written.
        const FEW: usize = 64;
        if !CAPTURE_PLANNING.with(|flag| flag.get()) {
            return Ok(None);
        }
        let (before, after) = query.operations.split_at(at);
        if !before.iter().all(|operation| matches!(operation, Operation::Where(_))) {
            return Ok(None);
        }
        /// How a capture over a plain path is reached: from the block's
        /// row or from an earlier capture, by these steps.
        struct Link {
            from: Option<String>,
            way: Vec<BackStep>,
            optional: bool,
        }
        let mut known: HashMap<String, String> = HashMap::new();
        let mut links: HashMap<String, Link> = HashMap::new();
        // The capture that leaves the fewest starting rows, with its read,
        // the rows it found, the way back and how many rows are expected.
        #[allow(clippy::type_complexity)]
        let mut best: Option<(String, OQLQuery, Vec<Document>, Vec<BackStep>, Option<f64>)> = None;
        for operation in after {
            let (name, source, optional) = match operation {
                Operation::Capture { name, source, optional } => (name, source, *optional),
                Operation::Where(_) => continue,
                // Past anything else, fewer starting rows could change
                // which rows it keeps.
                _ => break,
            };
            let Some(members) = self.captured_collection(&query.collection, source, &known)? else {
                continue;
            };
            known.insert(name.clone(), members.clone());
            let (path, filters): (&FieldAccess, &[Operation]) = match source {
                Expression::FieldAccess(path) => (path, &[]),
                Expression::CollectionExpression { source, operations }
                    if operations.iter().all(|operation| matches!(operation, Operation::Where(_))) =>
                {
                    match source.as_ref() {
                        Expression::FieldAccess(path) => (path, operations.as_slice()),
                        _ => continue,
                    }
                }
                _ => continue,
            };
            let (from, start, rest) = match path.path.first().and_then(|first| first.strip_prefix(crate::parser::CAPTURE_PREFIX)) {
                Some(capture) => match known.get(capture) {
                    Some(collection) => (Some(capture.to_string()), collection.clone(), &path.path[1..]),
                    None => continue,
                },
                None => (None, query.collection.clone(), path.path.as_slice()),
            };
            let Some((_, way)) = self.collection_by_path(&start, rest)? else {
                continue;
            };
            links.insert(name.clone(), Link { from, way, optional });

            // The conditions that read nothing of the block's row or of
            // another capture hold for a captured row whichever row it was
            // captured for.
            let alone: Vec<Operation> = filters
                .iter()
                .filter(|operation| {
                    !Self::operation_names(operation, &query.collection)
                        && serde_json::to_string(operation).is_ok_and(|text| {
                            !text.contains(crate::parser::CAPTURE_PREFIX)
                                && !text.contains(crate::parser::OUTER_VALUE)
                        })
                })
                .cloned()
                .collect();
            if alone.is_empty() {
                continue;
            }
            // Every step from the block's row to this capture, through the
            // captures it is reached from. A row with no member of any of
            // them is not in the answer, unless one of them is optional.
            let mut chain = Vec::new();
            let mut link = Some(name.as_str());
            let mut whole = true;
            while let Some(capture) = link {
                match links.get(capture) {
                    Some(found) if !found.optional => {
                        chain.push(found);
                        link = found.from.as_deref();
                    }
                    _ => {
                        whole = false;
                        break;
                    }
                }
            }
            if !whole {
                continue;
            }
            let way: Vec<BackStep> = chain.iter().rev().flat_map(|link| link.way.iter().cloned()).collect();

            let reads = OQLQuery { collection: members, operations: alone, ..Default::default() };
            let mut few = reads.clone();
            few.operations.push(Operation::Limit(FEW as u64 + 1));
            let rows = self.execute_query(&few)?;
            if rows.len() > FEW {
                continue;
            }
            // How many starting rows these lead back to, by the sizes of
            // the collections on the way: a row is held by as many rows
            // of a collection as that collection has for each row it
            // refers to. Starting from the captured end is worth it only
            // when it leaves a good deal fewer rows than the collection
            // holds; when it would leave most of them, a scan is cheaper
            // than the way back.
            let expected = self.rows_expected_back(rows.len(), &way)?;
            let all = self.store.collection_len(&query.collection)?.map(|all| all as u64);
            if let (Some(expected), Some(all)) = (expected, all) {
                if expected * 2.0 > all as f64 {
                    continue;
                }
            }
            let better = match (&best, expected) {
                (None, _) => true,
                (Some((_, _, _, _, Some(known))), Some(expected)) => expected < *known,
                (Some((_, _, _, _, None)), Some(_)) => true,
                (Some(_), None) => false,
            };
            if better {
                best = Some((name.clone(), reads, rows, way, expected));
            }
        }
        let Some((name, reads, rows, way, expected)) = best else {
            return Ok(None);
        };
        let way: Vec<&BackStep> = way.iter().collect();
        let Some(mut rows) = self.rows_back_along(rows, &way)? else {
            return Ok(None);
        };
        // As a scan gives them, then through what stands before the first
        // capture.
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        for operation in before {
            rows = self.apply_operation(rows, operation, &query.collection)?;
        }
        let all = self.store.collection_len(&query.collection)?.map(|all| all as u64);
        let expected = expected.zip(all).map(|(expected, all)| (expected.ceil() as u64, all));
        Ok(Some(ReachedBack { rows, name, reads, expected }))
    }

    /// How many rows `found` rows are expected to lead back to along
    /// `way`, by the sizes of the collections it passes. `None` when the
    /// store cannot count one of them.
    fn rows_expected_back(&self, found: usize, way: &[BackStep]) -> OQLResult<Option<f64>> {
        let mut expected = found as f64;
        for step in way.iter().rev() {
            // Back along a reference there is one row. Back to the rows
            // that hold a reference there are, on average, as many as
            // the holding collection has for each row it may refer to.
            if let BackStep::Holders { source, target, .. } = step {
                let (Some(holders), Some(held)) =
                    (self.store.collection_len(source)?, self.store.collection_len(target)?)
                else {
                    return Ok(None);
                };
                if held > 0 {
                    expected *= holders as f64 / held as f64;
                }
            }
        }
        Ok(Some(expected))
    }

    /// The rows that reach `rows` by the steps of `way`, found by taking
    /// the steps backwards. `None` when there are too many to be worth it.
    fn rows_back_along(&self, mut rows: Vec<Document>, way: &[&BackStep]) -> OQLResult<Option<Vec<Document>>> {
        /// Past this many rows on the way back, start as written.
        const MOST_BACK: usize = 20_000;
        for step in way.iter().rev() {
            let mut seen = HashSet::new();
            let mut reached = Vec::new();
            for row in &rows {
                match step {
                    BackStep::Along { field } => {
                        if let Some(Value::Reference(reference)) = row.fields.get(field) {
                            if let Some(target) = self.resolve_objref_target(reference)? {
                                if seen.insert(target.id.clone()) {
                                    reached.push(target);
                                }
                            }
                        }
                    }
                    BackStep::Holders { source, field, .. } => {
                        for holder in self.store.scan_referencing_documents_shared(
                            &row.schema,
                            &row.id,
                            Some(source),
                            Some(field),
                        )? {
                            if seen.insert(holder.id.clone()) {
                                reached.push(holder.as_ref().clone());
                            }
                        }
                    }
                }
                if reached.len() > MOST_BACK {
                    return Ok(None);
                }
            }
            rows = reached;
        }
        Ok(Some(rows))
    }

    /// A name read of a captured row that its collection does not have is
    /// a slip, and would otherwise read as nothing: `b.nmae == "x"` would
    /// quietly match no rows. Checked for a captured row that is a stored
    /// row of a collection with a schema, against what follows the capture.
    fn check_captured_names(&self, rows: &[Document], name: &str, following: &[Operation]) -> OQLResult<()> {
        let field = crate::parser::capture_field(name);
        // The first row that has a member: an optional capture leaves the
        // name empty on the rows that have none.
        let Some(reference) = rows.iter().find_map(|row| match row.fields.get(&field) {
            Some(Value::Reference(reference)) => Some(reference),
            _ => None,
        }) else {
            return Ok(());
        };
        let Some(collection) = self.referenced_document(reference)?.map(|row| row.schema.clone()) else {
            return Ok(());
        };
        let mut names = Vec::new();
        if let Ok(tree) = serde_json::to_value(following) {
            Self::names_read_of(&tree, &field, &mut names);
        }
        self.check_names_of(name, &collection, &names)
    }

    /// The rows a capture's collection holds for one row, and whether they
    /// are whole rows of their collection rather than rows reshaped on the
    /// way.
    fn capture_members(&self, document: &Document, source: &Expression) -> OQLResult<(Vec<Document>, bool)> {
        let reshapes = |operations: &[Operation]| {
            operations.iter().any(|operation| {
                !matches!(
                    operation,
                    Operation::Where(_)
                        | Operation::Sort(_)
                        | Operation::Limit(_)
                        | Operation::LimitExpr(_)
                        | Operation::Offset(_)
                        | Operation::OffsetExpr(_)
                        | Operation::First
                        | Operation::Distinct
                        | Operation::Step(_)
                        | Operation::Walk { .. }
                )
            })
        };
        match source {
            Expression::FieldAccess(path) => Ok((self.path_source_rows(document, &path.path)?.0, true)),
            Expression::CollectionExpression { source: from, operations } => {
                let (rows, scope) = match from.as_ref() {
                    Expression::FieldAccess(path) => (
                        self.path_source_rows(document, &path.path)?.0,
                        path.path.last().cloned().unwrap_or_default(),
                    ),
                    other => {
                        let mut rows = Vec::new();
                        self.push_source_rows(self.evaluate_expression(document, other)?, "", &mut rows)?;
                        (rows.into_iter().map(SourceRow::into_document).collect(), String::new())
                    }
                };
                Ok((
                    self.collection_operation_rows(rows, operations, document, &scope)?,
                    !reshapes(operations),
                ))
            }
            // A query on a collection, with what it reads of this row put
            // in its place.
            Expression::QueryExpression { query } => {
                let query = self.materialize_query_with_scope(query, document)?;
                Ok((self.execute_query(&query)?, !reshapes(&query.operations)))
            }
            // A bare name is a whole collection.
            Expression::Identifier(name)
                if CallFrame::value(name).is_none()
                    && !document.fields.contains_key(name)
                    && self.schema_of(name)?.is_some() =>
            {
                Ok((
                    self.execute_query(&OQLQuery { collection: name.clone(), operations: Vec::new(), ..Default::default() })?,
                    true,
                ))
            }
            other => {
                let mut rows = Vec::new();
                self.push_source_rows(self.evaluate_expression(document, other)?, "", &mut rows)?;
                Ok((rows.into_iter().map(SourceRow::into_document).collect(), false))
            }
        }
    }

    /// `partition_by { keys }`: note on each row which partition it is in.
    /// The next `select` reads the note; nothing else changes.
    fn apply_partition_by(
        &self,
        mut documents: Vec<Document>,
        block: &GroupByBlock,
    ) -> OQLResult<Vec<Document>> {
        // Each row is marked with the number of its partition: the first
        // key met is 0, the next 1. A number costs a row nothing beyond
        // the field; the key itself would be a list held by every row.
        let mut numbers: HashMap<Vec<u8>, i64> = HashMap::new();
        let mut key = Vec::with_capacity(block.fields.len() + block.computed.len());
        for document in &mut documents {
            key.clear();
            for field in &block.fields {
                key.push(Self::canonical_key_value(&self.get_field_value(document, field)?));
            }
            for computed in &block.computed {
                key.push(Self::canonical_key_value(
                    &self.evaluate_expression(document, &computed.expression)?,
                ));
            }
            let encoded = bincode::serialize(&key).map_err(|error| OQLError::Generic {
                message: format!("Failed to encode partition key: {error}"),
            })?;
            let next = numbers.len() as i64;
            let number = *numbers.entry(encoded).or_insert(next);
            // Room for the one field, not for as many again.
            document.fields.reserve_exact(1);
            document
                .fields
                .insert(PARTITION_FIELD.to_string(), Value::Integer(number));
        }
        Ok(documents)
    }

    /// A form of a value in which equal values are identical, for use as a
    /// grouping or deduplication key. OQL equality treats `1` and `1.0` as
    /// one value, so whole floats become integers; objects are ordered by
    /// field name.
    fn canonical_key_value(value: &Value) -> Value {
        match value {
            Value::Float(float)
                if float.fract() == 0.0 && float.abs() < 9_007_199_254_740_992.0 =>
            {
                Value::Integer(*float as i64)
            }
            Value::List(items) => Value::List(items.iter().map(Self::canonical_key_value).collect()),
            Value::Object(fields) => {
                let mut entries: Vec<_> = fields.iter().collect();
                entries.sort_by(|left, right| left.0.cmp(right.0));
                Value::List(
                    entries
                        .into_iter()
                        .flat_map(|(name, value)| {
                            [Value::String(name.clone().into()), Self::canonical_key_value(value)]
                        })
                        .collect(),
                )
            }
            other => other.clone(),
        }
    }

    fn apply_sum_operation(
        &self,
        documents: Vec<Document>,
        field_access: &FieldAccess,
    ) -> OQLResult<Vec<Document>> {
        self.apply_terminal_aggregate(documents, "sum", field_access)
    }

    fn apply_avg_operation(
        &self,
        documents: Vec<Document>,
        field_access: &FieldAccess,
    ) -> OQLResult<Vec<Document>> {
        self.apply_terminal_aggregate(documents, "avg", field_access)
    }

    fn apply_min_operation(
        &self,
        documents: Vec<Document>,
        field_access: &FieldAccess,
    ) -> OQLResult<Vec<Document>> {
        self.apply_terminal_aggregate(documents, "min", field_access)
    }

    fn apply_max_operation(
        &self,
        documents: Vec<Document>,
        field_access: &FieldAccess,
    ) -> OQLResult<Vec<Document>> {
        self.apply_terminal_aggregate(documents, "max", field_access)
    }

    /// Execute aggregation over grouped documents
    fn execute_group_aggregation(
        &self,
        group_doc: &Document,
        function_name: &str,
        input: &AggregateInput,
    ) -> OQLResult<Value> {
        let documents = Self::group_rows(group_doc)?;
        self.aggregate_rows(&documents, function_name, input)
    }

    /// The source rows a group row stands for.
    fn group_rows(group_doc: &Document) -> OQLResult<Arc<Vec<Document>>> {
        match group_doc.get_field("_group_rows") {
            Some(Value::String(key)) => {
                StatementScope::group_rows(key).ok_or_else(|| OQLError::Generic {
                    message: "a group row was used outside the statement that produced it"
                        .to_string(),
                })
            }
            _ => Err(OQLError::Generic {
                message: "Group document missing source rows".to_string(),
            }),
        }
    }

    /// Apply SORT operation to documents
    fn apply_sort_operation(
        &self,
        documents: Vec<Document>,
        sort_block: &SortBlock,
    ) -> OQLResult<Vec<Document>> {
        self.sort_keeping(documents, sort_block, None)
    }

    /// Refuse a sort that calls a function that does not exist. A sort key
    /// that cannot be evaluated for a row counts as null, so that absent
    /// data never fails a sort; a misspelt function would otherwise be
    /// null for every row and the sort would quietly do nothing.
    fn check_sort_functions(&self, sort_block: &SortBlock) -> OQLResult<()> {
        fn unknown<'a>(
            expression: &'a Expression,
            known: &dyn Fn(&str) -> bool,
        ) -> Option<&'a str> {
            let look = |node: &'a Expression| unknown(node, known);
            match expression {
                Expression::FunctionCall { name, args } => {
                    if known(name) {
                        args.iter().find_map(look)
                    } else {
                        Some(name.as_str())
                    }
                }
                Expression::BinaryOp { left, right, .. }
                | Expression::LogicalAnd(left, right)
                | Expression::LogicalOr(left, right) => look(left).or_else(|| look(right)),
                Expression::LogicalNot(inner) => look(inner),
                Expression::IfThenElse { then_expr, else_expr, .. } => {
                    look(then_expr).or_else(|| look(else_expr))
                }
                Expression::ArrayAccess { array, index } => look(array).or_else(|| look(index)),
                Expression::ChainedAccess { base, .. } => look(base),
                _ => None,
            }
        }
        let known = |name: &str| {
            matches!(name, "exists" | "is_null" | "is_missing" | "is_broken_ref")
                || name == crate::parser::LOCAL_VALUE
                || Self::is_aggregate_name(name)
                || WindowFrame::is_position_function(name)
                || self.functions.get_function(name).is_some()
                || self.functions.get_user_function(name).is_some()
        };
        for field in &sort_block.fields {
            if let Some(name) = unknown(&field.expression, &known) {
                return Err(self.unknown_function(name));
            }
        }
        Ok(())
    }

    /// What a row is sorted by: the value of each sort expression, with one
    /// that cannot be evaluated counting as null.
    fn sort_keys(&self, document: &Document, sort_block: &SortBlock) -> Vec<Value> {
        sort_block
            .fields
            .iter()
            .map(|field| {
                self.evaluate_expression(document, &field.expression)
                    .unwrap_or(Value::Null)
            })
            .collect()
    }

    /// The sort's fields, when every key is a field of the row or its id.
    /// `None` when a key is anything else.
    fn plain_sort_fields(sort: &SortBlock) -> Option<Vec<String>> {
        let mut names = Vec::new();
        for field in &sort.fields {
            let Expression::FieldAccess(access) = &field.expression else {
                return None;
            };
            let [name] = access.path.as_slice() else {
                return None;
            };
            match DocumentSystemField::from_name(name) {
                Some(DocumentSystemField::Id) => {}
                Some(_) => return None,
                None if !names.contains(name) => names.push(name.clone()),
                None => {}
            }
        }
        Some(names)
    }

    /// How two rows of a column sort against each other, ascending. A row
    /// without a value sorts as null does against any value.
    fn column_order(column: &crate::storage::Column<'_>, mine: usize, theirs: usize) -> std::cmp::Ordering {
        use crate::storage::{Column, ColumnData};
        use crate::value_semantics::sort_order;
        use std::cmp::Ordering;
        let null = Value::Null;
        match (column.has_value(mine), column.has_value(theirs)) {
            (false, false) => Ordering::Equal,
            (true, true) => match column.data() {
                ColumnData::Integers(values) => values[mine].cmp(&values[theirs]),
                ColumnData::DateTimes(values) => values[mine].cmp(&values[theirs]),
                ColumnData::Strings { offsets, bytes } => {
                    Column::text(offsets, bytes, mine).cmp(Column::text(offsets, bytes, theirs))
                }
                ColumnData::Floats(values) => sort_order(&Value::Float(values[mine]), &Value::Float(values[theirs])),
                ColumnData::Booleans(values) => values[mine].cmp(&values[theirs]),
                ColumnData::References(values) => {
                    sort_order(&Value::Reference(values[mine]), &Value::Reference(values[theirs]))
                }
                // Given only to a search, never to a sort.
                ColumnData::Vectors { .. } => Ordering::Equal,
            },
            (mine_has, _) => {
                // Any value of the column's kind stands for the one that
                // is there.
                let some = match column.data() {
                    ColumnData::Integers(_) => Value::Integer(0),
                    ColumnData::DateTimes(values) => Value::DateTime(values[0]),
                    ColumnData::Strings { .. } => Value::String(String::new().into()),
                    ColumnData::Floats(_) => Value::Float(0.0),
                    ColumnData::Booleans(_) => Value::Boolean(false),
                    ColumnData::References(values) => Value::Reference(values[0]),
                    ColumnData::Vectors { .. } => Value::Vector(Vec::new()),
                };
                match mine_has {
                    true => sort_order(&some, &null),
                    false => sort_order(&null, &some),
                }
            }
        }
    }

    /// The rows a sort keeps when it is cut to a few, without reading the
    /// rest: the keys ahead of the row's id are compared by their columns
    /// to find which rows can be among those kept, and only those rows are
    /// fetched and put in order. `None` when it cannot be done this way.
    fn cut_sort_by_columns(
        &self,
        collection: &str,
        sort: &SortBlock,
        stamp: u64,
        wanted: usize,
        columns: Option<&crate::storage::ColumnBatch>,
    ) -> OQLResult<Option<Vec<Arc<Document>>>> {
        let Some(names) = Self::plain_sort_fields(sort) else {
            return Ok(None);
        };
        // The keys that come before the id, each a field with a column.
        let leading: Vec<&crate::parser::SortField> = sort
            .fields
            .iter()
            .take_while(|field| match &field.expression {
                Expression::FieldAccess(access) => names.contains(&access.path[0]),
                _ => false,
            })
            .collect();
        if leading.is_empty() || wanted == 0 {
            return Ok(None);
        }
        // The columns of the sort's fields, in the order it names them:
        // those in hand, or asked for now.
        let asked;
        let batch = match columns {
            Some(batch) => batch,
            None => {
                asked = match self.store.scan_columns(collection, &names)? {
                    Some(batches) => batches,
                    None => return Ok(None),
                };
                match asked.as_slice() {
                    [batch] => batch,
                    _ => return Ok(None),
                }
            }
        };
        if batch.stamp() != stamp || wanted >= batch.rows() || batch.fields() != names.len() {
            return Ok(None);
        }
        let columns: Vec<(crate::storage::Column<'_>, bool)> = leading
            .iter()
            .filter_map(|field| match &field.expression {
                Expression::FieldAccess(access) => {
                    let at = names.iter().position(|name| *name == access.path[0])?;
                    Some((batch.column(at), matches!(field.direction, crate::parser::SortDirection::Desc)))
                }
                _ => None,
            })
            .collect();
        let compare = |left: &u32, right: &u32| {
            for (column, descending) in &columns {
                let order = Self::column_order(column, *left as usize, *right as usize);
                let order = if *descending { order.reverse() } else { order };
                if order.is_ne() {
                    return order;
                }
            }
            std::cmp::Ordering::Equal
        };
        // The row that would be last of those kept, by the leading keys:
        // every row that does not sort after it may be among them.
        let mut order: Vec<u32> = (0..batch.rows() as u32).collect();
        order.select_nth_unstable_by(wanted - 1, compare);
        let last = order[wanted - 1];
        drop(order);
        let candidates: Vec<u32> = (0..batch.rows() as u32)
            .filter(|row| compare(row, &last).is_le())
            .collect();
        // So many ties that most of the collection is still in the
        // running: nothing is saved.
        if candidates.len() > batch.rows() / 2 {
            return Ok(None);
        }
        COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
        self.store.rows_of_columns(collection, stamp, &candidates)
    }

    /// The positions of `rows` in sorted order, as
    /// [`Self::sorted_positions_of_stored`] gives them, with the keys read
    /// from the sort fields' columns and not from the rows. `places[n]` is
    /// where `rows[n]` is in those columns. `None` when a key is not a
    /// plain field, a field has no column, or the columns are of other
    /// rows than these (`stamp` differs).
    fn sorted_positions_by_columns(
        &self,
        collection: &str,
        sort: &SortBlock,
        stamp: u64,
        rows: &[&Arc<Document>],
        places: &[u32],
        keep: Option<usize>,
    ) -> OQLResult<Option<Vec<usize>>> {
        use crate::storage::Column;
        let Some(names) = Self::plain_sort_fields(sort) else {
            return Ok(None);
        };
        let batches = match names.is_empty() {
            true => Vec::new(),
            false => match self.store.scan_columns(collection, &names)? {
                Some(batches) => batches,
                None => return Ok(None),
            },
        };
        if batches.iter().any(|batch| batch.stamp() != stamp) || batches.len() > 1 {
            return Ok(None);
        }
        // Each key: the row's id, or one of the columns.
        let keys: Vec<Option<Column<'_>>> = sort
            .fields
            .iter()
            .map(|field| match &field.expression {
                Expression::FieldAccess(access) => names
                    .iter()
                    .position(|name| *name == access.path[0])
                    .map(|at| batches[0].column(at)),
                _ => None,
            })
            .collect();
        let compare = |left: &usize, right: &usize| {
            for (field, key) in sort.fields.iter().zip(&keys) {
                let order = match key {
                    None => rows[*left].id.cmp(&rows[*right].id),
                    Some(column) => Self::column_order(column, places[*left] as usize, places[*right] as usize),
                };
                let order = match field.direction {
                    crate::parser::SortDirection::Asc => order,
                    crate::parser::SortDirection::Desc => order.reverse(),
                };
                if order.is_ne() {
                    return order;
                }
            }
            left.cmp(right)
        };
        let mut order: Vec<usize> = (0..rows.len()).collect();
        if let Some(keep) = keep.filter(|keep| *keep < order.len()) {
            if keep == 0 {
                return Ok(Some(Vec::new()));
            }
            order.select_nth_unstable_by(keep - 1, compare);
            order.truncate(keep);
        }
        order.sort_unstable_by(compare);
        COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
        Ok(Some(order))
    }

    /// The first `wanted` rows of a collection sorted first by something of
    /// a row each refers to, `.person.id`, found by going through the rows
    /// referred to in that order and reading only the rows that refer to
    /// each, until enough are in hand. It is what an index on the reference
    /// is for: most of the collection is never read.
    ///
    /// Rows that do not pass the query's filters are left out as they are
    /// read.
    ///
    /// `None` when the sort is not of that kind, when a row might refer to
    /// nothing or to a row that is gone, or when most rows are wanted.
    fn first_through_reference(
        &self,
        collection: &str,
        sort: &SortBlock,
        wanted: usize,
        total: usize,
        passes: &dyn Fn(&Document) -> OQLResult<bool>,
    ) -> OQLResult<Option<Vec<Arc<Document>>>> {
        let Some(first) = sort.fields.first() else {
            return Ok(None);
        };
        let Expression::FieldAccess(FieldAccess { path }) = &first.expression else {
            return Ok(None);
        };
        let [through, field] = path.as_slice() else {
            return Ok(None);
        };
        if wanted.saturating_mul(8) > total {
            return Ok(None);
        }
        let Some(schema) = self.schema_of(collection)? else {
            return Ok(None);
        };
        // Every row must refer to a row that is there.
        let target = match schema.fields.get(through) {
            Some(FieldType::Reference(reference))
                if reference.required
                    && matches!(
                        reference.on_delete,
                        crate::schema::CascadeBehavior::Restrict | crate::schema::CascadeBehavior::Cascade
                    ) =>
            {
                reference.target_schema.clone()
            }
            _ => return Ok(None),
        };
        // Of each row referred to, its id and the value it sorts by. The
        // rows themselves are not kept, and when the store does not hold
        // them all they are read a bounded number at a time.
        let access = FieldAccess { path: vec![field.clone()] };
        let mut referred: Vec<crate::document::DocumentId> = Vec::new();
        let mut keys: Vec<Value> = Vec::new();
        match self.store.scan_documents_shared(&target)? {
            Some(rows) => {
                for row in &rows {
                    referred.push(row.id.clone());
                    keys.push(self.get_field_value(row, &access)?);
                }
            }
            None => {
                let only = [field.clone()];
                let shown = self.store.scan_documents_in_chunks(&target, Some(&only), &mut |rows| {
                    for row in rows {
                        referred.push(row.id.clone());
                        keys.push(self.get_field_value(row, &access)?);
                    }
                    Ok(true)
                })?;
                if shown != Some(true) {
                    return Ok(None);
                }
            }
        }
        let descending = matches!(first.direction, crate::parser::SortDirection::Desc);
        let mut order: Vec<usize> = (0..referred.len()).collect();
        order.sort_by(|left, right| {
            let order = self.compare_values_for_sort(&keys[*left], &keys[*right]);
            if descending { order.reverse() } else { order }
        });
        let mut found: Vec<Arc<Document>> = Vec::new();
        for (position, at) in order.iter().enumerate() {
            // Rows referred to that sort alike are taken together.
            if found.len() >= wanted
                && position > 0
                && self
                    .compare_values_for_sort(&keys[order[position - 1]], &keys[*at])
                    .is_ne()
            {
                break;
            }
            for row in self.store.scan_referencing_documents_shared(
                &target,
                &referred[*at],
                Some(collection),
                Some(through),
            )? {
                if passes(&row)? {
                    found.push(row);
                }
            }
        }
        let rows: Vec<&Arc<Document>> = found.iter().collect();
        let kept = self
            .sorted_positions_of_stored(&rows, sort, Some(wanted))
            .into_iter()
            .map(|position| found[position].clone())
            .collect();
        Ok(Some(kept))
    }

    /// The positions of stored rows in sorted order, as
    /// [`Self::sorted_positions`] gives them. A key that is a field of the
    /// row is lent, not copied, and one read through a reference,
    /// `.person.id`, is read once for each row referred to.
    fn sorted_positions_of_stored(
        &self,
        rows: &[&Arc<Document>],
        sort_block: &SortBlock,
        keep: Option<usize>,
    ) -> Vec<usize> {
        use std::borrow::Cow;
        let read = |row: &Document, field: &crate::parser::SortField| {
            self.evaluate_expression(row, &field.expression)
                .unwrap_or(Value::Null)
        };
        // A key read through a reference, when every row has one: each
        // row's reference, and where the row it refers to stands among all
        // those referred to. Rows are then compared by that place, a whole
        // number, and the value is read once for each row referred to.
        let through: Vec<Option<Vec<u32>>> = sort_block
            .fields
            .iter()
            .map(|field| {
                let Expression::FieldAccess(access) = &field.expression else {
                    return None;
                };
                if access.path.len() != 2 {
                    return None;
                }
                let mut referred: HashMap<&ObjRef, u32> = HashMap::new();
                let mut values: Vec<Value> = Vec::new();
                let mut of_row = Vec::with_capacity(rows.len());
                for row in rows {
                    let Some(Value::Reference(reference)) = row.fields.get(&access.path[0]) else {
                        return None;
                    };
                    let next = values.len() as u32;
                    let known = *referred.entry(reference).or_insert(next);
                    if known == next {
                        values.push(read(row, field));
                    }
                    of_row.push(known);
                }
                // The place of each value among them, equal values sharing one.
                let mut order: Vec<u32> = (0..values.len() as u32).collect();
                order.sort_by(|left, right| {
                    self.compare_values_for_sort(&values[*left as usize], &values[*right as usize])
                });
                let mut place = vec![0u32; values.len()];
                let mut at = 0u32;
                for (position, value) in order.iter().enumerate() {
                    if position > 0
                        && self
                            .compare_values_for_sort(
                                &values[order[position - 1] as usize],
                                &values[*value as usize],
                            )
                            .is_ne()
                    {
                        at += 1;
                    }
                    place[*value as usize] = at;
                }
                Some(of_row.into_iter().map(|known| place[known as usize]).collect())
            })
            .collect();
        // A row's own id is text held beside its fields; it is compared
        // where it is.
        enum Key<'a> {
            Value(Cow<'a, Value>),
            Id(&'a str),
            Place(u32),
        }
        // Each key that is a field of the row is read by its place.
        let readers: Vec<Option<crate::fields::FieldReader>> = sort_block
            .fields
            .iter()
            .map(|field| match &field.expression {
                Expression::FieldAccess(access) => match access.path.as_slice() {
                    [name] if DocumentSystemField::from_name(name).is_none() => {
                        Some(crate::fields::FieldReader::new(name))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        // Every row's keys, one row after another in a single run.
        let width = sort_block.fields.len();
        let mut keys: Vec<Key<'_>> = Vec::with_capacity(rows.len() * width);
        for (position, row) in rows.iter().enumerate() {
            keys.extend(
                sort_block
                    .fields
                    .iter()
                    .zip(&through)
                    .zip(&readers)
                    .map(|((field, places), reader)| {
                        if let Some(places) = places {
                            return Key::Place(places[position]);
                        }
                        if let Some(value) = reader
                            .as_ref()
                            .and_then(|reader| reader.read(&row.fields))
                            .filter(|value| !matches!(value, Value::Reference(_) | Value::GlobalReference(_)))
                        {
                            return Key::Value(Cow::Borrowed(value));
                        }
                        // A field the store keeps for every row comes
                        // before a field of that name; the id is lent.
                        if let Expression::FieldAccess(access) = &field.expression {
                            if let [name] = access.path.as_slice() {
                                if let Some(DocumentSystemField::Id) = DocumentSystemField::from_name(name) {
                                    return Key::Id(&row.id);
                                }
                            }
                        }
                        Key::Value(Cow::Owned(read(row, field)))
                    }),
            );
        }
        let compare = |left: &usize, right: &usize| {
            let (mine, theirs) = (
                &keys[*left * width..(*left + 1) * width],
                &keys[*right * width..(*right + 1) * width],
            );
            for ((field, left), right) in sort_block.fields.iter().zip(mine).zip(theirs) {
                let order = match (left, right) {
                    (Key::Place(left), Key::Place(right)) => left.cmp(right),
                    (Key::Place(_), _) | (_, Key::Place(_)) => {
                        unreachable!("a key is a place for every row or for none")
                    }
                    (Key::Id(left), Key::Id(right)) => left.cmp(right),
                    (Key::Value(left), Key::Value(right)) => self.compare_values_for_sort(left, right),
                    (Key::Id(left), Key::Value(right)) => {
                        self.compare_values_for_sort(&Value::String(left.to_string().into()), right)
                    }
                    (Key::Value(left), Key::Id(right)) => {
                        self.compare_values_for_sort(left, &Value::String(right.to_string().into()))
                    }
                };
                let order = match field.direction {
                    crate::parser::SortDirection::Asc => order,
                    crate::parser::SortDirection::Desc => order.reverse(),
                };
                if order.is_ne() {
                    return order;
                }
            }
            left.cmp(right)
        };
        let mut order: Vec<usize> = (0..rows.len()).collect();
        if let Some(keep) = keep.filter(|keep| *keep < order.len()) {
            if keep == 0 {
                return Vec::new();
            }
            order.select_nth_unstable_by(keep - 1, compare);
            order.truncate(keep);
        }
        order.sort_unstable_by(compare);
        order
    }

    /// Order two stored rows as `sort` does, reading each key only when
    /// the keys before it tie, and copying only what cannot be lent.
    fn compare_stored_rows(
        &self,
        sort_block: &SortBlock,
        left: &Document,
        right: &Document,
    ) -> std::cmp::Ordering {
        for field in &sort_block.fields {
            let name = match &field.expression {
                Expression::FieldAccess(access) if access.path.len() == 1 => Some(&access.path[0]),
                _ => None,
            };
            let comparison = match name {
                Some(name) if name == "id" => left.id.cmp(&right.id),
                Some(name)
                    if DocumentSystemField::from_name(name).is_none()
                        && left.fields.contains_key(name)
                        && right.fields.contains_key(name) =>
                {
                    self.compare_values_for_sort(&left.fields[name], &right.fields[name])
                }
                _ => self.compare_values_for_sort(
                    &self
                        .evaluate_expression(left, &field.expression)
                        .unwrap_or(Value::Null),
                    &self
                        .evaluate_expression(right, &field.expression)
                        .unwrap_or(Value::Null),
                ),
            };
            let result = match field.direction {
                crate::parser::SortDirection::Asc => comparison,
                crate::parser::SortDirection::Desc => comparison.reverse(),
            };
            if result != std::cmp::Ordering::Equal {
                return result;
            }
        }
        std::cmp::Ordering::Equal
    }

    fn compare_sort_keys<Key: std::borrow::Borrow<Value>>(
        &self,
        sort_block: &SortBlock,
        left: &[Key],
        right: &[Key],
    ) -> std::cmp::Ordering {
        for ((field, left), right) in sort_block.fields.iter().zip(left).zip(right) {
            let comparison = self.compare_values_for_sort(left.borrow(), right.borrow());
            let result = match field.direction {
                crate::parser::SortDirection::Asc => comparison,
                crate::parser::SortDirection::Desc => comparison.reverse(),
            };
            if result != std::cmp::Ordering::Equal {
                return result;
            }
        }
        std::cmp::Ordering::Equal
    }

    /// The positions of the rows with these keys in sorted order, rows with
    /// equal keys staying in the order they came. With `keep`, only the
    /// first that many positions, found without sorting the rest.
    fn sorted_positions<Key: std::borrow::Borrow<Value>>(
        &self,
        keys: &[Vec<Key>],
        sort_block: &SortBlock,
        keep: Option<usize>,
    ) -> Vec<usize> {
        let mut order: Vec<usize> = (0..keys.len()).collect();
        let compare = |left: &usize, right: &usize| {
            self.compare_sort_keys(sort_block, &keys[*left], &keys[*right])
                .then(left.cmp(right))
        };
        if let Some(keep) = keep.filter(|keep| *keep < order.len()) {
            if keep == 0 {
                return Vec::new();
            }
            order.select_nth_unstable_by(keep - 1, compare);
            order.truncate(keep);
        }
        order.sort_unstable_by(compare);
        order
    }

    /// Sort rows, evaluating each row's sort expressions once. With `keep`,
    /// return only the first that many rows of the sorted order: what
    /// `sort { .. }.limit(keep)` asks for.
    fn sort_keeping(
        &self,
        documents: Vec<Document>,
        sort_block: &SortBlock,
        keep: Option<usize>,
    ) -> OQLResult<Vec<Document>> {
        self.check_sort_functions(sort_block)?;
        let keys: Vec<Vec<Value>> = documents
            .iter()
            .map(|document| self.sort_keys(document, sort_block))
            .collect();
        let mut order = self.sorted_positions(&keys, sort_block, keep);
        // The keys have done their work; they are not held while the rows
        // are moved.
        drop(keys);
        let mut documents = documents;
        if order.len() == documents.len() {
            // Every row is kept, so the rows are moved to their places
            // where they are, a cycle at a time, with no second list.
            for start in 0..order.len() {
                let mut at = start;
                loop {
                    let from = std::mem::replace(&mut order[at], at);
                    if from == start || from == at {
                        break;
                    }
                    documents.swap(at, from);
                    at = from;
                }
            }
            return Ok(documents);
        }
        let mut rows: Vec<Option<Document>> = documents.into_iter().map(Some).collect();
        Ok(order
            .into_iter()
            .filter_map(|position| rows[position].take())
            .collect())
    }

    /// How many rows the operation after a `sort` keeps, when it is a
    /// `limit`.
    fn rows_kept_after_sort(operations: &[Operation], sort_at: usize) -> Option<usize> {
        match (operations.get(sort_at), operations.get(sort_at + 1)) {
            (Some(Operation::Sort(_)), Some(Operation::Limit(limit))) => {
                usize::try_from(*limit).ok()
            }
            _ => None,
        }
    }

    /// Apply LIMIT operation to documents
    fn apply_limit_operation(
        &self,
        documents: Vec<Document>,
        limit: u64,
    ) -> OQLResult<Vec<Document>> {
        let limit = limit as usize;
        if documents.len() <= limit {
            Ok(documents)
        } else {
            Ok(documents.into_iter().take(limit).collect())
        }
    }

    /// Compare two values for sorting purposes
    fn compare_values_for_sort(&self, left: &Value, right: &Value) -> std::cmp::Ordering {
        crate::value_semantics::sort_order(left, right)
    }

    /// Evaluate a user-defined function call.
    ///
    /// Arguments are evaluated in the caller's scope, then bound to the
    /// parameter names for the duration of the body. The body runs through
    /// the ordinary evaluator, so parameters are visible everywhere an
    /// expression can appear: nested calls, `if` conditions, match guards,
    /// boolean bodies, and nested queries.
    fn evaluate_user_function(
        &self,
        document: &Document,
        user_func: &crate::functions::UserDefinedFunction,
        args: &[Expression],
    ) -> OQLResult<Value> {
        let definition = &user_func.definition;
        let frame = self.bind_arguments(document, user_func, args)?;
        let _guard = CallFrameGuard::enter(frame, &definition.name)?;
        self.evaluate_expression(document, &definition.body)
    }

    /// Call a function that carries a library statistic's name: directly
    /// when it is the library's own, and as any function otherwise.
    #[inline(never)]
    fn library_or_user_function(
        &self,
        document: &Document,
        name: &str,
        args: &[Expression],
    ) -> OQLResult<Value> {
        let Some(function) = self.functions.get_user_function(name) else {
            return Err(self.unknown_function(&name));
        };
        if function.library {
            if let Some(answer) = self.library_directly(document, &function, args)? {
                return Ok(answer);
            }
        }
        self.evaluate_user_function(document, &function, args)
    }

    /// A standard library statistic computed without evaluating its
    /// definition, when it is one of those and its values can be read
    /// plainly. Kept out of the evaluator's own frame, which recursion
    /// stacks deeply.
    #[inline(never)]
    fn library_directly(
        &self,
        document: &Document,
        user_func: &crate::functions::UserDefinedFunction,
        args: &[Expression],
    ) -> OQLResult<Option<Value>> {
        let name = &user_func.definition.name;
        if !matches!(name.as_str(), "variance" | "stddev" | "variance_pop" | "stddev_pop") {
            return Ok(None);
        }
        // Of one field across a group: read from the group's rows.
        if let ("group", [Expression::FieldAccess(access)]) = (document.schema.as_str(), args) {
            if access.path.len() == 1 && access.path[0] != "*" {
                let mut values = Vec::new();
                for row in Self::group_rows(document)?.iter() {
                    values.push(self.get_field_value(row, access)?);
                }
                if let Some(answer) = Self::library_statistic(name, values.iter()) {
                    return Ok(Some(answer));
                }
            }
        }
        let frame = self.bind_arguments(document, user_func, args)?;
        Ok(user_func
            .definition
            .parameters
            .first()
            .and_then(|parameter| frame.collections.get(&parameter.name))
            .and_then(|rows| Self::library_statistic_of_rows(name, rows)))
    }

    /// What a standard library statistic gives for rows that each stand for
    /// one value. `None` when the rows are not that.
    fn library_statistic_of_rows(name: &str, rows: &[Document]) -> Option<Value> {
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            values.push(row.fields.get(SCALAR_ROW_FIELD)?);
        }
        Self::library_statistic(name, values.into_iter())
    }

    /// `variance`, `stddev`, `variance_pop` and `stddev_pop` as `std.oql`
    /// defines them, computed directly: the mean, then the squared
    /// distances from it, added in the order given. `None` for any other
    /// function, or for values the definition would have to judge: a list,
    /// or something that is not a number.
    fn library_statistic<'a>(name: &str, values: impl Iterator<Item = &'a Value>) -> Option<Value> {
        let (whole, root) = match name {
            "variance" => (false, false),
            "stddev" => (false, true),
            "variance_pop" => (true, false),
            "stddev_pop" => (true, true),
            _ => return None,
        };
        let mut numbers: Vec<f64> = Vec::new();
        let mut integers: i64 = 0;
        let mut floats = 0.0;
        for value in values {
            match value {
                Value::Null => {}
                Value::Integer(integer) => {
                    integers = integers.checked_add(*integer)?;
                    numbers.push(*integer as f64);
                }
                Value::Float(float) => {
                    floats += float;
                    numbers.push(*float);
                }
                _ => return None,
            }
        }
        let count = numbers.len();
        let least = if whole { 1 } else { 2 };
        if count < least {
            return Some(Value::Null);
        }
        let mean = (floats + integers as f64) / count as f64;
        let mut spread = 0.0;
        for number in &numbers {
            spread += (number - mean) * (number - mean);
        }
        let variance = spread / (if whole { count } else { count - 1 }) as f64;
        Some(Value::Float(if root { variance.sqrt() } else { variance }))
    }

    /// `rows.function(args)` at the end of a chain: call a function written
    /// in OQL with the rows in hand as its first argument.
    ///
    /// A function that gives rows back, gives the chain its rows to carry
    /// on with. Any other value is the answer, in a row named after the
    /// function, as an aggregate's is.
    fn apply_function_to_rows(
        &self,
        rows: Vec<Document>,
        name: &str,
        input: &Expression,
        collection: &str,
        following: &[Operation],
    ) -> OQLResult<Vec<Document>> {
        self.apply_function_to(RowsIn::Owned(rows), name, input, collection, following)
    }

    /// [`Self::apply_function_to_rows`], for rows held or shared.
    fn apply_function_to(
        &self,
        rows: RowsIn,
        name: &str,
        input: &Expression,
        collection: &str,
        following: &[Operation],
    ) -> OQLResult<Vec<Document>> {
        let Some(function) = self.functions.get_user_function(name) else {
            return Err(self.unknown_function(name));
        };
        let definition = &function.definition;
        let Some((first, others)) = definition.parameters.split_first() else {
            return Err(OQLError::FunctionError {
                message: format!(
                    "function '{name}' takes no arguments, so it cannot be given the rows before it"
                ),
            });
        };
        // What was written in the parentheses, after the rows themselves.
        let written: &[Expression] = match input {
            Expression::ArrayLiteral(arguments) => &arguments[1..],
            _ => &[],
        };
        if written.len() > others.len() {
            return Err(OQLError::Generic {
                message: format!(
                    "Function '{name}' expects at most {} arguments after the rows, got {}",
                    others.len(),
                    written.len()
                ),
            });
        }
        let scope = Document::with_id(String::new(), String::new(), crate::document::Fields::default());
        let mut frame = CallFrame::default();
        // A first parameter declared as a row of a collection, `s: staff`,
        // makes the function a step: it is called for each row in hand,
        // and the rows it gives for all of them carry on down the chain.
        // Any other first parameter is given the rows together.
        let each_row = self.schema_of(&first.param_type)?.is_some();
        let mut rows = Some(rows);
        if let (false, true, Some(RowsIn::Owned(values))) = (each_row, function.library, &rows) {
            if let Some(answer) = Self::library_statistic_of_rows(name, values) {
                return Ok(vec![Document::with_id(
                    format!("{name}_result"),
                    "aggregate".to_string(),
                    crate::document::Fields::from_iter([(name.to_string(), answer)]),
                )]);
            }
        }
        if !each_row {
            frame
                .collections
                .insert(
                    first.name.clone(),
                    Arc::new(rows.take().map(RowsIn::owned).unwrap_or_default()),
                );
        }
        for (position, parameter) in others.iter().enumerate() {
            let argument = match (written.get(position), &parameter.default) {
                (Some(argument), _) => argument,
                (None, Some(default)) => default,
                (None, None) => {
                    return Err(OQLError::Generic {
                        message: format!(
                            "Function '{name}' needs a value for '{}'",
                            parameter.name
                        ),
                    })
                }
            };
            let value = self.evaluate_expression(&scope, argument)?;
            let value = Self::coerce_argument(value, &parameter.param_type).map_err(|actual| {
                OQLError::TypeError {
                    expected: format!(
                        "{} for parameter '{}' of function '{name}'",
                        parameter.param_type, parameter.name
                    ),
                    actual,
                }
            })?;
            frame.values.insert(parameter.name.clone(), value);
        }
        if let Some(rows) = rows {
            return self.step_through_function(rows.shared(), &function, frame, collection, following);
        }
        let value = {
            let _guard = CallFrameGuard::enter(frame, name)?;
            self.evaluate_expression(&scope, &definition.body)?
        };
        match value {
            Value::List(_) => {
                let mut reached = Vec::new();
                self.push_source_rows(value, collection, &mut reached)?;
                Ok(reached.into_iter().map(SourceRow::into_document).collect())
            }
            value => Ok(vec![Document::with_id(
                format!("{name}_result"),
                "aggregate".to_string(),
                crate::document::Fields::from_iter([(name.to_string(), value)]),
            )]),
        }
    }

    /// `staff.mates()`: call a function for each row and carry on with the
    /// rows it gives for all of them. This is how each row is paired with
    /// others: the function says which.
    ///
    /// When the function's body is a query, its rows are still rows of
    /// their collection. Each keeps what the rest of the chain reads of the
    /// row it was reached from, by that row's collection name, exactly as
    /// a path step does: in `staff.mates().select { a: staff.id, b: .id }`,
    /// `staff.id` is the row `mates` was called for.
    fn step_through_function(
        &self,
        rows: Vec<Arc<Document>>,
        function: &crate::functions::UserDefinedFunction,
        others: CallFrame,
        collection: &str,
        following: &[Operation],
    ) -> OQLResult<Vec<Document>> {
        let definition = &function.definition;
        let parameter = &definition.parameters[0].name;
        let wanted = rows
            .first()
            .map(|row| (row.schema.clone(), Self::anchored_paths(following, &row.schema)))
            .filter(|(_, paths)| !paths.is_empty());
        let scope = Document::with_id(String::new(), String::new(), crate::document::Fields::default());
        // The body is the same query for every row but for the row's own
        // values, so its names are checked once here and not again.
        if let Expression::QueryExpression { query } = &definition.body {
            self.validate_declared_paths(query)?;
        }
        struct Checked(bool);
        impl Drop for Checked {
            fn drop(&mut self) {
                PATHS_CHECKED.with(|checked| checked.set(self.0));
            }
        }
        let _checked = Checked(PATHS_CHECKED.with(|checked| checked.replace(true)));
        // A body that matches rows on equal fields is answered from one
        // table of its collection, made once, when enough rows ask.
        let matched = match &definition.body {
            Expression::QueryExpression { query } if rows.len() >= 8 => {
                self.rows_by_matched_fields(query, &definition.parameters[0])?
            }
            _ => None,
        };
        // `.select { a: staff.id, .. }.sort { .a.asc, .. }.limit(n)` after
        // the step: the result is ordered first by something of the row
        // the function was called for. Calling for the rows in that order
        // means the calls can end once `n` rows are in hand and the next
        // row would sort after all of them.
        let mut ends_early = None;
        let mut rows = rows;
        if let Some((count, field, descending)) =
            rows.first().and_then(|row| Self::ordered_by_calling_row(following, &row.schema))
        {
            let mut keyed = Vec::with_capacity(rows.len());
            let access = FieldAccess { path: vec![field] };
            for row in rows {
                let key = self.get_field_value(&row, &access)?;
                keyed.push((key, row));
            }
            // Where a row without a value sorts is the sort's to decide.
            if keyed.iter().all(|(key, _)| !key.is_null()) {
                keyed.sort_by(|left, right| {
                    let order = self.compare_values_for_sort(&left.0, &right.0);
                    if descending { order.reverse() } else { order }
                });
                ends_early = Some((count, keyed.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>()));
            }
            rows = keyed.into_iter().map(|(_, row)| row).collect();
        }
        let mut reached = Vec::new();
        for (position, row) in rows.into_iter().enumerate() {
            if let Some((count, keys)) = &ends_early {
                if reached.len() >= *count
                    && position > 0
                    && self.compare_values_for_sort(&keys[position - 1], &keys[position]).is_ne()
                {
                    break;
                }
            }
            let origin = match &wanted {
                Some((from, paths)) => {
                    let mut kept = crate::document::Fields::with_capacity_and_hasher(paths.len() + 1, Default::default());
                    kept.insert(ORIGIN_NAME.to_string(), Value::String(from.to_string().into()));
                    for path in paths {
                        kept.insert(
                            path.join("."),
                            self.get_field_value(&row, &FieldAccess { path: path.clone() })?,
                        );
                    }
                    Some(Value::Object(kept))
                }
                None => row.fields.get(ORIGIN_FIELD).cloned(),
            };
            // A body that is a path from the row, `s.reports`, reaches rows
            // that are still rows of their collection.
            if let Some(path) = Self::extract_scoped_path(&definition.body, parameter)
                .filter(|path| !path.is_empty())
            {
                for mut found in self.path_source_rows(&row, &path)?.0 {
                    if let Some(origin) = &origin {
                        found.fields.insert(ORIGIN_FIELD.to_string(), origin.clone());
                    }
                    reached.push(found);
                }
                continue;
            }
            let key = match &matched {
                Some(matched) => matched.key_of(self, &row)?,
                None => None,
            };
            let row = Arc::try_unwrap(row).unwrap_or_else(|shared| shared.as_ref().clone());
            let frame = CallFrame {
                values: others.values.clone(),
                rows: HashMap::from([(parameter.clone(), row)]),
                collections: others.collections.clone(),
                locals: HashMap::new(),
            };
            let given = {
                let _guard = CallFrameGuard::enter(frame, &definition.name)?;
                match &definition.body {
                    _ if key.is_some() => {
                        let matched = matched.as_ref().expect("a key comes from a table");
                        let found = matched.table.get(key.as_ref().expect("checked")).map(Vec::as_slice);
                        let mut given = Vec::new();
                        match &matched.residual {
                            None => given.extend(
                                found
                                    .unwrap_or_default()
                                    .iter()
                                    .map(|at| matched.rows[*at].as_ref().clone()),
                            ),
                            Some(residual) if found.is_some() => {
                                let row = CallFrame::row(parameter).unwrap_or_else(|| scope.clone());
                                ROW_READ_AS.with(|name| *name.borrow_mut() = Some(parameter.clone()));
                                let prepared = self.materialize_condition_with_scope(residual, &row);
                                ROW_READ_AS.with(|name| *name.borrow_mut() = None);
                                let prepared = prepared?;
                                for at in found.unwrap_or_default() {
                                    if self.evaluate_condition(&matched.rows[*at], &prepared)? {
                                        given.push(matched.rows[*at].as_ref().clone());
                                    }
                                }
                            }
                            Some(_) => {}
                        }
                        given
                    }
                    // What the query reads of the row becomes constants in
                    // it, so that an index can serve a filter on them.
                    Expression::QueryExpression { query } => {
                        let row = CallFrame::row(parameter).unwrap_or_else(|| scope.clone());
                        ROW_READ_AS.with(|name| *name.borrow_mut() = Some(parameter.clone()));
                        let prepared = self.materialize_query_with_scope(query, &row);
                        ROW_READ_AS.with(|name| *name.borrow_mut() = None);
                        self.execute_general_query(&prepared?)?
                    }
                    body => {
                        let mut given = Vec::new();
                        self.push_source_rows(
                            self.evaluate_expression(&scope, body)?,
                            collection,
                            &mut given,
                        )?;
                        given.into_iter().map(SourceRow::into_document).collect()
                    }
                }
            };
            for mut found in given {
                if let Some(origin) = &origin {
                    found.fields.insert(ORIGIN_FIELD.to_string(), origin.clone());
                }
                reached.push(found);
            }
        }
        Ok(reached)
    }

    /// Whether what follows a step is `select`, `sort`, `limit(n)` with the
    /// sort's first key a field the select takes straight from the row the
    /// step was taken from, as `a: staff.id`. Gives `n`, that row's field,
    /// and whether the order is descending.
    fn ordered_by_calling_row(following: &[Operation], schema: &str) -> Option<(usize, String, bool)> {
        let [Operation::Select(select), Operation::Sort(sort), Operation::Limit(count), ..] = following
        else {
            return None;
        };
        if schema.is_empty()
            || select.fields.iter().any(|field| {
                Self::expression_contains_aggregate(&field.expression)
                    || Self::expression_uses_position(&field.expression)
            })
        {
            return None;
        }
        let first = sort.fields.first()?;
        let Expression::FieldAccess(FieldAccess { path }) = &first.expression else {
            return None;
        };
        let [alias] = path.as_slice() else {
            return None;
        };
        let mut named = select
            .fields
            .iter()
            .filter(|field| field.alias.as_deref() == Some(alias.as_str()));
        let (Some(field), None) = (named.next(), named.next()) else {
            return None;
        };
        match &field.expression {
            Expression::ChainedAccess { base, field }
                if matches!(base.as_ref(), Expression::Identifier(name) if name == schema) =>
            {
                Some((
                    *count as usize,
                    field.clone(),
                    matches!(first.direction, crate::parser::SortDirection::Desc),
                ))
            }
            _ => None,
        }
    }

    /// For a function whose body is `collection.where { .a == row.x && .. }`:
    /// the collection's rows in a table keyed by the fields compared for
    /// equality with the row's own, so each call looks its rows up instead
    /// of filtering the collection. `None` when the body is not of that
    /// form, and the general way answers.
    fn rows_by_matched_fields(
        &self,
        query: &OQLQuery,
        parameter: &crate::parser::FunctionParameter,
    ) -> OQLResult<Option<MatchedRows>> {
        let [Operation::Where(block)] = query.operations.as_slice() else {
            return Ok(None);
        };
        let (Some(here), Some(there)) =
            (self.schema_of(&query.collection)?, self.schema_of(&parameter.param_type)?)
        else {
            return Ok(None);
        };
        fn declared(mut field: Option<&FieldType>) -> Option<&FieldType> {
            while let Some(FieldType::Optional(inner)) = field {
                field = Some(inner);
            }
            field
        }
        fn parts<'a>(condition: &'a Condition, into: &mut Vec<&'a Condition>) {
            match condition {
                Condition::And(left, right) => {
                    parts(left, into);
                    parts(right, into);
                }
                other => into.push(other),
            }
        }
        let mut conjuncts = Vec::new();
        parts(&block.condition, &mut conjuncts);
        let mut keys = Vec::new();
        let mut residual: Option<Condition> = None;
        for conjunct in conjuncts {
            // `.unit == p.unit`, either way round, between two fields
            // declared alike.
            let pair = match conjunct {
                Condition::Comparison { left, operator: ComparisonOperator::Equal, right } => {
                    let sides = |mine: &Expression, theirs: &Expression| match (mine, theirs) {
                        (
                            Expression::FieldAccess(FieldAccess { path }),
                            Expression::ChainedAccess { base, field },
                        ) if path.len() == 1
                            && matches!(base.as_ref(), Expression::Identifier(name) if *name == parameter.name) =>
                        {
                            Some((path[0].clone(), field.clone()))
                        }
                        _ => None,
                    };
                    sides(left, right).or_else(|| sides(right, left))
                }
                _ => None,
            }
            .filter(|(mine, theirs)| {
                let (mine, theirs) = (declared(here.fields.get(mine)), declared(there.fields.get(theirs)));
                mine.is_some() && mine == theirs
            });
            match pair {
                Some(pair) => keys.push(pair),
                None => {
                    residual = Some(match residual {
                        Some(before) => Condition::And(Box::new(before), Box::new(conjunct.clone())),
                        None => conjunct.clone(),
                    });
                }
            }
        }
        if keys.is_empty() {
            return Ok(None);
        }
        let mut table: HashMap<Vec<MatchAtom>, Vec<usize>> = HashMap::new();
        // From the matched fields' columns when the store has them: the
        // table is then made without reading a row.
        let names: Vec<String> = keys.iter().map(|(mine, _)| mine.clone()).collect();
        let from_columns = match COLUMN_AGGREGATION.with(|enabled| enabled.get()) {
            true => self.store.scan_rows_and_columns(&query.collection, &names)?,
            false => None,
        };
        if let Some((rows, batch)) = from_columns {
            use crate::storage::{Column, ColumnData};
            // The table is good for as long as the columns are, so it is
            // kept with them and made once, not once for each query.
            let kept_as = format!("matched:{}:{}", query.collection, names.join(","));
            if let Some(table) = self
                .store
                .kept_with_columns(&kept_as, batch.stamp())
                .and_then(|kept| kept.downcast::<HashMap<Vec<MatchAtom>, Vec<usize>>>().ok())
            {
                return Ok(Some(MatchedRows { rows, table, keys, residual }));
            }
            'rows: for at in 0..batch.rows() {
                let mut key = Vec::with_capacity(names.len());
                for field in 0..names.len() {
                    let column = batch.column(field);
                    if !column.has_value(at) {
                        continue 'rows;
                    }
                    key.push(match column.data() {
                        ColumnData::Integers(values) => MatchAtom::Integer(values[at]),
                        ColumnData::Floats(values) => MatchAtom::number(values[at]),
                        ColumnData::Booleans(values) => MatchAtom::Boolean(values[at] != 0),
                        ColumnData::DateTimes(values) => MatchAtom::Instant(values[at].timestamp_micros()),
                        ColumnData::References(values) => MatchAtom::Reference(values[at]),
                        ColumnData::Strings { offsets, bytes } => {
                            MatchAtom::Text(Column::text(offsets, bytes, at).to_string())
                        }
                        // Given only to a search, never as a key to match.
                        ColumnData::Vectors { .. } => continue 'rows,
                    });
                }
                table.entry(key).or_default().push(at);
            }
            COLUMN_SCANS_RUN.with(|runs| runs.set(runs.get() + 1));
            let table = Arc::new(table);
            self.store.keep_with_columns(&kept_as, batch.stamp(), table.clone());
            return Ok(Some(MatchedRows { rows, table, keys, residual }));
        }
        let rows: Vec<Arc<Document>> = match self.store.scan_documents_shared(&query.collection)? {
            Some(rows) => rows,
            None => self
                .execute_general_query(&OQLQuery {
                    collection: query.collection.clone(),
                    operations: Vec::new(), ..Default::default()
                })?
                .into_iter()
                .map(Arc::new)
                .collect(),
        };
        for (at, row) in rows.iter().enumerate() {
            let fields: Vec<&str> = keys.iter().map(|(mine, _)| mine.as_str()).collect();
            if let Some(key) = MatchedRows::key(self, row, &fields)? {
                table.entry(key).or_default().push(at);
            }
        }
        Ok(Some(MatchedRows { rows: Arc::new(rows), table: Arc::new(table), keys, residual }))
    }

    /// The value of a function's local name. It is worked out the first
    /// time the call uses it and kept until the call ends, so a local used
    /// for every row of a nested query is not worked out for every row.
    #[inline(never)]
    fn evaluate_local(&self, document: &Document, args: &[Expression]) -> OQLResult<Value> {
        let [expression, Expression::Literal(Literal::Integer(place))] = args else {
            return Err(OQLError::generic("a function local is malformed"));
        };
        let known = CALL_FRAMES.with(|frames| {
            frames
                .borrow()
                .last()
                .and_then(|frame| frame.locals.get(place).cloned())
        });
        if let Some(known) = known {
            return Ok(known);
        }
        let value = self.evaluate_expression(document, expression)?;
        CALL_FRAMES.with(|frames| {
            if let Some(frame) = frames.borrow_mut().last_mut() {
                frame.locals.insert(*place, value.clone());
            }
        });
        Ok(value)
    }

    /// Bind the arguments of a call to the function's parameter names.
    #[inline(never)]
    fn bind_arguments(
        &self,
        document: &Document,
        user_func: &crate::functions::UserDefinedFunction,
        args: &[Expression],
    ) -> OQLResult<CallFrame> {
        let definition = &user_func.definition;
        // Parameters with a default may be left out, from the end.
        let required = definition
            .parameters
            .iter()
            .rposition(|parameter| parameter.default.is_none())
            .map_or(0, |last| last + 1);
        if args.len() < required || args.len() > definition.parameters.len() {
            return Err(OQLError::Generic {
                message: if required == definition.parameters.len() {
                    format!(
                        "Function '{}' expects {} arguments, got {}",
                        definition.name,
                        required,
                        args.len()
                    )
                } else {
                    format!(
                        "Function '{}' expects {} to {} arguments, got {}",
                        definition.name,
                        required,
                        definition.parameters.len(),
                        args.len()
                    )
                },
            });
        }

        let mut frame = CallFrame::default();
        for (position, parameter) in definition.parameters.iter().enumerate() {
            let arg = match (args.get(position), &parameter.default) {
                (Some(arg), _) => arg,
                (None, Some(default)) => default,
                (None, None) => unreachable!("the argument count was checked"),
            };
            if let Some(row) = self.row_argument(document, arg) {
                frame.rows.insert(parameter.name.clone(), row);
                continue;
            }
            // `.is_boss()` is `is_boss(.)`: the current row itself, for a
            // parameter that takes a row. A scalar parameter, or a row
            // that stands for one value of a list, takes the value.
            let takes_value = matches!(
                parameter.param_type.to_ascii_lowercase().as_str(),
                "string" | "integer" | "int" | "float" | "double" | "boolean" | "bool"
                    | "datetime" | "timestamp" | "object"
            );
            if matches!(arg, Expression::FieldAccess(FieldAccess { path }) if path.is_empty())
                && !takes_value
                && !document.fields.contains_key(SCALAR_ROW_FIELD)
            {
                frame.rows.insert(parameter.name.clone(), Self::row_for_function(document));
                continue;
            }
            MANY_VALUED.with(|flag| flag.set(false));
            let value = self.evaluate_expression(document, arg)?;
            // A relationship, or any path through a collection, given for a
            // parameter that takes more than one value: the rows it reaches,
            // still rows of their collection, so the function can filter,
            // aggregate and follow relationships from them.
            let many = MANY_VALUED.with(|flag| flag.replace(false));
            if let (true, false, Expression::FieldAccess(access)) = (many, takes_value, arg) {
                // In a grouped select the path is read from the group's
                // rows, as it is anywhere else there.
                let rows = if document.schema == "group" {
                    let mut reached = Vec::new();
                    for row in Self::group_rows(document)?.iter() {
                        reached.extend(self.path_source_rows(row, &access.path)?.0);
                    }
                    reached
                } else {
                    self.path_source_rows(document, &access.path)?.0
                };
                frame.collections.insert(parameter.name.clone(), Arc::new(rows));
                continue;
            }
            // `.boss.is_boss()`: a reference given for a row parameter is
            // the row it points at.
            if let (false, Value::Reference(reference)) = (takes_value, &value) {
                if let Some(target) = self.referenced_document(reference)? {
                    frame.rows.insert(parameter.name.clone(), target.as_ref().clone());
                    continue;
                }
            }
            let value = Self::coerce_argument(value, &parameter.param_type).map_err(|actual| {
                OQLError::TypeError {
                    expected: format!(
                        "{} for parameter '{}' of function '{}'",
                        parameter.param_type, parameter.name, definition.name
                    ),
                    actual,
                }
            })?;
            frame.values.insert(parameter.name.clone(), value);
        }

        Ok(frame)
    }

    /// The row a function is given for `.` or `*`. In a grouped select the current row is the
    /// group, which is not a row of any collection, so a function could not follow a relation
    /// from it. It is given the group's first row instead, with the group's own fields (its keys
    /// and what was counted or summed) laid over that row's.
    fn row_for_function(document: &Document) -> Document {
        if document.schema != "group" {
            return document.clone();
        }
        let Some(first) = Self::group_rows(document)
            .ok()
            .and_then(|rows| rows.first().cloned())
        else {
            return document.clone();
        };
        let mut row = first;
        for (name, value) in document.fields.iter() {
            if !matches!(name.as_str(), "group_count" | "_group_schema" | "_group_rows") {
                row.fields.insert(name.clone(), value.clone());
            }
        }
        row
    }

    /// A whole-row argument: `*` for the current row, or the name of a row
    /// parameter being passed along to another function.
    fn row_argument(&self, document: &Document, arg: &Expression) -> Option<Document> {
        match arg {
            Expression::FieldAccess(FieldAccess { path }) if path.len() == 1 && path[0] == "*" => {
                Some(Self::row_for_function(document))
            }
            Expression::Identifier(name) => CallFrame::row(name),
            _ => None,
        }
    }

    /// Check an argument against its declared parameter type, widening an
    /// integer passed for a `Float`. Returns the offending type name on
    /// mismatch.
    fn coerce_argument(value: Value, type_name: &str) -> Result<Value, String> {
        let declared = type_name.to_ascii_lowercase();
        let accepted = match (&value, declared.as_str()) {
            (Value::Null, _) => true,
            (Value::String(_), "string") => true,
            (Value::Integer(_), "integer" | "int") => true,
            (Value::Float(_), "float" | "double") => true,
            (Value::Integer(integer), "float" | "double") => {
                return Ok(Value::Float(*integer as f64));
            }
            (Value::Boolean(_), "boolean" | "bool") => true,
            (Value::DateTime(_), "datetime" | "timestamp") => true,
            // A timestamp parameter accepts the string form that schemas
            // without a DateTime column store.
            (Value::String(_), "datetime" | "timestamp") => true,
            (
                _,
                "string" | "integer" | "int" | "float" | "double" | "boolean" | "bool"
                | "datetime" | "timestamp",
            ) => false,
            // Any other declared type names a schema or structural type
            // (`List`, `Object`, a collection). Those are not checked here.
            _ => true,
        };
        if accepted {
            Ok(value)
        } else {
            Err(value.type_name().to_string())
        }
    }
}

/// The field that carries a scalar when a list of scalars is treated as a
/// collection. It is not a legal field name, so it cannot collide with data.
const SCALAR_ROW_FIELD: &str = "$value";

/// The aggregate that `.field.distinct().count()` is run as. It has no
/// spelling of its own in the language, so the name is one that cannot be
/// written.
const DISTINCT_COUNT: &str = crate::parser::DISTINCT_COUNT;

/// Where `partition_by` notes a row's partition for the next `select`. Not
/// a legal field name, so it cannot collide with data.
const PARTITION_FIELD: &str = "$partition";

/// The rows an expression names, and the path to the values wanted of them.
struct NamedRows {
    collection: String,
    operations: Vec<Operation>,
    path: Vec<String>,
}

impl NamedRows {
    /// The query that takes `aggregate` over those values.
    fn with(self, aggregate: &str) -> OQLQuery {
        let mut operations = self.operations;
        if !self.path.is_empty() {
            operations.push(Operation::Step(FieldAccess { path: self.path }));
        }
        operations.push(match aggregate {
            "count" => Operation::Count,
            other => Operation::AggregateExpr {
                function: other.to_string(),
                input: Expression::FieldAccess(FieldAccess { path: Vec::new() }),
            },
        });
        OQLQuery {
            collection: self.collection,
            operations, ..Default::default()
        }
    }
}

/// What a path has reached, as far as the schemas say: used to tell a name
/// that is misspelt from one that is merely absent.
#[derive(Clone)]
enum Place {
    /// A row of a collection that has a schema.
    Rows(Arc<Schema>),
    /// An embedded object whose fields the schema declares.
    Shape {
        schema: Arc<Schema>,
        /// The shape's path within the schema, as `items[]` or `address.geo`.
        path: String,
        fields: Vec<(String, FieldType)>,
    },
    /// A row a `select` shaped: its fields are the ones the select named.
    /// It is still a row of `rows` where that is known, so a relationship
    /// can be followed from it.
    Shaped {
        names: Vec<String>,
        rows: Option<Arc<Schema>>,
    },
    /// A plain value: text, a number, a yes or no, a timestamp. It has no
    /// fields, so a path that goes on past it is a mistake.
    Value {
        /// The path that led to it, as it would be written.
        path: String,
        kind: &'static str,
    },
    /// Anything whose fields are not declared: nothing can be ruled out.
    Any,
}

/// Where a row reached by a path step keeps the values of the row it came
/// from that the rest of the query asks for by the collection's name.
const ORIGIN_FIELD: &str = "$origin";
/// Within [`ORIGIN_FIELD`], the collection the values belong to.
const ORIGIN_NAME: &str = "$name";

/// The steps `walk` took to reach a row, readable as `._depth`.
const WALK_DEPTH_FIELD: &str = "_depth";

/// The rows on the way to a walked row, from the row the walk started at to
/// the row itself, readable as `._path`.
const WALK_PATH_FIELD: &str = "_path";

/// The rows a `select` is shaping, for the functions that depend on a row's
/// position among them: `row_number`, `prev`, `so_far()` and the rest.
struct WindowFrame {
    rows: FrameRows,
    /// The row being shaped.
    position: std::cell::Cell<usize>,
    /// Each partition's rows, as positions in `rows`, in order.
    members: Vec<Vec<usize>>,
    /// For each row: its partition, and its place within it.
    place: Vec<(usize, usize)>,
    /// What each running function has accumulated, per call and partition.
    running: std::cell::RefCell<HashMap<(usize, usize), Running>>,
    /// Whether `partition_by` came before the select. If so, an aggregate
    /// or an operation with no receiver in it is over the row's partition.
    partitioned: bool,
    /// Each partition's rows together, made when first asked for.
    together: std::cell::RefCell<HashMap<usize, Arc<Vec<Document>>>>,
    /// What each aggregate gave for each partition, per call.
    totals: std::cell::RefCell<HashMap<(usize, usize), Value>>,
}

impl crate::compiled::Window for WindowFrame {
    fn row(&self, at: usize) -> &Document {
        &self.rows[at]
    }

    fn place(&self, at: usize) -> (usize, usize) {
        self.place[at]
    }

    fn members(&self, partition: usize) -> &[usize] {
        &self.members[partition]
    }
}

/// The rows a frame reaches: the query's own, or the stored rows where they
/// are.
enum FrameRows {
    Owned(Arc<Vec<Document>>),
    Shared(Vec<Arc<Document>>),
}

impl FrameRows {
    fn len(&self) -> usize {
        match self {
            Self::Owned(rows) => rows.len(),
            Self::Shared(rows) => rows.len(),
        }
    }

    fn get(&self, position: usize) -> Option<&Document> {
        match self {
            Self::Owned(rows) => rows.get(position),
            Self::Shared(rows) => rows.get(position).map(Arc::as_ref),
        }
    }
}

impl std::ops::Index<usize> for FrameRows {
    type Output = Document;

    fn index(&self, position: usize) -> &Document {
        match self {
            Self::Owned(rows) => &rows[position],
            Self::Shared(rows) => &rows[position],
        }
    }
}

/// Rows given to a function: this query's own, or a collection's as the
/// store holds them.
enum RowsIn {
    Owned(Vec<Document>),
    Shared(Vec<Arc<Document>>),
}

impl RowsIn {
    fn owned(self) -> Vec<Document> {
        match self {
            Self::Owned(rows) => rows,
            Self::Shared(rows) => rows.iter().map(|row| row.as_ref().clone()).collect(),
        }
    }

    fn shared(self) -> Vec<Arc<Document>> {
        match self {
            Self::Owned(rows) => rows.into_iter().map(Arc::new).collect(),
            Self::Shared(rows) => rows,
        }
    }
}

/// One value a row is matched by, in a form that is the same whether it
/// was read from a row or from a column.
#[derive(Hash, PartialEq, Eq)]
enum MatchAtom {
    Integer(i64),
    Float(u64),
    Text(String),
    Boolean(bool),
    Instant(i64),
    Reference(ObjRef),
}

impl MatchAtom {
    /// A number that is whole is the same key as that whole number.
    fn number(float: f64) -> Self {
        if float.fract() == 0.0 && float.abs() < 9_007_199_254_740_992.0 {
            Self::Integer(float as i64)
        } else {
            Self::Float(float.to_bits())
        }
    }

    /// `None` for a value rows are not matched by here: none at all, or a
    /// list or an object.
    fn of(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Integer(value) => Self::Integer(*value),
            Value::Float(value) => Self::number(*value),
            Value::String(value) => Self::Text(value.to_string()),
            Value::Boolean(value) => Self::Boolean(*value),
            Value::DateTime(value) => Self::Instant(value.timestamp_micros()),
            Value::Reference(value) => Self::Reference(*value),
            _ => return None,
        })
    }
}

/// A collection's rows, findable by the fields a function matches on.
struct MatchedRows {
    rows: Arc<Vec<Arc<Document>>>,
    /// Where the rows with each combination of values are in `rows`.
    table: Arc<HashMap<Vec<MatchAtom>, Vec<usize>>>,
    /// Each matched pair: the collection's field, and the calling row's.
    keys: Vec<(String, String)>,
    /// What else the function asks of a row, if anything.
    residual: Option<Condition>,
}

impl MatchedRows {
    /// The key of `row` by `fields`. `None` when one of them has no value:
    /// what equality means then is for the general way to say.
    fn key<S: DocumentStore>(
        executor: &QueryExecutor<S>,
        row: &Document,
        fields: &[&str],
    ) -> OQLResult<Option<Vec<MatchAtom>>> {
        let mut atoms = Vec::with_capacity(fields.len());
        for field in fields {
            let value = executor.get_field_value(row, &FieldAccess { path: vec![field.to_string()] })?;
            match MatchAtom::of(&value) {
                Some(atom) => atoms.push(atom),
                None => return Ok(None),
            }
        }
        Ok(Some(atoms))
    }

    /// The key a calling row looks its rows up by.
    fn key_of<S: DocumentStore>(
        &self,
        executor: &QueryExecutor<S>,
        row: &Document,
    ) -> OQLResult<Option<Vec<MatchAtom>>> {
        let fields: Vec<&str> = self.keys.iter().map(|(_, theirs)| theirs.as_str()).collect();
        Self::key(executor, row, &fields)
    }
}

/// The state of one running function over one partition.
#[derive(Default)]
struct Running {
    /// How many of the partition's rows have been taken in.
    taken: usize,
    count: i64,
    integer_sum: i64,
    float_sum: f64,
    has_float: bool,
    extreme: Option<Value>,
    /// For `rank` and `dense_rank`: the value of the last row taken in.
    last: Option<Value>,
    rank: i64,
    dense_rank: i64,
    /// A value came that a running state cannot hold, so the rows are read
    /// the long way instead.
    unfit: bool,
}

impl Running {
    /// What the reduction `name` gives for the rows taken in.
    fn answer(&self, name: &str) -> Value {
        match name {
            "count" => Value::Integer(self.count),
            "sum" if self.has_float => Value::Float(self.float_sum + self.integer_sum as f64),
            "sum" => Value::Integer(self.integer_sum),
            "avg" if self.count == 0 => Value::Null,
            "avg" => Value::Float((self.float_sum + self.integer_sum as f64) / self.count as f64),
            _ => self.extreme.clone().unwrap_or(Value::Null),
        }
    }
}

impl WindowFrame {
    fn new(rows: Vec<Document>) -> OQLResult<Self> {
        let mut partitions: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        let mut place = Vec::with_capacity(rows.len());
        for (position, row) in rows.iter().enumerate() {
            let key = match row.fields.get(PARTITION_FIELD) {
                Some(key) => bincode::serialize(key).map_err(|error| OQLError::Generic {
                    message: format!("Failed to encode partition key: {error}"),
                })?,
                None => Vec::new(),
            };
            let next = members.len();
            let partition = *partitions.entry(key).or_insert(next);
            if partition == next {
                members.push(Vec::new());
            }
            place.push((partition, members[partition].len()));
            members[partition].push(position);
        }
        Ok(Self {
            partitioned: rows
                .first()
                .is_some_and(|row| row.fields.contains_key(PARTITION_FIELD)),
            rows: FrameRows::Owned(Arc::new(rows)),
            position: std::cell::Cell::new(0),
            members,
            place,
            running: std::cell::RefCell::new(HashMap::new()),
            together: std::cell::RefCell::new(HashMap::new()),
            totals: std::cell::RefCell::new(HashMap::new()),
        })
    }

    /// A frame over stored rows, `numbers` saying which partition each is
    /// in, as `partition_by` would have marked it.
    fn over_stored(rows: Vec<Arc<Document>>, numbers: &[u32]) -> Self {
        let mut partitions: HashMap<u32, usize> = HashMap::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        let mut place = Vec::with_capacity(rows.len());
        for (position, number) in numbers.iter().enumerate() {
            let next = members.len();
            let partition = *partitions.entry(*number).or_insert(next);
            if partition == next {
                members.push(Vec::new());
            }
            place.push((partition, members[partition].len()));
            members[partition].push(position);
        }
        Self {
            partitioned: true,
            rows: FrameRows::Shared(rows),
            position: std::cell::Cell::new(0),
            members,
            place,
            running: std::cell::RefCell::new(HashMap::new()),
            together: std::cell::RefCell::new(HashMap::new()),
            totals: std::cell::RefCell::new(HashMap::new()),
        }
    }

    /// The frame and partition of `document`, when it is the row a select
    /// that follows `partition_by` is shaping right now.
    fn partition_of(document: &Document) -> Option<(std::rc::Rc<WindowFrame>, usize)> {
        let frame = WINDOWS.with(|frames| frames.borrow().last().cloned())?;
        if !frame.partitioned {
            return None;
        }
        let position = frame.position.get();
        std::ptr::eq(document, frame.rows.get(position)?).then(|| {
            let partition = frame.place[position].0;
            (frame, partition)
        })
    }

    /// How many rows each partition has, when the partitions come one
    /// after another, each one's rows together. `None` when the rows are
    /// not partitioned, or a partition's rows are apart.
    fn partitions_in_turn(rows: &[Document]) -> Option<Vec<usize>> {
        let mut lengths: Vec<usize> = Vec::new();
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        let mut current: Option<&Value> = None;
        for row in rows {
            let key = row.fields.get(PARTITION_FIELD)?;
            if current == Some(key) {
                *lengths.last_mut()? += 1;
                continue;
            }
            // A key met before has rows in two places.
            if !seen.insert(bincode::serialize(key).ok()?) {
                return None;
            }
            current = Some(key);
            lengths.push(1);
        }
        Some(lengths)
    }

    /// Every row of a partition, in order.
    fn rows_of(&self, partition: usize) -> Arc<Vec<Document>> {
        // A frame of one partition lends its own rows.
        if let FrameRows::Owned(rows) = &self.rows {
            if self.members.len() == 1 && self.members[partition].len() == rows.len() {
                return rows.clone();
            }
        }
        self.together
            .borrow_mut()
            .entry(partition)
            .or_insert_with(|| {
                Arc::new(
                    self.members[partition]
                        .iter()
                        .map(|position| self.rows[*position].clone())
                        .collect(),
                )
            })
            .clone()
    }

    fn is_position_function(name: &str) -> bool {
        matches!(
            name,
            "row_number"
                | "rank"
                | "dense_rank"
                | "percent_rank"
                | "cume_dist"
                | "ntile"
                | "prev"
                | "next"
        )
    }
}

thread_local! {
    /// Set while a function's body, already checked, runs for each row.
    static PATHS_CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// While a function's body is prepared for one row: the name of the
    /// parameter that holds the row.
    static ROW_READ_AS: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// Set when a path was just read that passes through a collection, so
    /// that a comparison can tell such a value from a list that is stored.
    static MANY_VALUED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// While a select reduces all its rows to one: those rows as a group,
    /// innermost select last.
    static WHOLE_INPUT: std::cell::RefCell<Vec<Document>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Lets go of a select's rows-as-a-group when the select is done.
struct WholeInputGuard;

impl Drop for WholeInputGuard {
    fn drop(&mut self) {
        WHOLE_INPUT.with(|whole| {
            whole.borrow_mut().pop();
        });
    }
}

thread_local! {
    /// The frames of the selects being evaluated, innermost last.
    static WINDOWS: std::cell::RefCell<Vec<std::rc::Rc<WindowFrame>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Removes a select's frame when the select is done, however it ends.
struct WindowGuard;

impl Drop for WindowGuard {
    fn drop(&mut self) {
        WINDOWS.with(|frames| {
            frames.borrow_mut().pop();
        });
    }
}

thread_local! {
    static NESTED_QUERIES_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    static WALK_BY_REFERENCE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static WALKS_BY_REFERENCE_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WALKS_ANSWERED_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static WALKS_NARROWED_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Turn walking by reference on or off for this thread. It is an
/// optimization only, so tests switch it off to get the reference answer.
#[doc(hidden)]
pub fn set_walk_by_reference(enabled: bool) {
    WALK_BY_REFERENCE.with(|flag| flag.set(enabled));
}

/// How many walks this thread has answered a count or depth of without
/// reading their rows.
#[doc(hidden)]
pub fn walks_answered_run() -> u64 {
    WALKS_ANSWERED_RUN.with(std::cell::Cell::get)
}

/// How many walks this thread has taken keeping only the fields read after
/// them.
#[doc(hidden)]
pub fn walks_narrowed_run() -> u64 {
    WALKS_NARROWED_RUN.with(std::cell::Cell::get)
}

/// How many walks this thread has taken by reference.
#[doc(hidden)]
pub fn walks_by_reference_run() -> u64 {
    WALKS_BY_REFERENCE_RUN.with(std::cell::Cell::get)
}

thread_local! {
    static COMPILED_FILTERS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static COMPILED_ROWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Turn compiled filters on or off for this thread. They are an optimization
/// only, so tests switch them off to get the reference answer.
#[doc(hidden)]
pub fn set_compiled_filters(enabled: bool) {
    COMPILED_FILTERS.with(|flag| flag.set(enabled));
}

/// How many times this thread has had a row decided by a compiled filter.
#[doc(hidden)]
pub fn compiled_rows() -> u64 {
    COMPILED_ROWS.with(std::cell::Cell::get)
}

thread_local! {
    static COLUMN_AGGREGATION: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

thread_local! {
    static CAPTURE_PLANNING: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// What the executor notes for `explain()` as it runs a query's steps.
#[derive(Default)]
struct RecordedSteps {
    /// The operations before the first step that makes rows.
    before: Vec<Operation>,
    /// The capture the starting rows were reached back from, and the read
    /// of its collection that found them.
    reached_back: Option<(String, OQLQuery)>,
    /// How many starting rows that was expected to leave, of how many.
    expected: Option<(u64, u64)>,
    steps: Vec<crate::document::Fields>,
}

thread_local! {
    /// Set by `explain()` for the query it is about to run.
    static EXPLAIN_STEPS: std::cell::RefCell<Option<RecordedSteps>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// While a nested query on the enclosing row's own collection is given
    /// that row's values: the name belongs to the nearer row in anything
    /// nested deeper.
    static NAME_TAKEN_NEARER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The most a statement may cost before it is stopped.
///
/// It bounds the work that grows faster than the data: the rows a block's
/// captures make, and the queries nested in a row. A single read of a
/// collection is not interrupted part way; it is bounded by the collection.
#[derive(Clone, Copy, Debug, Default)]
pub struct Budget {
    /// Stop once the statement has run this long.
    pub time: Option<std::time::Duration>,
    /// Stop once the statement holds more rows than this at one time.
    pub rows: Option<usize>,
}

thread_local! {
    /// The budget of the statement this thread is running: when it must
    /// have finished by, how long that allowed, and the most rows.
    static BUDGET: std::cell::Cell<Option<(Option<(Instant, u128)>, Option<usize>)>> =
        const { std::cell::Cell::new(None) };
}

/// Run `work` under `budget`. A statement in it that passes the budget
/// fails with [`OQLError::BudgetExceeded`]; what it wrote is undone as for
/// any failed statement.
pub fn with_budget<T>(budget: Budget, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<(Option<(Instant, u128)>, Option<usize>)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET.with(|held| held.set(self.0));
        }
    }
    let deadline = budget.time.map(|time| (Instant::now() + time, time.as_millis()));
    let _restore = Restore(BUDGET.with(|held| held.replace(Some((deadline, budget.rows)))));
    work()
}

/// Fail if the statement has passed its budget, holding `rows` rows now.
fn within_budget(rows: usize) -> OQLResult<()> {
    let Some((deadline, most)) = BUDGET.with(|held| held.get()) else {
        return Ok(());
    };
    if let Some(most) = most {
        if rows > most {
            return Err(OQLError::BudgetExceeded {
                message: format!(
                    "the query held {rows} rows at once, over its budget of {most}. Filter earlier, or add a limit"
                ),
            });
        }
    }
    if let Some((deadline, allowed)) = deadline {
        if Instant::now() >= deadline {
            return Err(OQLError::BudgetExceeded {
                message: format!("the query ran past its budget of {allowed} ms"),
            });
        }
    }
    Ok(())
}

thread_local! {
    /// What the last search this thread answered from a vector index did.
    static VECTOR_INDEX_SEARCHES: std::cell::Cell<Option<crate::storage_engine::VectorSearched>> =
        const { std::cell::Cell::new(None) };
}

/// What the last search this thread answered from a vector index did, and
/// forget it: how many lists the index holds, how many were compared, and
/// how many vectors. `None` when no search has been answered from one
/// since this was last asked. For tests.
#[doc(hidden)]
pub fn last_vector_index_search() -> Option<crate::storage_engine::VectorSearched> {
    VECTOR_INDEX_SEARCHES.with(std::cell::Cell::take)
}

thread_local! {
    /// How many searches this thread has answered from a vector column.
    static VECTOR_COLUMN_SEARCHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many searches this thread has answered by comparing vectors where
/// the store keeps them packed, reading only the rows found. For tests.
#[doc(hidden)]
pub fn vector_column_searches() -> u64 {
    VECTOR_COLUMN_SEARCHES.with(std::cell::Cell::get)
}

/// Turn the planning of a block's captures on or off for this thread. It
/// changes how a block runs and never what it answers, so tests switch it
/// off to get the answer of the block exactly as written.
#[doc(hidden)]
pub fn set_capture_planning(enabled: bool) {
    CAPTURE_PLANNING.with(|flag| flag.set(enabled));
}

thread_local! {
    /// `check(..)` constraints by their text, parsed.
    static CHECK_CONDITIONS: std::cell::RefCell<HashMap<String, Arc<Condition>>> =
        std::cell::RefCell::new(HashMap::new());
}

thread_local! {
    static INDEX_TALLIES_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    static POINT_INDEX_SEARCHES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// How many index entries the last search of points on this thread read,
/// taking the number. `None` when none has used the index since it was
/// last taken. Intended for tests, which use it to show a search read the
/// entries of a place and not every row.
#[doc(hidden)]
pub fn point_index_entries_read() -> Option<usize> {
    POINT_INDEX_SEARCHES.with(std::cell::Cell::take)
}

/// How many relationship tallies this thread has answered from an index
/// alone. Intended for tests, which use it to show a query took that path.
#[doc(hidden)]
pub fn index_tallies_run() -> u64 {
    INDEX_TALLIES_RUN.with(std::cell::Cell::get)
}

thread_local! {
    static SELECTS_IN_PLACE_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many selects this thread has shaped straight from stored rows.
pub fn selects_in_place_run() -> u64 {
    SELECTS_IN_PLACE_RUN.with(std::cell::Cell::get)
}

thread_local! {
    static COLUMN_FOLDS_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

thread_local! {
    /// How many queries this thread has answered from whole columns.
    static COLUMN_SCANS_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many queries this thread has answered from whole columns, without
/// reading a row. For tests that must know which way a query was answered.
pub fn column_scans_run() -> u64 {
    COLUMN_SCANS_RUN.with(std::cell::Cell::get)
}

thread_local! {
    /// How many counts this thread has answered from tallies of related rows.
    static RELATED_COUNTS_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many counts this thread has answered from tallies of related rows
/// without reading a row of the collection counted. For tests.
pub fn related_counts_run() -> u64 {
    RELATED_COUNTS_RUN.with(std::cell::Cell::get)
}

thread_local! {
    /// How many plans this thread has made for reading rows in index order,
    /// rather than taking one made lately.
    static PLANS_MADE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many plans this thread has made for reading rows in index order. For
/// tests.
pub fn index_order_plans_made() -> u64 {
    PLANS_MADE.with(std::cell::Cell::get)
}

thread_local! {
    static REFERENCE_COUNTS_RUN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has counted related rows from their
/// references. For tests.
#[doc(hidden)]
pub fn reference_counts_run() -> u64 {
    REFERENCE_COUNTS_RUN.with(std::cell::Cell::get)
}

pub fn column_folds_run() -> u64 {
    COLUMN_FOLDS_RUN.with(std::cell::Cell::get)
}

/// Turn the column-batch aggregation path on or off for this thread. It is
/// an optimization only, so tests switch it off to get the reference answer.
#[doc(hidden)]
pub fn set_column_aggregation(enabled: bool) {
    COLUMN_AGGREGATION.with(|flag| flag.set(enabled));
}

/// What one result field of a fold holds.
enum FoldOutput {
    /// The group key at this position.
    Key(usize),
    /// The aggregate at this position.
    Aggregate(usize),
}

/// Where a group key or an aggregate gets its value for one row.
enum RowInput {
    /// The row itself: `count()`.
    Rows,
    /// A stored field, read straight from the column batch.
    Slot(usize),
    /// A path that starts at a reference held in a stored field. What it
    /// reaches depends only on the reference, so within one statement each
    /// distinct reference is resolved once and remembered under `memo`.
    Through {
        slot: usize,
        memo: usize,
        path: FieldAccess,
    },
    /// Any other path the evaluator resolves: into an object, to a
    /// relationship.
    Path(FieldAccess),
    /// An expression the evaluator computes.
    Expression(Expression),
    /// For an element of a list a row holds: a field of that row, worked
    /// out once for the row.
    Outer(usize),
    /// For an element of a list: the element itself.
    Itself,
}

struct FoldAggregate {
    kind: AggregateKind,
    input: RowInput,
    /// Conditions a row must pass to count towards this aggregate.
    filters: Vec<Condition>,
}

enum FoldOperand {
    Key(usize),
    Aggregate(usize),
    Literal(Value),
}

enum FoldCondition {
    Compare(FoldOperand, ComparisonOperator, FoldOperand),
    And(Box<FoldCondition>, Box<FoldCondition>),
    Or(Box<FoldCondition>, Box<FoldCondition>),
    Not(Box<FoldCondition>),
}

/// How one query folds storage's column batches into its result.
#[derive(Default)]
struct FoldPlan {
    /// The stored fields the scan decodes.
    fields: Vec<String>,
    /// Filters storage does not evaluate.
    residual: Vec<Condition>,
    keys: Vec<RowInput>,
    /// The names a group row answers to, and the key each one holds.
    key_names: Vec<(String, usize)>,
    aggregates: Vec<FoldAggregate>,
    outputs: Vec<(String, FoldOutput)>,
    having: Option<FoldCondition>,
    /// The names in [`STATISTICS`] that are still the library's own, and so
    /// may be computed here.
    statistics: Vec<&'static str>,
    /// How many `RowInput::Through` inputs there are.
    memos: usize,
}

/// A value computed for the row in hand: its own, or one remembered for the
/// reference it was reached through.
enum Held {
    Owned(Value),
    Remembered(usize),
}

impl FoldPlan {
    /// The scan column for a stored field, added on first use.
    fn slot(&mut self, schema: &Schema, name: &str) -> Option<usize> {
        if !schema.fields.contains_key(name) || DocumentSystemField::from_name(name).is_some() {
            return None;
        }
        Some(
            self.fields
                .iter()
                .position(|known| known == name)
                .unwrap_or_else(|| {
                    self.fields.push(name.to_string());
                    self.fields.len() - 1
                }),
        )
    }

    fn input(&mut self, schema: &Schema, path: &[String]) -> Option<RowInput> {
        match path {
            [] => None,
            [first, ..] if first == "*" => None,
            [name] => Some(match self.slot(schema, name) {
                Some(slot) => RowInput::Slot(slot),
                None => RowInput::Path(FieldAccess {
                    path: path.to_vec(),
                }),
            }),
            [first, ..] => {
                let mut declared = schema.fields.get(first);
                while let Some(FieldType::Optional(inner)) = declared {
                    declared = Some(inner);
                }
                let path = FieldAccess {
                    path: path.to_vec(),
                };
                Some(match (declared, self.slot(schema, first)) {
                    (Some(FieldType::Reference(_)), Some(slot)) => {
                        self.memos += 1;
                        RowInput::Through {
                            slot,
                            memo: self.memos - 1,
                            path,
                        }
                    }
                    _ => RowInput::Path(path),
                })
            }
        }
    }

    fn name_key(&mut self, name: String, position: usize, replace: bool) {
        match self.key_names.iter_mut().find(|(known, _)| *known == name) {
            Some(entry) if replace => entry.1 = position,
            Some(_) => {}
            None => self.key_names.push((name, position)),
        }
    }

    fn key_named(&self, name: &str) -> Option<usize> {
        self.key_names
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, position)| *position)
    }

    /// Whether any part needs the evaluator, and so a row to give it.
    fn needs_row(&self) -> bool {
        let evaluated = |input: &RowInput| {
            !matches!(input, RowInput::Rows | RowInput::Slot(_) | RowInput::Outer(_) | RowInput::Itself)
        };
        !self.residual.is_empty()
            || self.keys.iter().any(evaluated)
            || self
                .aggregates
                .iter()
                .any(|aggregate| evaluated(&aggregate.input) || !aggregate.filters.is_empty())
    }
}

#[derive(Clone, Copy)]
enum AggregateKind {
    /// `count()`
    Rows,
    /// `count(.field)`
    NonNull,
    Sum,
    Avg,
    Min,
    Max,
    /// `variance` and `stddev` of a number field, over a sample or, `whole`,
    /// over all of it; `root` for the two standard deviations.
    Spread { whole: bool, root: bool },
}

/// The standard library's statistics that a fold computes, with what
/// [`AggregateKind::Spread`] is for each.
const STATISTICS: [(&str, bool, bool); 4] = [
    ("variance", false, false),
    ("stddev", false, true),
    ("variance_pop", true, false),
    ("stddev_pop", true, true),
];

impl AggregateKind {
    fn named(function: &str, counts_rows: bool) -> Option<Self> {
        Some(match function {
            "count" if counts_rows => Self::Rows,
            "count" => Self::NonNull,
            "sum" => Self::Sum,
            "avg" => Self::Avg,
            "min" => Self::Min,
            "max" => Self::Max,
            _ => return None,
        })
    }
}

/// The running state of one aggregate. Its results must equal what
/// `aggregate_rows` computes for the same inputs.
struct Accumulator {
    kind: AggregateKind,
    count: i64,
    integer_sum: i64,
    float_sum: f64,
    has_float: bool,
    extreme: Option<Value>,
    /// The values of a `Spread`, which needs their mean before it can use them.
    numbers: Vec<f64>,
    /// A `Spread` met something the library's definition has to judge: the
    /// whole query is for the general way.
    declined: bool,
}

impl Accumulator {
    fn new(kind: AggregateKind) -> Self {
        Self {
            kind,
            count: 0,
            integer_sum: 0,
            float_sum: 0.0,
            has_float: false,
            extreme: None,
            numbers: Vec::new(),
            declined: false,
        }
    }

    fn push(&mut self, value: Option<ProjectedValueRef<'_>>) -> OQLResult<()> {
        let value = match value {
            None | Some(ProjectedValueRef::Null) | Some(ProjectedValueRef::Value(Value::Null)) => {
                return Ok(())
            }
            Some(value) => value,
        };
        let number = match value {
            ProjectedValueRef::Integer(integer) => Some(Ok(integer)),
            ProjectedValueRef::Value(Value::Integer(integer)) => Some(Ok(*integer)),
            ProjectedValueRef::Float(float) => Some(Err(float)),
            ProjectedValueRef::Value(Value::Float(float)) => Some(Err(*float)),
            _ => None,
        };
        match self.kind {
            AggregateKind::Spread { .. } => match number {
                Some(Ok(integer)) => match self.integer_sum.checked_add(integer) {
                    Some(sum) => {
                        self.integer_sum = sum;
                        self.numbers.push(integer as f64);
                    }
                    None => self.declined = true,
                },
                Some(Err(float)) => {
                    self.float_sum += float;
                    self.numbers.push(float);
                }
                None => self.declined = true,
            },
            AggregateKind::Rows => self.count += 1,
            AggregateKind::NonNull => self.count += 1,
            AggregateKind::Sum => match number {
                Some(Ok(integer)) => {
                    if self.has_float {
                        self.float_sum += integer as f64;
                    } else {
                        self.integer_sum =
                            self.integer_sum.checked_add(integer).ok_or_else(|| {
                                OQLError::FunctionError {
                                    message: "Integer overflow evaluating sum()".to_string(),
                                }
                            })?;
                    }
                    self.count += 1;
                }
                Some(Err(float)) => {
                    if self.has_float {
                        self.float_sum += float;
                    } else {
                        self.float_sum = self.integer_sum as f64 + float;
                        self.has_float = true;
                    }
                    self.count += 1;
                }
                None => return Err(Self::not_numeric(value)),
            },
            AggregateKind::Avg => match number {
                Some(Ok(integer)) => {
                    self.float_sum += integer as f64;
                    self.count += 1;
                }
                Some(Err(float)) => {
                    self.float_sum += float;
                    self.count += 1;
                }
                None => return Err(Self::not_numeric(value)),
            },
            AggregateKind::Min | AggregateKind::Max => {
                let wanted = if matches!(self.kind, AggregateKind::Min) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                let candidate = value.to_owned();
                match &self.extreme {
                    None => self.extreme = Some(candidate),
                    Some(current) => {
                        if crate::value_semantics::compare(&candidate, current) == Some(wanted) {
                            self.extreme = Some(candidate);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn not_numeric(value: ProjectedValueRef<'_>) -> OQLError {
        // `sum(.items.qty)`: the path goes through a list on every row.
        if value.to_owned().type_name() == "List" {
            return OQLError::FunctionError {
                message: "this total is over the rows, and each row holds a list there. For each row's \
                          own total, ask the list: .items.sum(.qty), not sum(.items.qty)"
                    .to_string(),
            };
        }
        OQLError::TypeError {
            expected: "numeric type".to_string(),
            actual: value.to_owned().type_name().to_string(),
        }
    }

    fn finish(self) -> Value {
        match self.kind {
            AggregateKind::Rows | AggregateKind::NonNull => Value::Integer(self.count),
            AggregateKind::Sum => {
                if self.count == 0 {
                    Value::Integer(0)
                } else if self.has_float {
                    Value::Float(self.float_sum)
                } else {
                    Value::Integer(self.integer_sum)
                }
            }
            AggregateKind::Avg => {
                if self.count == 0 {
                    Value::Null
                } else {
                    Value::Float(self.float_sum / self.count as f64)
                }
            }
            AggregateKind::Min | AggregateKind::Max => self.extreme.unwrap_or(Value::Null),
            // In the order of `library_statistic`, so that the rounding is
            // its rounding.
            AggregateKind::Spread { whole, root } => {
                let count = self.numbers.len();
                if count < if whole { 1 } else { 2 } {
                    return Value::Null;
                }
                let mean = (self.float_sum + self.integer_sum as f64) / count as f64;
                let mut spread = 0.0;
                for number in &self.numbers {
                    spread += (number - mean) * (number - mean);
                }
                let variance = spread / (if whole { count } else { count - 1 }) as f64;
                Value::Float(if root { variance.sqrt() } else { variance })
            }
        }
    }
}

/// A group key component, borrowed from a column batch, in the form under
/// which equal OQL values are identical: a whole float is an integer.
#[derive(Hash, PartialEq)]
enum KeyAtom<'a> {
    Null,
    Boolean(bool),
    Integer(i64),
    Float(u64),
    Text(&'a str),
    Instant(i64),
    Reference(ObjRef),
}

#[derive(PartialEq)]
enum OwnedKeyAtom {
    Null,
    Boolean(bool),
    Integer(i64),
    Float(u64),
    Text(String),
    Instant(i64),
    Reference(ObjRef),
}

impl<'a> KeyAtom<'a> {
    /// `None` for a value that is not a scalar.
    fn of(value: Option<ProjectedValueRef<'a>>) -> Option<Self> {
        let number = |float: f64| {
            if float.fract() == 0.0 && float.abs() < 9_007_199_254_740_992.0 {
                KeyAtom::Integer(float as i64)
            } else {
                KeyAtom::Float(float.to_bits())
            }
        };
        Some(match value {
            None | Some(ProjectedValueRef::Null) => KeyAtom::Null,
            Some(ProjectedValueRef::Boolean(value)) => KeyAtom::Boolean(value),
            Some(ProjectedValueRef::Integer(value)) => KeyAtom::Integer(value),
            Some(ProjectedValueRef::Float(value)) => number(value),
            Some(ProjectedValueRef::String(value)) => KeyAtom::Text(value),
            Some(ProjectedValueRef::DateTime(value)) => KeyAtom::Instant(value.timestamp_micros()),
            Some(ProjectedValueRef::Reference(value)) => KeyAtom::Reference(value),
            Some(ProjectedValueRef::Value(value)) => match value {
                Value::Null => KeyAtom::Null,
                Value::Boolean(value) => KeyAtom::Boolean(*value),
                Value::Integer(value) => KeyAtom::Integer(*value),
                Value::Float(value) => number(*value),
                Value::String(value) => KeyAtom::Text(value),
                Value::DateTime(value) => KeyAtom::Instant(value.timestamp_micros()),
                Value::Reference(value) => KeyAtom::Reference(*value),
                _ => return None,
            },
        })
    }

    fn owned(&self) -> OwnedKeyAtom {
        match self {
            KeyAtom::Null => OwnedKeyAtom::Null,
            KeyAtom::Boolean(value) => OwnedKeyAtom::Boolean(*value),
            KeyAtom::Integer(value) => OwnedKeyAtom::Integer(*value),
            KeyAtom::Float(value) => OwnedKeyAtom::Float(*value),
            KeyAtom::Text(value) => OwnedKeyAtom::Text((*value).to_string()),
            KeyAtom::Instant(value) => OwnedKeyAtom::Instant(*value),
            KeyAtom::Reference(value) => OwnedKeyAtom::Reference(*value),
        }
    }

    fn same(&self, owned: &OwnedKeyAtom) -> bool {
        match (self, owned) {
            (KeyAtom::Null, OwnedKeyAtom::Null) => true,
            (KeyAtom::Boolean(a), OwnedKeyAtom::Boolean(b)) => a == b,
            (KeyAtom::Integer(a), OwnedKeyAtom::Integer(b)) => a == b,
            (KeyAtom::Float(a), OwnedKeyAtom::Float(b)) => a == b,
            (KeyAtom::Text(a), OwnedKeyAtom::Text(b)) => *a == b.as_str(),
            (KeyAtom::Instant(a), OwnedKeyAtom::Instant(b)) => a == b,
            (KeyAtom::Reference(a), OwnedKeyAtom::Reference(b)) => a == b,
            _ => false,
        }
    }
}

/// One group of a column-batch aggregation.
struct ColumnGroup {
    /// The key as first seen, which is what the result reports.
    key: Vec<Value>,
    atoms: Vec<OwnedKeyAtom>,
    accumulators: Vec<Accumulator>,
}

/// Work that can be shared by everything one statement evaluates.
///
/// A statement reads a consistent picture of the database: its own writes
/// are published only once it has computed them. So within one statement a
/// schema cannot change and a nested query with the same text has the same
/// answer, however many rows ask for it.
impl StatementScope {
    /// Hold a group's source rows for the rest of the statement and return
    /// the key they can be found under.
    fn keep_group_rows(rows: Vec<Document>) -> String {
        STATEMENT.with(|scope| {
            let mut scope = scope.borrow_mut();
            let key = format!("group-{}", scope.group_rows.len());
            scope.group_rows.insert(key.clone(), Arc::new(rows));
            key
        })
    }

    fn group_rows(key: &str) -> Option<Arc<Vec<Document>>> {
        STATEMENT.with(|scope| scope.borrow().group_rows.get(key).cloned())
    }
}

#[derive(Default)]
struct StatementScope {
    walk_membership: HashMap<(ObjRef, String, String), bool>,
    walk_counts: (i64, i64),
    /// Nested statements in progress on this thread; the scope is live
    /// while this is non-zero.
    depth: usize,
    /// Results of nested queries, keyed by the query after the enclosing
    /// row's values were substituted into it.
    nested_results: HashMap<String, Value>,
    schemas: HashMap<String, Option<Arc<Schema>>>,
    schema_names: Option<Arc<Vec<String>>>,
    /// The source rows of each group produced by `group_by`.
    group_rows: HashMap<String, Arc<Vec<Document>>>,
    /// Documents reached through a reference.
    referenced: crate::storage_engine::ByObjRef<Option<Arc<Document>>>,
    /// By the collection asked from, then the name.
    reverse_relationships: HashMap<String, HashMap<String, ReverseRelationship>>,
    /// Per relationship and filter: how many referring documents each
    /// document has.
    related_counts: HashMap<Arc<str>, RelatedCounts>,
    /// The name each relationship question's tally goes under, by where
    /// the question's operations are.
    related_keys: HashMap<(usize, usize), (Vec<Operation>, String, String, Arc<str>)>,
    /// What a nested expression's operations read, by where they are.
    fields_read: HashMap<(usize, usize), (Vec<Operation>, Option<Arc<[String]>>)>,
    /// Answers of collection expressions that start by following a
    /// reference, by the document referred to and what was asked of it.
    through_reference: HashMap<(u64, Vec<u8>), Value>,
    /// Whether a nested expression's operations read anything as
    /// `name.field`, by where they are.
    names_rows: HashMap<(usize, usize), (Vec<Operation>, bool)>,
    /// For a collection and a name its rows may lack: whether the name is
    /// a relationship to it.
    relationship_names: HashMap<String, HashMap<String, bool>>,
    /// The rows of one collection that refer to one named document,
    /// arranged by the document they refer to through another field.
    also_referring: HashMap<String, Arc<HashMap<String, Vec<Arc<Document>>>>>,
}

/// Rows answered through the index before a tally is worth a scan.
const ROWS_BEFORE_TALLY: usize = 64;

/// What a filter asks of each row's related rows.
struct RelatedQuestion<'a> {
    relationship: &'a str,
    filters: &'a [Operation],
    /// `exists()`, and otherwise `count()`.
    exists: bool,
    operator: &'a ComparisonOperator,
    wanted: Value,
}

/// What a filter tests, in the order its answers are held.
#[derive(Default)]
struct RelatedParts<'a> {
    leaves: Vec<RelatedLeaf>,
    questions: Vec<RelatedQuestion<'a>>,
    /// The fields compared, each once.
    fields: Vec<String>,
    /// Each comparison: its field's place in `fields`, how, and with what.
    comparisons: Vec<(usize, &'a ComparisonOperator, Value)>,
}

/// One test of a filter, named by its place among its kind.
enum RelatedLeaf {
    Question(usize),
    Comparison(usize),
}

/// How a filter puts its tests together. Each is named by its place among
/// the answers.
enum RelatedTest {
    Leaf(usize),
    And(Box<RelatedTest>, Box<RelatedTest>),
    Or(Box<RelatedTest>, Box<RelatedTest>),
    Not(Box<RelatedTest>),
}

impl RelatedTest {
    fn passes(&self, answers: &[bool]) -> bool {
        match self {
            Self::Leaf(leaf) => answers[*leaf],
            Self::And(left, right) => left.passes(answers) && right.passes(answers),
            Self::Or(left, right) => left.passes(answers) || right.passes(answers),
            Self::Not(inner) => !inner.passes(answers),
        }
    }

    /// The rows for which this is true, and those for which it is false,
    /// knowing only the comparisons' answers in `holds`: a bit for each
    /// row, in `words` words. A row in neither turns on a question.
    fn decided(&self, leaves: &[RelatedLeaf], holds: &[Vec<u64>], words: usize) -> (Vec<u64>, Vec<u64>) {
        let join = |left: &Self, right: &Self, and: bool| {
            let (mut yes, mut no) = left.decided(leaves, holds, words);
            let (other_yes, other_no) = right.decided(leaves, holds, words);
            for word in 0..words {
                if and {
                    yes[word] &= other_yes[word];
                    no[word] |= other_no[word];
                } else {
                    yes[word] |= other_yes[word];
                    no[word] &= other_no[word];
                }
            }
            (yes, no)
        };
        match self {
            Self::Leaf(leaf) => match leaves[*leaf] {
                RelatedLeaf::Comparison(comparison) => {
                    let held = holds[comparison].clone();
                    let not_held = held.iter().map(|word| !word).collect();
                    (held, not_held)
                }
                RelatedLeaf::Question(_) => (vec![0; words], vec![0; words]),
            },
            Self::And(left, right) => join(left, right, true),
            Self::Or(left, right) => join(left, right, false),
            Self::Not(inner) => {
                let (yes, no) = inner.decided(leaves, holds, words);
                (no, yes)
            }
        }
    }
}

/// The state of one relationship tally within a statement.
enum RelatedCounts {
    /// Rows that have asked so far, each answered through the index.
    Asked(usize),
    Ready(Arc<HashMap<ObjRef, Value>>),
    /// One pass cannot answer this; keep using the index.
    Unavailable,
}

thread_local! {
    static STATEMENT: std::cell::RefCell<StatementScope> =
        std::cell::RefCell::new(StatementScope::default());
}

/// Keeps the statement scope alive for the duration of one statement and
/// discards it afterwards, so nothing cached outlives the data it reflects.
struct StatementGuard;

impl StatementGuard {
    fn enter() -> Self {
        let outermost = STATEMENT.with(|scope| {
            let mut scope = scope.borrow_mut();
            scope.depth += 1;
            scope.depth == 1
        });
        if outermost {
            crate::storage::statement_begins();
            crate::functions::statement_time_begins();
        }
        Self
    }

    fn active() -> bool {
        STATEMENT.with(|scope| scope.borrow().depth > 0)
    }
}

impl Drop for StatementGuard {
    fn drop(&mut self) {
        STATEMENT.with(|scope| {
            let mut scope = scope.borrow_mut();
            scope.depth -= 1;
            if scope.depth == 0 {
                *scope = StatementScope::default();
                crate::functions::statement_time_ends();
            }
        });
    }
}

/// Everything a delete will do, decided before any of it is done.
#[derive(Default)]
struct DeletePlan {
    /// Documents being deleted, directly or by cascade.
    deleted: HashSet<(String, String)>,
    /// Documents deleted because something they refer to is being deleted.
    cascaded: Vec<Document>,
    /// Referring documents whose reference is cleared instead.
    nullified: HashMap<(String, String), Document>,
}

/// What an aggregate function ranges over.
#[derive(Debug, Clone)]
enum AggregateInput {
    /// `count()`: the rows themselves.
    AllRows,
    /// A stored path, `sum(.amount)`.
    Path(Vec<String>),
    /// A value computed per row, `sum(.price * .qty)`.
    Expression(Expression),
}

/// One row of a collection being assembled from a path or a value.
struct SourceRow {
    document: Document,
    /// True for a document held by a collection, which has a schema and an
    /// identity that other documents can reference. False for an object or
    /// scalar embedded in another document.
    stored: bool,
    /// The row itself when it is the store's own copy, in which case
    /// `document` is empty.
    lent: Option<Arc<Document>>,
}

impl SourceRow {
    fn stored(document: Document) -> Self {
        Self {
            document,
            stored: true,
            lent: None,
        }
    }

    fn embedded(document: Document) -> Self {
        Self {
            document,
            stored: false,
            lent: None,
        }
    }

    /// A stored row that the store still holds.
    fn lent(document: Arc<Document>) -> Self {
        Self {
            document: Document {
                id: String::new(),
                schema: String::new().into(),
                fields: crate::document::Fields::default(),
                created_at: document.created_at,
                updated_at: document.updated_at,
                version: document.version,
            },
            stored: true,
            lent: Some(document),
        }
    }

    fn row(&self) -> &Document {
        self.lent.as_deref().unwrap_or(&self.document)
    }

    fn into_document(self) -> Document {
        match self.lent {
            Some(lent) => lent.as_ref().clone(),
            None => self.document,
        }
    }
}

/// `text <operator> wanted` for two pieces of text, as
/// [`crate::value_semantics::matches`] decides it. `None` for an
/// operator this does not cover.
pub(crate) fn text_matches(text: &str, operator: &ComparisonOperator, wanted: &str) -> Option<bool> {
    Some(match operator {
        ComparisonOperator::Equal => text == wanted,
        ComparisonOperator::NotEqual => text != wanted,
        ComparisonOperator::LessThan => text < wanted,
        ComparisonOperator::GreaterThan => text > wanted,
        ComparisonOperator::LessEqual => text <= wanted,
        ComparisonOperator::GreaterEqual => text >= wanted,
        ComparisonOperator::Contains => text.contains(wanted),
        ComparisonOperator::StartsWith => text.starts_with(wanted),
        ComparisonOperator::EndsWith => text.ends_with(wanted),
        _ => return None,
    })
}

impl<S: DocumentStore> crate::compiled::Stored for QueryExecutor<S> {
    fn schema(&self, name: &str) -> Option<Arc<Schema>> {
        self.schema_of(name).ok().flatten()
    }

    fn relationship(&self, schema: &str, name: &str) -> Option<(String, Option<String>)> {
        match self.reverse_relationship(schema, name).ok()? {
            ReverseRelationship::Declared { source, field } => Some((source, field)),
            _ => None,
        }
    }

    fn object_ref(&self, row: &Document) -> Option<ObjRef> {
        self.store.object_ref_of(&row.schema, &row.id).ok().flatten()
    }

    fn place(&self, collection: &str, id: &str) -> Option<ObjRef> {
        // A transaction's own writes may move an id from one row to another.
        if self.store.has_pending_writes().ok()? {
            return None;
        }
        self.store.object_ref_of(collection, &id.into()).ok()?
    }

    fn row(&self, at: ObjRef) -> Option<Arc<Document>> {
        self.referenced_document(&at).ok().flatten()
    }

    fn referrers(&self, target: ObjRef, source: &str, field: Option<&str>) -> Option<Vec<ObjRef>> {
        self.store.walk_referrers(&[target], source, field).ok().flatten()?.pop()
    }

    fn literal(&self, literal: &Literal) -> Value {
        self.literal_to_value(literal)
    }

    fn names_row(&self, operation: &Operation, collection: &str) -> bool {
        Self::operation_names(operation, collection)
    }
}

/// More routes than this is a query that will not end.
const MOST_ROUTES: usize = 1_000_000;

fn too_many_routes() -> OQLError {
    OQLError::FunctionError {
        message: format!(
            "routes found more than {MOST_ROUTES} routes; give it a depth, as in \
             routes(.path, 5), or start from fewer rows"
        ),
    }
}

/// A row as one entry of a walk's path: what it holds, less what the walk
/// itself put there.
fn on_walk_path(row: &Document) -> Value {
    let mut fields = row.fields.clone();
    fields.remove(WALK_PATH_FIELD);
    fields.remove(ORIGIN_FIELD);
    Value::Object(fields)
}

/// The fields of a walk's path that are read, and the shape last cut to
/// them.
struct KeptOnPath {
    names: Vec<String>,
    projection: Option<crate::fields::Projection>,
}

/// [`on_walk_path`], of which only the `kept` fields are read.
fn kept_on_walk_path(row: &Document, kept: Option<&mut KeptOnPath>) -> Value {
    match kept {
        Some(kept) => Value::Object(row.fields.projected(&kept.names, &mut kept.projection)),
        None => on_walk_path(row),
    }
}

/// The fields of a walk's path that `operations` read, or `None` when they
/// may read a whole entry of it: every mention of `_path` has to name a
/// field after it, as in `._path.budget.sum()`.
fn walk_path_fields_read(operations: &[Operation]) -> Option<Vec<String>> {
    fn look(node: &serde_json::Value, read: &mut HashSet<String>) -> bool {
        match node {
            serde_json::Value::String(text) => text != WALK_PATH_FIELD,
            serde_json::Value::Array(items) => items.iter().all(|item| look(item, read)),
            serde_json::Value::Object(entries) => entries.iter().all(|(key, value)| {
                if key == "path" {
                    if let Some([first, field, rest @ ..]) = value.as_array().map(Vec::as_slice) {
                        if first.as_str() == Some(WALK_PATH_FIELD) {
                            let Some(field) = field.as_str() else {
                                return false;
                            };
                            read.insert(field.to_string());
                            return rest.iter().all(|item| look(item, read));
                        }
                    }
                }
                key != WALK_PATH_FIELD && look(value, read)
            }),
            _ => true,
        }
    }
    let mut read = HashSet::new();
    let tree = serde_json::to_value(operations).ok()?;
    look(&tree, &mut read).then(|| {
        read.insert("id".to_string());
        read.remove(WALK_PATH_FIELD);
        read.remove(ORIGIN_FIELD);
        read.into_iter().collect()
    })
}

/// The way to a row, given the way to the row it was reached from, each
/// entry holding the `kept` fields, or all when none are named.
fn walk_way(
    from: &Document,
    between: Vec<Value>,
    found: &Document,
    mut kept: Option<&mut KeptOnPath>,
) -> Value {
    let mut way = match from.fields.get(WALK_PATH_FIELD) {
        Some(Value::List(way)) => way.clone(),
        _ => vec![kept_on_walk_path(from, kept.as_deref_mut())],
    };
    way.extend(between);
    way.push(kept_on_walk_path(found, kept));
    Value::List(way)
}

/// One name of a walk's path, resolved against the schema it is taken from.
enum Hop {
    /// Along a reference field the row holds.
    Reference(String),
    /// To the rows of `source` that refer to the row.
    Referrers {
        source: String,
        field: Option<String>,
    },
}

/// Where a walk reached a row from: a starting row, or a row it had reached.
#[derive(Clone, Copy)]
enum Came {
    Start(usize),
    Row(usize),
}

/// What a name means on a stored row that has no field of that name.
#[derive(Clone)]
enum ReverseRelationship {
    /// Documents of `source` refer to the row: through `field` when the
    /// relationship was named with `as`, or through any field when it is
    /// reached by the name of the referring collection.
    Declared {
        source: String,
        field: Option<String>,
    },
    /// The row's schema declares the field; this row just has no value.
    AbsentField,
    /// The row's collection has no schema, so nothing can be ruled out.
    Unknowable,
    /// Neither a field nor a referencing collection: a mistake in the query.
    Unknown,
}

/// The rows a block starts from, found from one of its captures.
struct ReachedBack {
    rows: Vec<Document>,
    /// The capture they were found from.
    name: String,
    /// The read of that capture's collection that found them.
    reads: OQLQuery,
    /// How many starting rows this was expected to leave, of how many the
    /// collection holds, when the store could count them.
    expected: Option<(u64, u64)>,
}

/// One step of a path, as it is taken backwards.
#[derive(Clone)]
enum BackStep {
    /// The step followed `field` of a row of `source` to a row of
    /// `target`: back from the row reached, to the rows of `source` that
    /// hold it there.
    Holders { source: String, field: String, target: String },
    /// The step went to the rows that refer through `field`: back from
    /// such a row, along `field`.
    Along { field: String },
}

/// Parameter bindings of the user function currently being evaluated.
#[derive(Default)]
struct CallFrame {
    /// Parameters bound to ordinary values.
    values: crate::document::Fields,
    /// Parameters bound to a whole row, so `p.team.name` keeps full path
    /// semantics, including reference traversal.
    rows: HashMap<String, Document>,
    /// Parameters bound to a collection of rows.
    collections: HashMap<String, Arc<Vec<Document>>>,
    /// The values of the function's local names that have been worked out.
    locals: HashMap<i64, Value>,
}

thread_local! {
    /// One frame per active user-function call on this thread. Only the top
    /// frame is visible, which gives each call its own lexical scope.
    static CALL_FRAMES: std::cell::RefCell<Vec<CallFrame>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Calls nested deeper than this are reported as runaway recursion rather
/// than overflowing the stack.
const MAX_FUNCTION_CALL_DEPTH: usize = 48;

impl CallFrame {
    fn value(name: &str) -> Option<Value> {
        CALL_FRAMES.with(|frames| {
            frames
                .borrow()
                .last()
                .and_then(|frame| frame.values.get(name).cloned())
        })
    }

    fn collection(name: &str) -> Option<Arc<Vec<Document>>> {
        CALL_FRAMES.with(|frames| {
            frames
                .borrow()
                .last()
                .and_then(|frame| frame.collections.get(name).cloned())
        })
    }

    fn row(name: &str) -> Option<Document> {
        CALL_FRAMES.with(|frames| {
            frames
                .borrow()
                .last()
                .and_then(|frame| frame.rows.get(name).cloned())
        })
    }

    /// Whether a user function is being evaluated on this thread.
    fn any_active() -> bool {
        CALL_FRAMES.with(|frames| !frames.borrow().is_empty())
    }

    fn is_row(name: &str) -> bool {
        CALL_FRAMES.with(|frames| {
            frames
                .borrow()
                .last()
                .is_some_and(|frame| frame.rows.contains_key(name))
        })
    }
}

/// Pops the call frame when the function body finishes, including on error.
struct CallFrameGuard;

impl CallFrameGuard {
    fn enter(frame: CallFrame, function: &str) -> OQLResult<Self> {
        CALL_FRAMES.with(|frames| {
            let mut frames = frames.borrow_mut();
            if frames.len() >= MAX_FUNCTION_CALL_DEPTH {
                return Err(OQLError::FunctionError {
                    message: format!(
                        "function '{function}' exceeded the maximum call depth of \
                         {MAX_FUNCTION_CALL_DEPTH}; check for unbounded recursion"
                    ),
                });
            }
            frames.push(frame);
            Ok(Self)
        })
    }
}

impl Drop for CallFrameGuard {
    fn drop(&mut self) {
        CALL_FRAMES.with(|frames| {
            frames.borrow_mut().pop();
        });
    }
}

thread_local! {
    /// The `$name` values of the queries being run on this thread, innermost last. A function's
    /// body is not part of the query that calls it, so it reads its parameters from here.
    static QUERY_PARAMETERS: std::cell::RefCell<Vec<Vec<(String, Expression)>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct QueryParametersGuard;

impl QueryParametersGuard {
    fn enter(parameters: Vec<(String, Expression)>) -> Self {
        QUERY_PARAMETERS.with(|stack| stack.borrow_mut().push(parameters));
        Self
    }

    /// The value given to `$name` (written with its `$`) by the query being run.
    fn expression(name: &str) -> Option<Expression> {
        QUERY_PARAMETERS.with(|stack| {
            stack.borrow().last().and_then(|parameters| {
                parameters
                    .iter()
                    .find(|(given, _)| given == name)
                    .map(|(_, value)| value.clone())
            })
        })
    }
}

impl Drop for QueryParametersGuard {
    fn drop(&mut self) {
        QUERY_PARAMETERS.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::parser::parse_oql;
    use crate::storage::RustStore;
    use std::collections::HashMap;
    use tempfile::TempDir;

    /// A path through a reference read as one storage could test once held
    /// the whole filter back from the columns, five times slower.
    #[test]
    fn only_a_path_into_an_object_of_the_row_is_tested_by_storage() {
        use crate::schema::ReferenceType;
        let project = FieldType::Reference(ReferenceType::new("projects".into()));
        let schema = Schema::new(
            "tasks".into(),
            HashMap::from([
                ("state".into(), FieldType::String),
                ("project".into(), project.clone()),
                ("meta".into(), FieldType::Object),
                ("extra".into(), FieldType::Optional(Box::new(FieldType::Object))),
                ("parent".into(), FieldType::Optional(Box::new(project))),
            ]),
        );
        let query = |text: &str| parse_oql(text).unwrap();
        let safe = |filter: &str, schema: Option<&Schema>| {
            let query = query(&format!("tasks.where {{ {filter} }}"));
            let Some(Operation::Where(block)) = query.operations.first() else {
                panic!("no filter in {filter}");
            };
            QueryExecutor::<RustStore>::is_pipeline_safe_condition(&block.condition, schema)
        };
        for filter in [".state == \"open\"", ".meta.kind == \"a\"", ".extra.depth.n > 1"] {
            assert!(safe(filter, Some(&schema)), "{filter}");
        }
        for filter in [".project.org == \"g00\"", ".parent.state == \"open\"", ".missing.x == 1"] {
            assert!(!safe(filter, Some(&schema)), "{filter}");
        }
        assert!(!safe(".meta.kind == \"a\"", None));

        // The row's own field is tested first, and the reference is followed
        // only for the rows that pass.
        let written = query("tasks.where { .project.org == \"g00\" && .state == \"open\" }");
        let reordered = QueryExecutor::<RustStore>::storage_filter_first(&written, Some(&schema))
            .expect("the filter is split");
        let wanted = query("tasks.where { .state == \"open\" }.where { .project.org == \"g00\" }");
        assert_eq!(reordered.operations, wanted.operations);
    }

    fn create_test_executor() -> (QueryExecutor<RustStore>, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.owl");
        let store = Arc::new(RustStore::new(path.to_str().unwrap(), 10 * 1024 * 1024).unwrap());
        let executor = QueryExecutor::new_with_real_clock(store);
        (executor, temp_dir)
    }

    /// Every kind of expression, each holding each of the others, with
    /// fields, bare names and calls inside.
    fn every_expression() -> Vec<Expression> {
        use crate::parser::{BinaryOperator, Literal, MatchArm, MatchPattern, ObjectField};

        let mut next = 0;
        let mut field = || {
            next += 1;
            Expression::FieldAccess(FieldAccess { path: vec![format!("f{next}"), "then".into()] })
        };
        let count = || Expression::FunctionCall { name: "count".into(), args: Vec::new() };
        // Each form around two expressions, so that both places are walked.
        type Around = fn(Box<Expression>, Box<Expression>, Box<Condition>) -> Expression;
        let forms: Vec<Around> = vec![
            |a, b, _| Expression::FunctionCall { name: "count".into(), args: vec![*a, *b] },
            |a, b, c| Expression::IfThenElse { condition: c, then_expr: a, else_expr: b },
            |a, b, c| Expression::Match {
                expr: a,
                arms: vec![MatchArm {
                    pattern: MatchPattern::Guard(c.clone()),
                    guard: Some(*c),
                    body: *b,
                }],
            },
            |a, b, _| Expression::LogicalAnd(a, b),
            |a, b, _| Expression::LogicalOr(a, b),
            |a, _, _| Expression::LogicalNot(a),
            |a, b, _| Expression::BinaryOp { left: a, operator: BinaryOperator::Add, right: b },
            |a, b, _| Expression::ArrayAccess { array: a, index: b },
            |a, _, _| Expression::ChainedAccess { base: a, field: "g".into() },
            |a, b, _| Expression::Block(vec![*a, *b]),
            |a, b, _| Expression::ArrayLiteral(vec![*a, *b]),
            |a, b, _| {
                Expression::ObjectLiteral(vec![
                    ObjectField { name: "x".into(), value: *a },
                    ObjectField { name: "y".into(), value: *b },
                ])
            },
            |_, _, c| Expression::ConditionExpr(c),
            |a, b, _| Expression::CollectionExpression {
                source: a,
                operations: vec![Operation::Sort(SortBlock {
                    fields: vec![crate::parser::SortField {
                        expression: *b,
                        direction: crate::parser::SortDirection::Asc,
                    }],
                })],
            },
            |_, _, c| Expression::QueryExpression {
                query: OQLQuery {
                    collection: "other".into(),
                    operations: vec![Operation::Where(crate::parser::WhereBlock { condition: *c })], ..Default::default()
                },
            },
        ];
        let mut expressions = vec![
            field(),
            count(),
            Expression::Identifier("name".into()),
            Expression::Literal(Literal::Null),
        ];
        for outer in &forms {
            for inner in &forms {
                for leaf in [field(), count()] {
                    let condition = Box::new(equal(leaf.clone(), field()));
                    let nested = inner(Box::new(leaf), Box::new(field()), condition.clone());
                    expressions.push(outer(Box::new(nested), Box::new(field()), condition));
                }
            }
        }
        expressions
    }

    fn equal(left: Expression, right: Expression) -> Condition {
        Condition::Comparison {
            left,
            operator: crate::parser::ComparisonOperator::Equal,
            right,
        }
    }

    /// The walk of a query's own names and bare `count()` calls, held to
    /// what a walk of the query's serialised form finds: every kind of
    /// expression, each holding the next.
    #[test]
    fn walking_a_query_agrees_with_walking_its_serialised_form() {
        fn serialised_names(node: &serde_json::Value, names: &mut Vec<String>) {
            match node {
                serde_json::Value::Object(fields) => {
                    if let Some(path) = fields
                        .get("FieldAccess")
                        .and_then(|access| access.get("path"))
                        .and_then(|path| path.as_array())
                    {
                        names.extend(path.first().and_then(|name| name.as_str()).map(String::from));
                    }
                    for (key, value) in fields {
                        match key.as_str() {
                            "QueryExpression" => {}
                            "CollectionExpression" => {
                                if let Some(source) = value.get("source") {
                                    serialised_names(source, names);
                                }
                            }
                            _ => serialised_names(value, names),
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| serialised_names(item, names))
                }
                _ => {}
            }
        }

        for expression in every_expression() {
            let tree = serde_json::to_value(&expression).unwrap();
            let mut expected = Vec::new();
            serialised_names(&tree, &mut expected);
            let mut names = Vec::new();
            QueryExecutor::<RustStore>::first_names(&expression, &mut names);
            assert_eq!(names, expected, "{expression:?}");

            fn serialised_count(node: &serde_json::Value) -> bool {
                match node {
                    serde_json::Value::Object(fields) => {
                        let bare = fields.get("FunctionCall").is_some_and(|call| {
                            call["name"] == "count" && call["args"].as_array().is_some_and(Vec::is_empty)
                        });
                        bare || fields.iter().any(|(key, value)| {
                            !matches!(key.as_str(), "CollectionExpression" | "QueryExpression")
                                && serialised_count(value)
                        })
                    }
                    serde_json::Value::Array(items) => items.iter().any(serialised_count),
                    _ => false,
                }
            }
            let condition = equal(expression, Expression::Literal(crate::parser::Literal::Null));
            assert_eq!(
                QueryExecutor::<RustStore>::counts_nothing(&condition),
                serialised_count(&serde_json::to_value(&condition).unwrap()),
                "{condition:?}"
            );
        }
    }

    fn serialised_read(
        node: &serde_json::Value,
        user_function: &dyn Fn(&str) -> bool,
        fields: &mut HashSet<String>,
    ) -> bool {
        match node {
            serde_json::Value::Object(object) => {
                // Any `{ path: [..] }`: a field access, an aggregate's
                // path, a group key, a step.
                if let Some(path) = object.get("path").and_then(|path| path.as_array()) {
                    match path.first().and_then(|name| name.as_str()) {
                        None | Some("*") => return false,
                        Some(first) => {
                            fields.insert(first.to_string());
                        }
                    }
                }
                if let Some(name) = object.get("Identifier").and_then(|name| name.as_str()) {
                    // A bare name may be a field of the row. The marker
                    // for "the rows in hand" is not; it only matters
                    // when what it returns is left unshaped.
                    if name != crate::parser::CURRENT_ROWS
                        && name != crate::parser::OMITTED_FIELD
                        && !name.starts_with('$')
                    {
                        fields.insert(name.to_string());
                    }
                }
                if let Some(call) = object.get("FunctionCall") {
                    if call
                        .get("name")
                        .and_then(|name| name.as_str())
                        .is_some_and(user_function)
                    {
                        return false;
                    }
                }
                if let Some(access) = object.get("ChainedAccess") {
                    // `collection.field` inside a nested query reads
                    // that field of the enclosing row.
                    if let Some(field) = access.get("field").and_then(|field| field.as_str()) {
                        fields.insert(field.to_string());
                    }
                }
                if let Some(nested) = object.get("CollectionExpression") {
                    let over_rows_in_hand = nested
                        .get("source")
                        .and_then(|source| source.get("Identifier"))
                        .and_then(|name| name.as_str())
                        == Some(crate::parser::CURRENT_ROWS);
                    let shaped = nested
                        .get("operations")
                        .and_then(|operations| operations.as_array())
                        .is_some_and(|operations| {
                            operations.iter().any(|operation| {
                                [
                                    "Select", "Count", "Exists", "Sum", "Avg", "Min", "Max",
                                    "AggregateExpr", "Step", "GroupBy",
                                ]
                                .iter()
                                .any(|kind| {
                                    operation.get(kind).is_some()
                                        || operation.as_str() == Some(kind)
                                })
                            })
                        });
                    if over_rows_in_hand && !shaped {
                        return false;
                    }
                }
                object
                    .values()
                    .all(|value| serialised_read(value, user_function, fields))
            }
            serde_json::Value::Array(items) => items
                .iter()
                .all(|item| serialised_read(item, user_function, fields)),
            _ => true,
        }
    }

    /// The names a query reads of a row, held to what a walk of its
    /// serialised form finds, for every kind of operation and expression.
    #[test]
    fn listing_names_read_agrees_with_reading_the_serialised_form() {
        for operations in operations_holding(every_expression()) {
            assert_names_read_agree(&operations);
        }
    }

    fn assert_names_read_agree(operations: &[Operation]) {
        let user_function = |name: &str| name == "count";
        for operation in operations {
            let mut expected = HashSet::new();
            let tree = serde_json::to_value(operation).unwrap();
            let known = serialised_read(&tree, &user_function, &mut expected);
            let mut names = HashSet::new();
            assert_eq!(
                QueryExecutor::<RustStore>::names_read_by(operation, &user_function, &mut names),
                known,
                "{operation:?}"
            );
            // Names matter only when all of them are known.
            if known {
                assert_eq!(names, expected, "{operation:?}");
            }
        }
    }

    /// Operations of every kind, holding the expressions between them.
    fn operations_holding(expressions: Vec<Expression>) -> Vec<Vec<Operation>> {
        use crate::parser::*;
        let path = |name: &str| FieldAccess { path: vec![name.to_string()] };
        let paths = [path("p"), path("*"), FieldAccess { path: Vec::new() }];
        let mut all: Vec<Vec<Operation>> = Vec::new();
        for path in paths {
            all.push(vec![
                Operation::Step(path.clone()),
                Operation::Sum(path.clone()),
                Operation::Avg(path.clone()),
                Operation::Min(path.clone()),
                Operation::Max(path.clone()),
                Operation::GroupBy(GroupByBlock { fields: vec![path.clone()], computed: Vec::new() }),
                Operation::PartitionBy(GroupByBlock { fields: vec![path.clone()], computed: Vec::new() }),
                Operation::Walk { path, depth: None, every: false, paths: false },
            ]);
        }
        all.push(vec![
            Operation::Delete,
            Operation::Limit(1),
            Operation::Offset(1),
            Operation::Distinct,
            Operation::Explain,
            Operation::First,
            Operation::Exists,
            Operation::Count,
        ]);
        // Names no operation: an update, an object and a bare name.
        for name in ["name", "$bound", CURRENT_ROWS, OMITTED_FIELD] {
            all.push(vec![Operation::LimitExpr(Expression::Identifier(name.into()))]);
        }
        // A collection asked of the rows in hand, shaped or not.
        for operations in [Vec::new(), vec![Operation::Count], vec![Operation::First]] {
            all.push(vec![Operation::Last(Expression::CollectionExpression {
                source: Box::new(Expression::Identifier(CURRENT_ROWS.into())),
                operations,
            })]);
        }
        for expression in expressions {
            let e = || expression.clone();
            let block = || WhereBlock { condition: equal(e(), e()) };
            let insert = || InsertBlock { fields: vec![InsertField { name: "n".into(), value: e() }] };
            let grouping = || GroupByBlock {
                fields: Vec::new(),
                computed: vec![ComputedGroupKey { name: "k".into(), expression: e() }],
            };
            all.push(vec![
                Operation::Where(block()),
                Operation::Having(HavingBlock { condition: equal(e(), e()) }),
                Operation::Select(SelectBlock {
                    fields: vec![SelectField { alias: None, expression: e() }],
                }),
                Operation::Sort(SortBlock {
                    fields: vec![SortField { expression: e(), direction: SortDirection::Desc }],
                }),
                Operation::GroupBy(grouping()),
                Operation::PartitionBy(grouping()),
                Operation::Insert(insert()),
                Operation::InsertMany(vec![insert(), insert()]),
                Operation::InsertFrom(Box::new(e())),
                Operation::Subtotals { keys: vec![e()], cube: false },
                Operation::Upsert(UpsertBlock { key: "n".into(), fields: insert().fields }),
                Operation::Update(UpdateBlock {
                    fields: vec![UpdateField { name: "n".into(), value: e() }],
                }),
                Operation::LimitExpr(e()),
                Operation::OffsetExpr(e()),
                Operation::Last(e()),
                Operation::AggregateExpr { function: "sum".into(), input: e() },
                Operation::Combine { how: "union".into(), other: e() },
                Operation::Capture { name: "n".into(), source: e(), optional: false },
                Operation::Walk { path: path("p"), depth: Some(e()), every: false, paths: false },
                Operation::Call(vec![e()]),
                Operation::Nearest(NearestBlock {
                    field: path("v"),
                    query: e(),
                    metric: VectorMetric::Cosine,
                    k: 1,
                    num_candidates: None,
                    exact: None,
                    k_expression: Some(e()),
                    within: Some(e()),
                }),
                Operation::FunctionDef(FunctionDefinition {
                    name: "f".into(),
                    parameters: vec![FunctionParameter {
                        name: "a".into(),
                        param_type: "Any".into(),
                        default: Some(e()),
                    }],
                    return_type: None,
                    body: e(),
                }),
            ]);
        }
        all
    }

    fn create_test_documents() -> Vec<Document> {
        vec![
            Document::with_id("user_1".to_string(), "users".to_string(), {
                let mut fields = crate::document::Fields::default();
                fields.insert("name".to_string(), Value::String("Alice".into()));
                fields.insert("age".to_string(), Value::Integer(30));
                fields.insert("active".to_string(), Value::Boolean(true));
                fields
            }),
            Document::with_id("user_2".to_string(), "users".to_string(), {
                let mut fields = crate::document::Fields::default();
                fields.insert("name".to_string(), Value::String("Bob".into()));
                fields.insert("age".to_string(), Value::Integer(25));
                fields.insert("active".to_string(), Value::Boolean(false));
                fields
            }),
            Document::with_id("user_3".to_string(), "users".to_string(), {
                let mut fields = crate::document::Fields::default();
                fields.insert("name".to_string(), Value::String("Charlie".into()));
                fields.insert("age".to_string(), Value::Integer(35));
                fields.insert("active".to_string(), Value::Boolean(true));
                fields
            }),
        ]
    }

    #[test]
    fn test_scan_collection() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Scan collection
        let scanned = executor.scan_collection("users").unwrap();
        assert_eq!(scanned.len(), 3);

        // Verify all documents are present
        let ids: Vec<&String> = scanned.iter().map(|d| &d.id).collect();
        assert!(ids.contains(&&"user_1".to_string()));
        assert!(ids.contains(&&"user_2".to_string()));
        assert!(ids.contains(&&"user_3".to_string()));
    }

    #[test]
    fn test_where_filter_equality() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test query: users.where { .name == "Alice" }
        let query = parse_oql(r#"users.where { .name == "Alice" }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "user_1");
        assert_eq!(
            results[0].get_field("name"),
            Some(&Value::String("Alice".into()))
        );
    }

    #[test]
    fn indexed_read_pipeline_executes_where_sort_select_and_limit() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("level".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("ts".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();
        executor
            .store
            .upsert_scalar_index(ScalarIndexDefinition {
                name: "events_by_level".to_string(),
                schema: "events".to_string(),
                fields: vec!["level".to_string()],
                unique: false,
            })
            .unwrap();

        for (id, level, message, ts) in [
            ("e1", "error", "older", 10),
            ("e2", "info", "ignored", 30),
            ("e3", "error", "newer", 20),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "events".to_string(),
                    crate::document::Fields::from_iter([
                        ("level".to_string(), Value::String(level.to_string().into())),
                        ("message".to_string(), Value::String(message.to_string().into())),
                        ("ts".to_string(), Value::Integer(ts)),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"events.where { .level == "error" }.sort { .ts.desc }.select { level, message, ts }.limit 1"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("native indexed plan");
        assert!(explain.contains("index=events_by_level"), "{explain}");
        assert!(explain.contains("access=NativeTyped"), "{explain}");
        assert!(explain.contains("pushed_limit=None"), "{explain}");
        assert!(
            explain.contains("pushed_projection=[\"level\", \"message\", \"ts\"]"),
            "{explain}"
        );

        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "e3");
        assert_eq!(
            results[0].get_field("message"),
            Some(&Value::String("newer".into()))
        );
        assert_eq!(results[0].fields.len(), 3);

        let fallback_query = parse_oql(
            r#"events.where { .level == "error" or .message == "ignored" }.sort { .ts }"#,
        )
        .unwrap();
        assert_eq!(
            executor.explain_indexed_read(&fallback_query).unwrap(),
            None
        );
        let fallback_results = executor.execute_query(&fallback_query).unwrap();
        assert_eq!(fallback_results.len(), 3);

        let pushed_query =
            parse_oql(r#"events.where { .level == "error" }.select { message }.limit 1"#).unwrap();
        let pushed_explain = executor
            .explain_indexed_read(&pushed_query)
            .unwrap()
            .expect("pushdown plan");
        assert!(
            pushed_explain.contains("pushed_limit=Some(1)"),
            "{pushed_explain}"
        );
        assert!(
            pushed_explain.contains("pushed_projection=[\"message\"]"),
            "{pushed_explain}"
        );
        let pushed_results = executor.execute_query(&pushed_query).unwrap();
        assert_eq!(pushed_results.len(), 1);
        assert_eq!(pushed_results[0].fields.len(), 1);
        assert!(pushed_results[0].fields.contains_key("message"));

        // The row a limit takes is the first as a scan orders them, which
        // an index that stops at its first entry cannot promise. So that
        // plan describes a read the engine no longer makes for this query:
        // the general executor answers it, and gives the first by id.
        assert_eq!(pushed_results[0].id, "e1");
        assert!(executor
            .execute_query_with_plan(&pushed_query)
            .unwrap()
            .operator_profile
            .is_none());

        // Without the limit the index is read, and only what the select
        // asks for is decoded.
        let shaped_query =
            parse_oql(r#"events.where { .level == "error" }.select { message }"#).unwrap();
        let profiled = executor.execute_query_with_plan(&shaped_query).unwrap();
        assert_eq!(
            profiled.documents.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["e1", "e3"]
        );
        let profile = profiled
            .operator_profile
            .expect("indexed execution profile");
        fn find_operator<'a>(
            profile: &'a crate::execution::OperatorExecutionStats,
            name: &str,
        ) -> Option<&'a crate::execution::OperatorExecutionStats> {
            (profile.operator == name).then_some(profile).or_else(|| {
                profile
                    .children
                    .iter()
                    .find_map(|child| find_operator(child, name))
            })
        }
        let index = find_operator(&profile, "IndexScan").expect("index profile");
        assert_eq!(index.actual_rows, 2);
        assert_eq!(index.metrics["records_decoded"], 2);
        assert!(index.metrics["index_entries_examined"] >= 2);
    }

    #[test]
    fn sequential_read_pipeline_projects_before_materializing_rows() {
        use crate::schema::FieldType;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "logs".to_string(),
                HashMap::from([
                    ("level".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("payload".to_string(), FieldType::String),
                    ("ts".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();

        for (id, level, message, ts) in [
            ("l1", "error", "older", 10),
            ("l2", "info", "ignored", 30),
            ("l3", "error", "newer", 20),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "logs".to_string(),
                    crate::document::Fields::from_iter([
                        ("level".to_string(), Value::String(level.to_string().into())),
                        ("message".to_string(), Value::String(message.to_string().into())),
                        ("payload".to_string(), Value::String("x".repeat(64 * 1024).into())),
                        ("ts".to_string(), Value::Integer(ts)),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"logs.where { .level == "error" }.sort { .ts.desc }.select { id, message }.limit 1"#,
        )
        .unwrap();
        assert_eq!(executor.explain_indexed_read(&query).unwrap(), None);

        let execution = executor.execute_query_with_plan(&query).unwrap();
        let plan = execution.physical_plan.expect("sequential physical plan");
        assert!(plan.contains("StorageScan collection=logs"), "{plan}");
        assert!(plan.contains("filters=1"), "{plan}");
        assert!(
            plan.contains("projection=Some([\"id\", \"message\", \"ts\"])"),
            "{plan}"
        );
        assert_eq!(execution.documents.len(), 1);
        assert_eq!(execution.documents[0].id, "l3");
        assert_eq!(
            execution.documents[0].get_field("message"),
            Some(&Value::String("newer".into()))
        );
        assert!(!execution.documents[0].fields.contains_key("payload"));

        let profile = execution.operator_profile.expect("sequential profile");
        fn find_operator<'a>(
            profile: &'a crate::execution::OperatorExecutionStats,
            name: &str,
        ) -> Option<&'a crate::execution::OperatorExecutionStats> {
            (profile.operator == name).then_some(profile).or_else(|| {
                profile
                    .children
                    .iter()
                    .find_map(|child| find_operator(child, name))
            })
        }
        assert_eq!(
            find_operator(&profile, "StorageScan")
                .expect("storage scan profile")
                .actual_rows,
            2
        );

        let fused = parse_oql(r#"logs.where { .level == "error" }.select { message }"#).unwrap();
        let fused_execution = executor.execute_query_with_plan(&fused).unwrap();
        let fused_plan = fused_execution.physical_plan.expect("fused scan plan");
        assert!(
            fused_plan.starts_with("StorageScan collection=logs"),
            "{fused_plan}"
        );
        assert!(!fused_plan.contains("Filter "), "{fused_plan}");
        assert!(!fused_plan.contains("Project "), "{fused_plan}");
        assert!(fused_plan.contains("projection=Some([\"message\"])"));
        assert_eq!(fused_execution.documents.len(), 2);
        assert!(fused_execution
            .documents
            .iter()
            .all(|document| document.fields.len() == 1));
        let fused_profile = fused_execution
            .operator_profile
            .as_ref()
            .expect("fused columnar profile");
        let storage_scan =
            find_operator(fused_profile, "StorageScan").expect("fused storage scan profile");
        assert_eq!(storage_scan.metrics["columnar_rows"], 2);
        assert_eq!(storage_scan.metrics["columnar_batches"], 1);

        let batched = executor.execute_query_batches(&fused).unwrap();
        assert_eq!(batched.len(), 2);
        assert_eq!(batched.projected_chunk_count(), 1);
        let batched_documents = batched.into_documents();
        assert!(batched_documents
            .iter()
            .all(|document| document.fields.len() == 1));
        assert!(batched_documents
            .iter()
            .all(|document| document.fields.contains_key("message")));

        let system_projection =
            parse_oql(r#"logs.where { .level == "error" }.select { id, message }"#).unwrap();
        let system_plan = executor
            .execute_query_with_plan(&system_projection)
            .unwrap()
            .physical_plan
            .expect("system projection plan");
        assert!(system_plan.starts_with("Project fields=2"), "{system_plan}");
        assert!(
            system_plan.contains("StorageScan collection=logs"),
            "{system_plan}"
        );
    }

    #[test]
    fn index_union_executes_or_branches_and_deduplicates_overlaps() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("level".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("ts".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();
        for (name, field) in [
            ("events_by_level", "level"),
            ("events_by_message", "message"),
        ] {
            executor
                .store
                .upsert_scalar_index(ScalarIndexDefinition {
                    name: name.to_string(),
                    schema: "events".to_string(),
                    fields: vec![field.to_string()],
                    unique: false,
                })
                .unwrap();
        }
        for (id, level, message, ts) in [
            ("e1", "error", "older", 10),
            ("e2", "info", "ignored", 30),
            ("e3", "error", "newer", 20),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "events".to_string(),
                    crate::document::Fields::from_iter([
                        ("level".to_string(), Value::String(level.to_string().into())),
                        ("message".to_string(), Value::String(message.to_string().into())),
                        ("ts".to_string(), Value::Integer(ts)),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"events.where { .level == "error" or .message == "newer" }.sort { .ts }.select { message, ts }"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("index union plan");
        assert!(explain.contains("IndexUnion branches=2"), "{explain}");
        assert!(explain.contains("index=events_by_level"), "{explain}");
        assert!(explain.contains("index=events_by_message"), "{explain}");
        assert_eq!(
            explain
                .matches("pushed_projection=[\"message\", \"ts\"]")
                .count(),
            2
        );

        let execution = executor.execute_query_with_plan(&query).unwrap();
        let messages = execution
            .documents
            .iter()
            .map(|document| document.get_field("message").cloned().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                Value::String("older".into()),
                Value::String("newer".into())
            ]
        );
        let profile = execution.operator_profile.expect("union profile");
        fn find_operator<'a>(
            profile: &'a crate::execution::OperatorExecutionStats,
            name: &str,
        ) -> Option<&'a crate::execution::OperatorExecutionStats> {
            (profile.operator == name).then_some(profile).or_else(|| {
                profile
                    .children
                    .iter()
                    .find_map(|child| find_operator(child, name))
            })
        }
        assert_eq!(
            find_operator(&profile, "IndexUnion")
                .expect("index union profile")
                .actual_rows,
            2
        );

        let transaction = executor.store.begin_local_transaction().unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "e4".to_string(),
                "events".to_string(),
                crate::document::Fields::from_iter([
                    ("level".to_string(), Value::String("error".into())),
                    (
                        "message".to_string(),
                        Value::String("transaction-local".into()),
                    ),
                    ("ts".to_string(), Value::Integer(40)),
                ]),
            ))
            .unwrap();
        assert_eq!(executor.explain_indexed_read(&query).unwrap(), None);
        let transactional = executor.execute_query_with_plan(&query).unwrap();
        assert!(transactional.physical_plan.is_none());
        assert_eq!(transactional.documents.len(), 3);
        assert_eq!(
            transactional.documents[2].get_field("message"),
            Some(&Value::String("transaction-local".into()))
        );
        executor
            .store
            .rollback_local_transaction(transaction)
            .unwrap();
    }

    #[test]
    fn ordered_index_union_pushes_a_bounded_global_top_k() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("level".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("ts".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();
        executor
            .store
            .upsert_scalar_index(ScalarIndexDefinition {
                name: "events_by_level_ts".to_string(),
                schema: "events".to_string(),
                fields: vec!["level".to_string(), "ts".to_string()],
                unique: false,
            })
            .unwrap();
        for (id, level, ts) in [
            ("e1", "error", 10),
            ("e2", "info", 30),
            ("e3", "error", 20),
            ("e4", "debug", 40),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "events".to_string(),
                    crate::document::Fields::from_iter([
                        ("level".to_string(), Value::String(level.to_string().into())),
                        ("message".to_string(), Value::String(id.to_string().into())),
                        ("ts".to_string(), Value::Integer(ts)),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"events.where { .level == "error" or .level == "info" }.sort { .ts.desc }.select { message }.limit 2"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("ordered index union");
        assert!(explain.contains("IndexUnion branches=2"), "{explain}");
        assert!(explain.contains("order_fields=[\"ts\"]"), "{explain}");
        assert!(explain.contains("direction=Descending"), "{explain}");
        assert!(explain.contains("pushed_limit=Some(2)"), "{explain}");
        assert!(!explain.contains("Sort keys="), "{explain}");
        assert_eq!(explain.matches("pushed_limit=Some(2)").count(), 3);

        let documents = executor.execute_query(&query).unwrap();
        let messages = documents
            .iter()
            .map(|document| document.get_field("message").cloned().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                Value::String("e2".into()),
                Value::String("e3".into())
            ]
        );
    }

    #[test]
    fn composite_index_order_eliminates_sort_and_pushes_top_k_limit() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("app".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("timestamp".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();
        executor
            .store
            .upsert_scalar_index(ScalarIndexDefinition {
                name: "events_by_app_time".to_string(),
                schema: "events".to_string(),
                fields: vec!["app".to_string(), "timestamp".to_string()],
                unique: false,
            })
            .unwrap();
        for (id, app, timestamp) in [
            ("old", "api", 10),
            ("new", "api", 30),
            ("middle", "api", 20),
            ("other-app", "web", 100),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "events".to_string(),
                    crate::document::Fields::from_iter([
                        ("app".to_string(), Value::String(app.to_string().into())),
                        ("message".to_string(), Value::String(id.to_string().into())),
                        ("timestamp".to_string(), Value::Integer(timestamp)),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"events.where { .app == "api" and .timestamp >= 15 }.sort { .timestamp.desc }.select { message }.limit 2"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("ordered index plan");
        assert!(!explain.contains("Sort keys="), "{explain}");
        assert!(explain.contains("direction=Descending"), "{explain}");
        assert!(explain.contains("pushed_limit=Some(2)"), "{explain}");
        assert!(
            explain.contains("pushed_projection=[\"message\"]"),
            "{explain}"
        );

        let results = executor.execute_query(&query).unwrap();
        let messages = results
            .iter()
            .map(|document| document.get_field("message").cloned().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![Value::String("new".into()), Value::String("middle".into())]
        );

        let ascending = parse_oql(
            r#"events.where { .app == "api" }.sort { .timestamp.asc }.select { message }.limit 2"#,
        )
        .unwrap();
        let ascending_explain = executor
            .explain_indexed_read(&ascending)
            .unwrap()
            .expect("ascending ordered plan");
        assert!(
            !ascending_explain.contains("Sort keys="),
            "{ascending_explain}"
        );
        assert!(
            ascending_explain.contains("direction=Ascending"),
            "{ascending_explain}"
        );
        let ascending_messages = executor
            .execute_query(&ascending)
            .unwrap()
            .into_iter()
            .map(|document| document.get_field("message").cloned().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ascending_messages,
            vec![Value::String("old".into()), Value::String("middle".into())]
        );

        let unrelated_sort =
            parse_oql(r#"events.where { .app == "api" }.sort { .message.desc }.limit 2"#).unwrap();
        let unrelated_explain = executor
            .explain_indexed_read(&unrelated_sort)
            .unwrap()
            .expect("indexed plan with explicit sort");
        assert!(
            unrelated_explain.contains("Sort keys=1"),
            "{unrelated_explain}"
        );
        assert!(
            unrelated_explain.contains("pushed_limit=None"),
            "{unrelated_explain}"
        );
    }

    #[test]
    fn indexed_projection_supports_all_document_system_fields() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("app".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                    ("timestamp".to_string(), FieldType::Integer),
                ]),
            ))
            .unwrap();
        executor
            .store
            .upsert_scalar_index(ScalarIndexDefinition {
                name: "events_by_app_time".to_string(),
                schema: "events".to_string(),
                fields: vec!["app".to_string(), "timestamp".to_string()],
                unique: false,
            })
            .unwrap();

        let mut source = Document::with_id(
            "event-42".to_string(),
            "events".to_string(),
            crate::document::Fields::from_iter([
                ("app".to_string(), Value::String("api".into())),
                ("message".to_string(), Value::String("failed".into())),
                ("timestamp".to_string(), Value::Integer(42)),
            ]),
        );
        source.version = 7;
        source.updated_at = source.created_at + chrono::Duration::seconds(5);
        executor.store.put_document(&source).unwrap();

        let query = parse_oql(
            r#"events.where { .app == "api" }.sort { .timestamp desc }.select { id, schema, created_at, updated_at, version, message }.limit 1"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("document system fields must retain the indexed path");
        assert!(explain.contains("index=events_by_app_time"), "{explain}");
        assert!(explain.contains("access=NativeTyped"), "{explain}");

        let result = executor.execute_query(&query).unwrap();
        assert_eq!(result.len(), 1);
        let projected = &result[0];
        assert_eq!(projected.id, source.id);
        assert_eq!(projected.schema, source.schema);
        assert_eq!(projected.created_at, source.created_at);
        assert_eq!(projected.updated_at, source.updated_at);
        assert_eq!(projected.version, source.version);
        assert_eq!(projected.fields.get("id"), Some(&Value::String(source.id.into())));
        assert_eq!(
            projected.fields.get("schema"),
            Some(&Value::String("events".into()))
        );
        assert_eq!(
            projected.fields.get("created_at"),
            Some(&Value::DateTime(source.created_at))
        );
        assert_eq!(
            projected.fields.get("updated_at"),
            Some(&Value::DateTime(source.updated_at))
        );
        assert_eq!(projected.fields.get("version"), Some(&Value::Integer(7)));
    }

    #[test]
    fn ordered_index_intersection_stops_at_qualifying_row_goal() {
        use crate::schema::FieldType;
        use crate::storage::ScalarIndexDefinition;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("application".to_string(), FieldType::String),
                    ("environment".to_string(), FieldType::String),
                    ("level_rank".to_string(), FieldType::Integer),
                    ("occurred_at".to_string(), FieldType::Integer),
                    ("message".to_string(), FieldType::String),
                ]),
            ))
            .unwrap();
        for (name, fields) in [
            (
                "events_by_application_time",
                vec!["application", "environment", "occurred_at", "id"],
            ),
            (
                "events_by_level_time",
                vec![
                    "application",
                    "environment",
                    "level_rank",
                    "occurred_at",
                    "id",
                ],
            ),
        ] {
            executor
                .store
                .upsert_scalar_index(ScalarIndexDefinition {
                    name: name.to_string(),
                    schema: "events".to_string(),
                    fields: fields.into_iter().map(str::to_string).collect(),
                    unique: false,
                })
                .unwrap();
        }
        for (id, rank, occurred_at) in [
            ("new-info", 30, 60),
            ("new-error", 50, 50),
            ("middle-info", 30, 40),
            ("middle-error", 50, 30),
            ("old-error", 50, 20),
        ] {
            executor
                .store
                .put_document(&Document::with_id(
                    id.to_string(),
                    "events".to_string(),
                    crate::document::Fields::from_iter([
                        ("application".to_string(), Value::String("api".into())),
                        ("environment".to_string(), Value::String("prod".into())),
                        ("level_rank".to_string(), Value::Integer(rank)),
                        ("occurred_at".to_string(), Value::Integer(occurred_at)),
                        ("message".to_string(), Value::String(id.to_string().into())),
                    ]),
                ))
                .unwrap();
        }

        let query = parse_oql(
            r#"events.where { .application == "api" && .environment == "prod" && .level_rank >= 50 }.sort { .occurred_at desc }.select { id, message }.limit 2"#,
        )
        .unwrap();
        let explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("native indexed plan");
        assert!(
            explain.contains("index=events_by_application_time"),
            "{explain}"
        );
        assert!(
            explain.contains("prefilter_index=Some(\"events_by_level_time\")"),
            "{explain}"
        );
        assert!(explain.contains("pushed_limit=Some(2)"), "{explain}");
        assert!(!explain.contains("Sort keys="), "{explain}");

        let results = executor.execute_query(&query).unwrap();
        let ids = results
            .into_iter()
            .map(|document| document.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["new-error", "middle-error"]);

        executor
            .store
            .upsert_scalar_index(ScalarIndexDefinition {
                name: "events_by_application_time".to_string(),
                schema: "events".to_string(),
                fields: [
                    "application",
                    "environment",
                    "occurred_at",
                    "level_rank",
                    "id",
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
                unique: false,
            })
            .unwrap();
        let covering_explain = executor
            .explain_indexed_read(&query)
            .unwrap()
            .expect("covering ordered plan");
        assert!(
            covering_explain.contains("index=events_by_application_time"),
            "{covering_explain}"
        );
        assert!(
            covering_explain.contains("prefilter_index=Some(\"events_by_level_time\")"),
            "{covering_explain}"
        );
        let covering_ids = executor
            .execute_query(&query)
            .unwrap()
            .into_iter()
            .map(|document| document.id)
            .collect::<Vec<_>>();
        assert_eq!(covering_ids, vec!["new-error", "middle-error"]);
    }

    #[test]
    fn test_where_filter_comparison() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test query: users.where { .age >= 30 }
        let query = parse_oql(r#"users.where { .age >= 30 }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 2);
        let ids: Vec<&String> = results.iter().map(|d| &d.id).collect();
        assert!(ids.contains(&&"user_1".to_string())); // Alice, age 30
        assert!(ids.contains(&&"user_3".to_string())); // Charlie, age 35
    }

    #[test]
    fn test_where_filter_boolean() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test query: users.where { .active == true }
        let query = parse_oql(r#"users.where { .active == true }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 2);
        let ids: Vec<&String> = results.iter().map(|d| &d.id).collect();
        assert!(ids.contains(&&"user_1".to_string())); // Alice, active
        assert!(ids.contains(&&"user_3".to_string())); // Charlie, active
    }

    #[test]
    fn test_where_filter_no_matches() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test query: users.where { .name == "David" }
        let query = parse_oql(r#"users.where { .name == "David" }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_where_filter_missing_field() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test query: users.where { .email == "test@example.com" }
        let query = parse_oql(r#"users.where { .email == "test@example.com" }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        // Should return no results since no documents have an email field
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_value_comparison_type_coercion() {
        let (executor, _temp_dir) = create_test_executor();

        // Test integer to float comparison
        assert!(executor.values_equal(&Value::Integer(42), &Value::Float(42.0)));
        assert!(executor.values_equal(&Value::Float(42.0), &Value::Integer(42)));

        // Test comparison operators with type coercion
        assert!(executor
            .compare_ordered_values(&Value::Integer(10), &Value::Float(20.5), |ord| ord.is_lt())
            .unwrap());

        assert!(executor
            .compare_ordered_values(&Value::Float(30.5), &Value::Integer(20), |ord| ord.is_gt())
            .unwrap());
    }

    #[test]
    fn test_empty_collection() {
        let (executor, _temp_dir) = create_test_executor();

        // Test scanning empty collection
        let results = executor.scan_collection("empty_collection").unwrap();
        assert_eq!(results.len(), 0);

        // A name nothing was ever written under is a mistake, not an
        // empty collection.
        let query = parse_oql(r#"empty_collection.where { .name == "Alice" }"#).unwrap();
        let error = executor.execute_query(&query).unwrap_err().to_string();
        assert!(error.contains("'empty_collection' is not defined"), "{error}");

        // A collection that was written to and then emptied still answers.
        for text in [
            r#"empty_collection.insert { id: "a", name: "Alice" }"#,
            r#"empty_collection.where { .name == "Alice" }.delete()"#,
        ] {
            executor.execute_query(&parse_oql(text).unwrap()).unwrap();
        }
        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_insert_operation() {
        let (executor, _temp_dir) = create_test_executor();

        // Test INSERT operation
        let query =
            parse_oql(r#"users.insert { id: "user_4", name: "David", age: 28, active: true }"#)
                .unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 1);
        let inserted_doc = &results[0];
        assert_eq!(inserted_doc.schema, "users");
        assert_eq!(
            inserted_doc.get_field("name"),
            Some(&Value::String("David".into()))
        );
        assert_eq!(inserted_doc.get_field("age"), Some(&Value::Integer(28)));
        assert_eq!(
            inserted_doc.get_field("active"),
            Some(&Value::Boolean(true))
        );

        // Verify document was stored
        let stored_doc = executor
            .store
            .get_document("users", &inserted_doc.id)
            .unwrap();
        assert!(stored_doc.is_some());
        assert_eq!(stored_doc.unwrap(), *inserted_doc);
    }

    #[test]
    fn insert_many_commits_one_atomic_wal_batch() {
        use crate::schema::FieldType;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new(
                "events".to_string(),
                HashMap::from([
                    ("id".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                ]),
            ))
            .unwrap();
        let before = executor.store.committed_lsn();
        let query = parse_oql(
            r#"events.insert [
                { id: "e1", message: "one" },
                { id: "e2", message: "two" },
                { id: "e3", message: "three" }
            ]"#,
        )
        .unwrap();

        let inserted = executor.execute_query(&query).unwrap();
        assert_eq!(inserted.len(), 3);
        assert_eq!(executor.store.committed_lsn(), before + 1);
        assert_eq!(executor.store.scan_documents("events").unwrap().len(), 3);
    }

    #[test]
    fn insert_many_rejects_same_batch_unique_duplicates_without_partial_commit() {
        use crate::schema::FieldType;

        let (executor, _temp_dir) = create_test_executor();
        executor
            .store
            .put_schema(&Schema::new_with_constraints(
                "events".to_string(),
                HashMap::from([
                    ("fingerprint".to_string(), FieldType::String),
                    ("message".to_string(), FieldType::String),
                ]),
                vec![SchemaConstraint::Unique {
                    fields: vec!["fingerprint".to_string()],
                    name: Some("unique_fingerprint".to_string()),
                }],
            ))
            .unwrap();
        let before = executor.store.committed_lsn();
        let query = parse_oql(
            r#"events.insert [
                { fingerprint: "same", message: "one" },
                { fingerprint: "same", message: "two" }
            ]"#,
        )
        .unwrap();

        let error = executor.execute_query(&query).unwrap_err();
        assert!(error.to_string().contains("unique_fingerprint"));
        assert_eq!(executor.store.committed_lsn(), before);
        assert!(executor.store.scan_documents("events").unwrap().is_empty());
    }

    #[test]
    fn test_update_operation() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test UPDATE operation: users.where { .name == "Alice" }.update { age: 31 }
        let query = parse_oql(r#"users.where { .name == "Alice" }.update { age: 31 }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 1);
        let updated_doc = &results[0];
        assert_eq!(updated_doc.id, "user_1");
        assert_eq!(updated_doc.get_field("age"), Some(&Value::Integer(31)));
        assert_eq!(
            updated_doc.get_field("name"),
            Some(&Value::String("Alice".into()))
        );

        // Verify document was updated in storage
        let stored_doc = executor
            .store
            .get_document("users", &updated_doc.id)
            .unwrap()
            .unwrap();
        assert_eq!(stored_doc.get_field("age"), Some(&Value::Integer(31)));
    }

    #[test]
    fn test_delete_operation() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test DELETE operation: users.where { .name == "Bob" }.delete
        let query = parse_oql(r#"users.where { .name == "Bob" }.delete"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 1);
        let deleted_doc = &results[0];
        assert_eq!(deleted_doc.id, "user_2");
        assert_eq!(
            deleted_doc.get_field("name"),
            Some(&Value::String("Bob".into()))
        );

        // Verify document was deleted from storage
        let stored_doc = executor
            .store
            .get_document("users", &deleted_doc.id)
            .unwrap();
        assert!(stored_doc.is_none());

        // Verify other documents still exist
        let alice_doc = executor
            .store
            .get_document("users", &"user_1".to_string())
            .unwrap();
        assert!(alice_doc.is_some());
    }

    #[test]
    fn test_select_projection() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test SELECT with field projection: users.select { name, age }
        let query = parse_oql(r#"users.select { name, age }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 3);

        for doc in &results {
            // Should only have name and age fields
            assert!(doc.get_field("name").is_some());
            assert!(doc.get_field("age").is_some());
            // Should not have active field (not selected)
            assert!(doc.get_field("active").is_none());
        }
    }

    #[test]
    fn test_select_with_alias() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test SELECT with alias: users.select { full_name: .name, years: .age }
        let query = parse_oql(r#"users.select { full_name: .name, years: .age }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 3);

        for doc in &results {
            // Should have aliased fields
            assert!(doc.get_field("full_name").is_some());
            assert!(doc.get_field("years").is_some());
            // Should not have original field names
            assert!(doc.get_field("name").is_none());
            assert!(doc.get_field("age").is_none());
        }

        // Check specific values
        let alice_doc = results
            .iter()
            .find(|d| d.get_field("full_name") == Some(&Value::String("Alice".into())))
            .unwrap();
        assert_eq!(alice_doc.get_field("years"), Some(&Value::Integer(30)));
    }

    #[test]
    fn test_combined_operations() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test combined WHERE and SELECT: users.where { .age >= 30 }.select { name }
        let query = parse_oql(r#"users.where { .age >= 30 }.select { name }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 2);

        for doc in &results {
            // Should only have name field
            assert!(doc.get_field("name").is_some());
            assert!(doc.get_field("age").is_none());
            assert!(doc.get_field("active").is_none());
        }

        // Check that only Alice and Charlie are returned (age >= 30)
        let names: Vec<String> = results
            .iter()
            .filter_map(|d| match d.get_field("name") {
                Some(Value::String(name)) => Some(name.to_string()),
                _ => None,
            })
            .collect();

        assert!(names.contains(&"Alice".to_string()));
        assert!(names.contains(&"Charlie".to_string()));
        assert!(!names.contains(&"Bob".to_string()));
    }

    #[test]
    fn test_update_multiple_documents() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test UPDATE multiple: users.where { .active == true }.update { age: 99 }
        let query = parse_oql(r#"users.where { .active == true }.update { age: 99 }"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 2); // Alice and Charlie are active

        for doc in &results {
            assert_eq!(doc.get_field("age"), Some(&Value::Integer(99)));
            assert_eq!(doc.get_field("active"), Some(&Value::Boolean(true)));
        }

        // Verify Bob's age wasn't changed (he's not active)
        let bob_doc = executor
            .store
            .get_document("users", &"user_2".to_string())
            .unwrap()
            .unwrap();
        assert_eq!(bob_doc.get_field("age"), Some(&Value::Integer(25)));
    }

    #[test]
    fn test_update_converts_reference_typed_fields() {
        let (executor, _temp_dir) = create_test_executor();

        let mut org_fields = HashMap::new();
        org_fields.insert("id".to_string(), crate::schema::FieldType::String);
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "organizations".to_string(),
                org_fields,
            ))
            .unwrap();

        let mut company_fields = HashMap::new();
        company_fields.insert("id".to_string(), crate::schema::FieldType::String);
        company_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "companies".to_string(),
                company_fields,
            ))
            .unwrap();

        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_2" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"companies.insert { id: "c1", org: "org_1" }"#).unwrap())
            .unwrap();

        executor
            .execute_query(
                &parse_oql(r#"companies.where { .id == "c1" }.update { org: "org_2" }"#).unwrap(),
            )
            .unwrap();

        let results = executor
            .execute_query(&parse_oql(r#"companies.where { .id == "c1" }"#).unwrap())
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(matches!(
            results[0].get_field("org"),
            Some(Value::Reference(_)) | Some(Value::GlobalReference(_))
        ));
        assert_eq!(
            executor
                .execute_query(
                    &parse_oql(r#"companies.where { .id == "c1" && .org.id == "org_2" }"#).unwrap()
                )
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn test_delete_multiple_documents() {
        let (executor, _temp_dir) = create_test_executor();
        let documents = create_test_documents();

        // Store test documents
        for doc in &documents {
            executor.store.put_document(doc).unwrap();
        }

        // Test DELETE multiple: users.where { .active == true }.delete
        let query = parse_oql(r#"users.where { .active == true }.delete"#).unwrap();
        let results = executor.execute_query(&query).unwrap();

        assert_eq!(results.len(), 2); // Alice and Charlie are active

        // Verify active users were deleted
        let alice_doc = executor
            .store
            .get_document("users", &"user_1".to_string())
            .unwrap();
        assert!(alice_doc.is_none());
        let charlie_doc = executor
            .store
            .get_document("users", &"user_3".to_string())
            .unwrap();
        assert!(charlie_doc.is_none());

        // Verify Bob still exists (he's not active)
        let bob_doc = executor
            .store
            .get_document("users", &"user_2".to_string())
            .unwrap();
        assert!(bob_doc.is_some());
    }

    #[test]
    fn test_group_by_aggregations_use_group_schema() {
        let (executor, _temp_dir) = create_test_executor();

        let mut o1 = crate::document::Fields::default();
        o1.insert("id".to_string(), Value::String("o1".into()));
        o1.insert("user_id".to_string(), Value::String("u1".into()));
        o1.insert("amount".to_string(), Value::Float(320.0));
        o1.insert("status".to_string(), Value::String("paid".into()));
        let mut o2 = crate::document::Fields::default();
        o2.insert("id".to_string(), Value::String("o2".into()));
        o2.insert("user_id".to_string(), Value::String("u1".into()));
        o2.insert("amount".to_string(), Value::Float(120.0));
        o2.insert("status".to_string(), Value::String("pending".into()));
        let mut o3 = crate::document::Fields::default();
        o3.insert("id".to_string(), Value::String("o3".into()));
        o3.insert("user_id".to_string(), Value::String("u2".into()));
        o3.insert("amount".to_string(), Value::Float(80.0));
        o3.insert("status".to_string(), Value::String("paid".into()));

        executor
            .store
            .put_document(&Document::with_id(
                "o1".to_string(),
                "orders".to_string(),
                o1,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "o2".to_string(),
                "orders".to_string(),
                o2,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "o3".to_string(),
                "orders".to_string(),
                o3,
            ))
            .unwrap();

        let query = parse_oql(
            r#"orders.group_by { .user_id }.select {
                user_id,
                total_orders: count(),
                total_amount: sum(.amount),
                avg_amount: avg(.amount)
            }"#,
        )
        .unwrap();

        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 2);

        let u1 = results
            .iter()
            .find(|d| d.get_field("user_id") == Some(&Value::String("u1".into())))
            .unwrap();
        assert_eq!(u1.get_field("total_orders"), Some(&Value::Integer(2)));
        assert_eq!(u1.get_field("total_amount"), Some(&Value::Float(440.0)));
        assert_eq!(u1.get_field("avg_amount"), Some(&Value::Float(220.0)));

        let u2 = results
            .iter()
            .find(|d| d.get_field("user_id") == Some(&Value::String("u2".into())))
            .unwrap();
        assert_eq!(u2.get_field("total_orders"), Some(&Value::Integer(1)));
        assert_eq!(u2.get_field("total_amount"), Some(&Value::Float(80.0)));
        assert_eq!(u2.get_field("avg_amount"), Some(&Value::Float(80.0)));
    }

    #[test]
    fn test_group_by_preserves_ref_derived_key_values() {
        let (executor, _temp_dir) = create_test_executor();

        let mut org_fields = HashMap::new();
        org_fields.insert("id".to_string(), crate::schema::FieldType::String);
        org_fields.insert("name".to_string(), crate::schema::FieldType::String);
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "organizations".to_string(),
                org_fields,
            ))
            .unwrap();

        let mut team_fields = HashMap::new();
        team_fields.insert("id".to_string(), crate::schema::FieldType::String);
        team_fields.insert("name".to_string(), crate::schema::FieldType::String);
        team_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "teams".to_string(),
                team_fields,
            ))
            .unwrap();

        let mut chunk_fields = HashMap::new();
        chunk_fields.insert("id".to_string(), crate::schema::FieldType::String);
        chunk_fields.insert("status".to_string(), crate::schema::FieldType::String);
        chunk_fields.insert(
            "team".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "teams".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "kb_chunks".to_string(),
                chunk_fields,
            ))
            .unwrap();

        executor
            .execute_query(
                &parse_oql(r#"organizations.insert { id: "org_1", name: "Northwind" }"#).unwrap(),
            )
            .unwrap();
        executor
            .execute_query(
                &parse_oql(r#"teams.insert { id: "team_infra", name: "Infra", org: "org_1" }"#)
                    .unwrap(),
            )
            .unwrap();
        executor
            .execute_query(
                &parse_oql(
                    r#"teams.insert { id: "team_payments", name: "Payments", org: "org_1" }"#,
                )
                .unwrap(),
            )
            .unwrap();

        executor
            .execute_query(
                &parse_oql(
                    r#"kb_chunks.insert [
                        { id: "c1", status: "published", team: "team_infra" },
                        { id: "c2", status: "published", team: "team_infra" },
                        { id: "c3", status: "published", team: "team_payments" }
                    ]"#,
                )
                .unwrap(),
            )
            .unwrap();

        let query = parse_oql(
            r#"kb_chunks.where { .status == "published" }.group_by { .team.id, .team.name }.select {
                team_id,
                team_name,
                chunk_count: count()
            }"#,
        )
        .unwrap();

        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 2);

        let infra = results
            .iter()
            .find(|d| d.get_field("team_id") == Some(&Value::String("team_infra".into())))
            .expect("infra group");
        assert_eq!(
            infra.get_field("team_name"),
            Some(&Value::String("Infra".into()))
        );
        assert_eq!(infra.get_field("chunk_count"), Some(&Value::Integer(2)));

        let payments = results
            .iter()
            .find(|d| d.get_field("team_id") == Some(&Value::String("team_payments".into())))
            .expect("payments group");
        assert_eq!(
            payments.get_field("team_name"),
            Some(&Value::String("Payments".into()))
        );
        assert_eq!(payments.get_field("chunk_count"), Some(&Value::Integer(1)));
    }

    #[test]
    fn test_select_with_query_expression_count_executes() {
        let (executor, _temp_dir) = create_test_executor();

        let mut u1 = crate::document::Fields::default();
        u1.insert("id".to_string(), Value::String("u1".into()));
        let mut u2 = crate::document::Fields::default();
        u2.insert("id".to_string(), Value::String("u2".into()));
        executor
            .store
            .put_document(&Document::with_id(
                "u1".to_string(),
                "users".to_string(),
                u1,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "u2".to_string(),
                "users".to_string(),
                u2,
            ))
            .unwrap();

        let mut f1 = crate::document::Fields::default();
        f1.insert("status".to_string(), Value::String("open".into()));
        let mut f2 = crate::document::Fields::default();
        f2.insert("status".to_string(), Value::String("open".into()));
        let mut f3 = crate::document::Fields::default();
        f3.insert("status".to_string(), Value::String("closed".into()));
        executor
            .store
            .put_document(&Document::with_id(
                "f1".to_string(),
                "findings".to_string(),
                f1,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "f2".to_string(),
                "findings".to_string(),
                f2,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "f3".to_string(),
                "findings".to_string(),
                f3,
            ))
            .unwrap();

        let query = parse_oql(
            r#"users.select { id, open_count: findings.where { .status == "open" }.count() }"#,
        )
        .unwrap();
        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 2);
        for row in results {
            assert_eq!(row.get_field("open_count"), Some(&Value::Integer(2)));
        }
    }

    #[test]
    fn test_select_with_query_expression_count_correlates_with_collection_scope_name() {
        let (executor, _temp_dir) = create_test_executor();

        let mut c1 = crate::document::Fields::default();
        c1.insert("id".to_string(), Value::String("c1".into()));
        let mut c2 = crate::document::Fields::default();
        c2.insert("id".to_string(), Value::String("c2".into()));
        executor
            .store
            .put_document(&Document::with_id(
                "c1".to_string(),
                "companies".to_string(),
                c1,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "c2".to_string(),
                "companies".to_string(),
                c2,
            ))
            .unwrap();

        let mut f1 = crate::document::Fields::default();
        f1.insert("company_id".to_string(), Value::String("c1".into()));
        let mut f2 = crate::document::Fields::default();
        f2.insert("company_id".to_string(), Value::String("c1".into()));
        let mut f3 = crate::document::Fields::default();
        f3.insert("company_id".to_string(), Value::String("c2".into()));
        executor
            .store
            .put_document(&Document::with_id(
                "f1".to_string(),
                "findings".to_string(),
                f1,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "f2".to_string(),
                "findings".to_string(),
                f2,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::with_id(
                "f3".to_string(),
                "findings".to_string(),
                f3,
            ))
            .unwrap();

        let query = parse_oql(
            r#"companies.select { id, finding_count: findings.where { .company_id == companies.id }.count() }"#,
        )
        .unwrap();
        let results = executor.execute_query(&query).unwrap();
        assert_eq!(results.len(), 2);

        let r_c1 = results
            .iter()
            .find(|d| d.get_field("id") == Some(&Value::String("c1".into())))
            .expect("row c1");
        let r_c2 = results
            .iter()
            .find(|d| d.get_field("id") == Some(&Value::String("c2".into())))
            .expect("row c2");

        assert_eq!(r_c1.get_field("finding_count"), Some(&Value::Integer(2)));
        assert_eq!(r_c2.get_field("finding_count"), Some(&Value::Integer(1)));
    }

    #[test]
    fn test_guard_pattern_is_not_silently_accepted() {
        let (executor, _temp_dir) = create_test_executor();
        let pattern =
            crate::parser::MatchPattern::Guard(Box::new(crate::parser::Condition::Comparison {
                left: Expression::Literal(crate::parser::Literal::Integer(1)),
                operator: crate::parser::ComparisonOperator::Equal,
                right: Expression::Literal(crate::parser::Literal::Integer(1)),
            }));
        let res = executor.pattern_matches(&pattern, &Value::Integer(1));
        assert!(
            res.is_err(),
            "guard pattern should not be silently accepted"
        );
    }

    #[test]
    fn test_insert_enforces_unique_constraint() {
        let (executor, _temp_dir) = create_test_executor();
        let mut fields = HashMap::new();
        fields.insert("email".to_string(), crate::schema::FieldType::String);
        let schema = crate::schema::Schema::new_with_constraints(
            "customers".to_string(),
            fields,
            vec![crate::schema::SchemaConstraint::Unique {
                fields: vec!["email".to_string()],
                name: Some("uq_customers_email".to_string()),
            }],
        );
        executor.store.put_schema(&schema).unwrap();

        let q1 = parse_oql(r#"customers.insert { email: "a@x.com" }"#).unwrap();
        executor.execute_query(&q1).unwrap();

        let q2 = parse_oql(r#"customers.insert { email: "a@x.com" }"#).unwrap();
        let err = executor
            .execute_query(&q2)
            .expect_err("expected unique violation");
        assert!(err.to_string().contains("Unique constraint"));
    }

    #[test]
    fn test_insert_enforces_check_constraint() {
        let (executor, _temp_dir) = create_test_executor();
        let mut fields = HashMap::new();
        fields.insert("age".to_string(), crate::schema::FieldType::Integer);
        let schema = crate::schema::Schema::new_with_constraints(
            "people".to_string(),
            fields,
            vec![crate::schema::SchemaConstraint::Check {
                field: "age".to_string(),
                op: crate::schema::CheckOperator::Gte,
                value: Value::Integer(18),
                name: Some("age_adult".to_string()),
            }],
        );
        executor.store.put_schema(&schema).unwrap();

        let q = parse_oql(r#"people.insert { age: 12 }"#).unwrap();
        let err = executor
            .execute_query(&q)
            .expect_err("expected check violation");
        assert!(err.to_string().contains("Check constraint"));
    }

    #[test]
    fn test_insert_enforces_ref_integrity_constraint() {
        let (executor, _temp_dir) = create_test_executor();

        let mut company_fields = HashMap::new();
        company_fields.insert("id".to_string(), crate::schema::FieldType::String);
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "companies".to_string(),
                company_fields,
            ))
            .unwrap();
        executor
            .store
            .put_document(&Document::new(
                "companies".to_string(),
                crate::document::Fields::from_iter([(String::from("id"), Value::String("c1".into()))]),
            ))
            .unwrap();

        let mut finding_fields = HashMap::new();
        finding_fields.insert("company_id".to_string(), crate::schema::FieldType::String);
        let finding_schema = crate::schema::Schema::new_with_constraints(
            "findings".to_string(),
            finding_fields,
            vec![crate::schema::SchemaConstraint::RefIntegrity {
                field: "company_id".to_string(),
                target_schema: "companies".to_string(),
                target_field: Some("id".to_string()),
                required: true,
                name: Some("fk_findings_company".to_string()),
            }],
        );
        executor.store.put_schema(&finding_schema).unwrap();

        let ok_q = parse_oql(r#"findings.insert { company_id: "c1" }"#).unwrap();
        executor.execute_query(&ok_q).unwrap();

        let bad_q = parse_oql(r#"findings.insert { company_id: "missing" }"#).unwrap();
        let err = executor
            .execute_query(&bad_q)
            .expect_err("expected ref integrity violation");
        assert!(err.to_string().contains("Ref constraint"));
    }

    #[test]
    fn test_nearest_returns_ranked_documents_with_score() {
        let (executor, _temp_dir) = create_test_executor();

        let mut fields = HashMap::new();
        fields.insert("id".to_string(), crate::schema::FieldType::String);
        fields.insert(
            "embedding".to_string(),
            crate::schema::FieldType::Vector { dim: 3 },
        );
        let schema = crate::schema::Schema::new("products".to_string(), fields);
        executor.store.put_schema(&schema).unwrap();

        let q = parse_oql(
            r#"products.insert [
                { id: "p1", embedding: [1.0, 0.0, 0.0] },
                { id: "p2", embedding: [0.0, 1.0, 0.0] },
                { id: "p3", embedding: [0.9, 0.1, 0.0] }
            ]"#,
        )
        .unwrap();
        executor.execute_query(&q).unwrap();

        let nearest_q = parse_oql(
            r#"products.nearest { field: .embedding, query: [1.0, 0.0, 0.0], metric: "cosine", k: 2 }"#,
        )
        .unwrap();
        let results = executor.execute_query(&nearest_q).unwrap();

        assert_eq!(results.len(), 2);
        let top_id = results[0].get_field("id").cloned();
        assert_eq!(top_id, Some(Value::String("p1".into())));
        assert!(results[0].get_field("_score").is_some());
    }

    #[test]
    fn test_ref_scoped_filter_uses_logical_id_field() {
        let (executor, _temp_dir) = create_test_executor();

        let mut org_fields = HashMap::new();
        org_fields.insert("id".to_string(), crate::schema::FieldType::String);
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "organizations".to_string(),
                org_fields,
            ))
            .unwrap();

        let mut team_fields = HashMap::new();
        team_fields.insert("id".to_string(), crate::schema::FieldType::String);
        team_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "teams".to_string(),
                team_fields,
            ))
            .unwrap();

        let mut chunk_fields = HashMap::new();
        chunk_fields.insert("id".to_string(), crate::schema::FieldType::String);
        chunk_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        chunk_fields.insert(
            "team".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "teams".to_string(),
            )),
        );
        chunk_fields.insert("status".to_string(), crate::schema::FieldType::String);
        chunk_fields.insert(
            "embedding".to_string(),
            crate::schema::FieldType::Vector { dim: 3 },
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "kb_chunks".to_string(),
                chunk_fields,
            ))
            .unwrap();

        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(
                &parse_oql(r#"teams.insert { id: "team_payments", org: "org_1" }"#).unwrap(),
            )
            .unwrap();
        executor
            .execute_query(
                &parse_oql(
                    r#"kb_chunks.insert {
                        id: "chunk_1",
                        org: "org_1",
                        team: "team_payments",
                        status: "published",
                        embedding: [1.0, 0.0, 0.0]
                    }"#,
                )
                .unwrap(),
            )
            .unwrap();

        let q = parse_oql(
            r#"kb_chunks.where { .org.id == "org_1" && .team.id == "team_payments" }.select { id }"#,
        )
        .unwrap();
        let results = executor.execute_query(&q).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].get_field("id"),
            Some(&Value::String("chunk_1".into()))
        );
    }

    #[test]
    fn test_prefilter_documents_for_query_uses_reverse_reference_index() {
        let (executor, _temp_dir) = create_test_executor();

        let mut org_fields = HashMap::new();
        org_fields.insert("id".to_string(), crate::schema::FieldType::String);
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "organizations".to_string(),
                org_fields,
            ))
            .unwrap();

        let mut team_fields = HashMap::new();
        team_fields.insert("id".to_string(), crate::schema::FieldType::String);
        team_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "teams".to_string(),
                team_fields,
            ))
            .unwrap();

        let mut chunk_fields = HashMap::new();
        chunk_fields.insert("id".to_string(), crate::schema::FieldType::String);
        chunk_fields.insert(
            "org".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "organizations".to_string(),
            )),
        );
        chunk_fields.insert(
            "team".to_string(),
            crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                "teams".to_string(),
            )),
        );
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "kb_chunks".to_string(),
                chunk_fields,
            ))
            .unwrap();

        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_2" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(
                &parse_oql(r#"teams.insert { id: "team_payments", org: "org_1" }"#).unwrap(),
            )
            .unwrap();
        executor
            .execute_query(
                &parse_oql(r#"teams.insert { id: "team_infra", org: "org_2" }"#).unwrap(),
            )
            .unwrap();

        executor
            .execute_query(
                &parse_oql(
                    r#"kb_chunks.insert { id: "chunk_1", org: "org_1", team: "team_payments" }"#,
                )
                .unwrap(),
            )
            .unwrap();
        executor
            .execute_query(
                &parse_oql(
                    r#"kb_chunks.insert { id: "chunk_2", org: "org_2", team: "team_infra" }"#,
                )
                .unwrap(),
            )
            .unwrap();

        let q = parse_oql(
            r#"kb_chunks.where { .org.id == "org_1" && .team.id == "team_payments" }.select { id }"#,
        )
        .unwrap();

        let prefiltered = executor
            .prefilter_documents_for_query(&q)
            .unwrap()
            .expect("expected reverse-ref prefilter candidates");
        assert_eq!(prefiltered.len(), 1);
        assert_eq!(
            prefiltered[0].get_field("id"),
            Some(&Value::String("chunk_1".into()))
        );
    }

    #[test]
    fn test_prefilter_documents_for_query_uses_nested_reverse_reference_chain() {
        let (executor, _temp_dir) = create_test_executor();

        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "organizations".to_string(),
                HashMap::from([("id".to_string(), crate::schema::FieldType::String)]),
            ))
            .unwrap();
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "companies".to_string(),
                HashMap::from([
                    ("id".to_string(), crate::schema::FieldType::String),
                    (
                        "org".to_string(),
                        crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                            "organizations".to_string(),
                        )),
                    ),
                ]),
            ))
            .unwrap();
        executor
            .store
            .put_schema(&crate::schema::Schema::new(
                "findings".to_string(),
                HashMap::from([
                    ("id".to_string(), crate::schema::FieldType::String),
                    (
                        "company".to_string(),
                        crate::schema::FieldType::Reference(crate::schema::ReferenceType::new(
                            "companies".to_string(),
                        )),
                    ),
                ]),
            ))
            .unwrap();

        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"organizations.insert { id: "org_2" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"companies.insert { id: "c1", org: "org_1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"companies.insert { id: "c2", org: "org_2" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"findings.insert { id: "f1", company: "c1" }"#).unwrap())
            .unwrap();
        executor
            .execute_query(&parse_oql(r#"findings.insert { id: "f2", company: "c2" }"#).unwrap())
            .unwrap();

        let q =
            parse_oql(r#"findings.where { .company.org.id == "org_1" }.select { id }"#).unwrap();
        let prefiltered = executor
            .prefilter_documents_for_query(&q)
            .unwrap()
            .expect("expected nested reverse-ref prefilter candidates");

        assert_eq!(prefiltered.len(), 1);
        assert_eq!(
            prefiltered[0].get_field("id"),
            Some(&Value::String("f1".into()))
        );
    }

    #[test]
    fn test_nearest_rejects_dimension_mismatch() {
        let (executor, _temp_dir) = create_test_executor();

        let mut fields = HashMap::new();
        fields.insert(
            "embedding".to_string(),
            crate::schema::FieldType::Vector { dim: 2 },
        );
        let schema = crate::schema::Schema::new("items".to_string(), fields);
        executor.store.put_schema(&schema).unwrap();
        executor
            .store
            .put_document(&Document::new(
                "items".to_string(),
                crate::document::Fields::from_iter([(
                    "embedding".to_string(),
                    Value::List(vec![Value::Float(1.0), Value::Float(2.0)]),
                )]),
            ))
            .unwrap();

        let q = parse_oql(r#"items.nearest { field: .embedding, query: [1.0, 2.0, 3.0], k: 1 }"#)
            .unwrap();
        let err = executor
            .execute_query(&q)
            .expect_err("dimension mismatch expected");
        assert!(err.to_string().contains("Type error"));
    }

    #[test]
    fn test_nearest_under_an_index_declared_approximate_still_answers_exactly() {
        let (executor, _temp_dir) = create_test_executor();

        let mut fields = HashMap::new();
        fields.insert("id".to_string(), crate::schema::FieldType::String);
        fields.insert(
            "embedding".to_string(),
            crate::schema::FieldType::Vector { dim: 4 },
        );
        let schema = crate::schema::Schema::new("products".to_string(), fields);
        executor.store.put_schema(&schema).unwrap();

        executor
            .store
            .upsert_vector_index(crate::storage::VectorIndexDefinition {
                name: "idx_products_embedding".to_string(),
                schema: "products".to_string(),
                field: "embedding".to_string(),
                dimension: 4,
                metric: crate::storage::VectorMetricType::Cosine,
                index_type: crate::storage::VectorIndexType::Hnsw,
                quantization: Some("scalar".to_string()),
                state: crate::storage::VectorIndexState::Ready,
            })
            .unwrap();

        let q = parse_oql(
            r#"products.insert [
                { id: "p1", embedding: [1.0, 0.0, 0.0, 0.0] },
                { id: "p2", embedding: [0.0, 1.0, 0.0, 0.0] },
                { id: "p3", embedding: [0.9, 0.1, 0.0, 0.0] },
                { id: "p4", embedding: [0.0, 0.0, 1.0, 0.0] }
            ]"#,
        )
        .unwrap();
        executor.execute_query(&q).unwrap();

        let nearest_q = parse_oql(
            r#"products.nearest {
                field: .embedding,
                query: [1.0, 0.0, 0.0, 0.0],
                metric: "cosine",
                k: 2,
                num_candidates: 2,
                exact: false
            }"#,
        )
        .unwrap();
        let results = executor.execute_query(&nearest_q).unwrap();

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|d| d.get_field("_score").is_some()));
    }
}
