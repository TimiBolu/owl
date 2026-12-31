//! Public storage contract and engine-neutral metadata.
//!
//! Owl has one storage implementation: [`RustStore`]. The storage boundary is
//! intentionally Rust-native so allocation, WAL ordering, object identity,
//! indexing, checkpointing, and recovery can share one correctness model.

use crate::distributed::GlobalObjRef;
use crate::document::{Document, DocumentId, ObjRef, Value};
use crate::error::{OQLError, OQLResult};
use crate::parser::ComparisonOperator;
use crate::schema::{DocumentSystemField, Schema};
use crate::storage_engine::{ColumnValues, TypedCell, TypedColumn, TypedSegment};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

pub use crate::storage_engine::{
    AutoCheckpointPolicy, GroupCommitter, MaintenanceStatus, RustStore, StorageLayoutStats,
    WriteOperation,
};

/// A planner-proven top-level scalar predicate that a storage scan may apply
/// before materializing a document.
#[derive(Debug, Clone)]
pub enum ScanPredicate {
    Comparison {
        field: String,
        operator: ComparisonOperator,
        value: crate::document::Value,
    },
    And(Box<ScanPredicate>, Box<ScanPredicate>),
    Or(Box<ScanPredicate>, Box<ScanPredicate>),
}

/// Delayed-materialization output from a storage-owned projected scan.
///
/// A live scan retains immutable shared rows until the executor reaches an
/// operator or API boundary that requires public documents. The owned
/// column-major representation supports storage implementations that already
/// produce values directly. In its columns, `None` is a missing field and
/// `Some(Value::Null)` is an explicitly present null.
#[derive(Debug)]
pub struct ProjectedRowBatch {
    schema: String,
    shared_rows: Option<Vec<Arc<Document>>>,
    typed_rows: Option<TypedProjectedRows>,
    ids: Vec<DocumentId>,
    created_at: Vec<DateTime<Utc>>,
    updated_at: Vec<DateTime<Utc>>,
    versions: Vec<u64>,
    columns: Vec<ProjectedColumn>,
}

#[derive(Debug)]
struct TypedProjectedRows {
    segment: Arc<TypedSegment>,
    indices: Vec<usize>,
    field_ids: Vec<Option<u16>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ProjectedRowRef<'a> {
    batch: &'a ProjectedRowBatch,
    index: usize,
}

impl<'a> ProjectedRowRef<'a> {
    fn shared(&self) -> Option<&'a Document> {
        self.batch
            .shared_rows
            .as_ref()
            .map(|rows| rows[self.index].as_ref())
    }

    fn typed(&self) -> Option<(&'a TypedProjectedRows, usize)> {
        self.batch
            .typed_rows
            .as_ref()
            .map(|rows| (rows, rows.indices[self.index]))
    }

    /// The whole stored document, when this row is backed by one that is
    /// already in memory. It may hold more fields than were asked for.
    pub fn document(&self) -> Option<&'a Document> {
        self.shared()
    }

    pub fn id(&self) -> &'a str {
        if let Some(document) = self.shared() {
            document.id.as_str()
        } else if let Some((rows, row)) = self.typed() {
            rows.segment.document_ids[row].as_str()
        } else {
            self.batch.ids[self.index].as_str()
        }
    }

    pub fn schema(&self) -> &'a str {
        self.shared().map_or_else(
            || self.batch.schema.as_str(),
            |document| document.schema.as_str(),
        )
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        if let Some(document) = self.shared() {
            document.created_at
        } else if let Some((rows, row)) = self.typed() {
            rows.segment.created_at[row]
        } else {
            self.batch.created_at[self.index]
        }
    }

    pub fn updated_at(&self) -> DateTime<Utc> {
        if let Some(document) = self.shared() {
            document.updated_at
        } else if let Some((rows, row)) = self.typed() {
            rows.segment.updated_at[row]
        } else {
            self.batch.updated_at[self.index]
        }
    }

    pub fn version(&self) -> u64 {
        if let Some(document) = self.shared() {
            document.version
        } else if let Some((rows, row)) = self.typed() {
            rows.segment.document_versions[row]
        } else {
            self.batch.versions[self.index]
        }
    }

    pub fn fields(&self) -> ProjectedFieldIter<'a> {
        ProjectedFieldIter {
            row: *self,
            column: 0,
        }
    }
}

pub struct ProjectedFieldIter<'a> {
    row: ProjectedRowRef<'a>,
    column: usize,
}

impl<'a> Iterator for ProjectedFieldIter<'a> {
    type Item = (&'a str, ProjectedValueRef<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(column) = self.row.batch.columns.get(self.column) {
            self.column += 1;
            if let Some(document) = self.row.shared() {
                if let Some(value) = document.fields.get(&column.name) {
                    return Some((column.name.as_str(), ProjectedValueRef::Value(value)));
                }
                continue;
            }
            if let Some((rows, row)) = self.row.typed() {
                let Some(field_id) = rows.field_ids[self.column - 1] else {
                    continue;
                };
                let cell = rows
                    .segment
                    .column(field_id)
                    .expect("typed projection columns were prevalidated")
                    .cell(row)
                    .expect("validated typed projection row");
                if let Some(value) = ProjectedValueRef::from_typed(cell) {
                    return Some((column.name.as_str(), value));
                }
                continue;
            }
            if let Some(value) = column.values[self.row.index].as_ref() {
                return Some((column.name.as_str(), ProjectedValueRef::Value(value)));
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProjectedValueRef<'a> {
    Value(&'a Value),
    Null,
    String(&'a str),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    DateTime(DateTime<Utc>),
    Reference(ObjRef),
}

impl<'a> ProjectedValueRef<'a> {
    fn from_typed(value: TypedCell<'a>) -> Option<Self> {
        match value {
            TypedCell::Missing => None,
            TypedCell::Null => Some(Self::Null),
            TypedCell::String(value) => Some(Self::String(value)),
            TypedCell::Integer(value) => Some(Self::Integer(value)),
            TypedCell::Float(value) => Some(Self::Float(value)),
            TypedCell::Boolean(value) => Some(Self::Boolean(value)),
            TypedCell::DateTime(value) => Some(Self::DateTime(value)),
            TypedCell::Reference(value) => Some(Self::Reference(value)),
            // A vector column is made to be searched, never projected.
            TypedCell::Vector(_) => None,
            // A blob is read by decoding its row, never projected.
            TypedCell::Blob(_) => None,
        }
    }

    pub fn to_owned(self) -> Value {
        match self {
            Self::Value(value) => value.clone(),
            Self::Null => Value::Null,
            Self::String(value) => Value::String(value.to_owned().into()),
            Self::Integer(value) => Value::Integer(value),
            Self::Float(value) => Value::Float(value),
            Self::Boolean(value) => Value::Boolean(value),
            Self::DateTime(value) => Value::DateTime(value),
            Self::Reference(value) => Value::Reference(value),
        }
    }
}

/// Whole columns of one stored group of rows: for each field asked for, its
/// values as one typed run of memory, with which rows have a value.
///
/// This is for reading one field of many rows. A loop over a column touches
/// nothing but that column, where a loop over rows reaches into each row for
/// it.
#[derive(Debug)]
pub struct ColumnBatch {
    stamp: u64,
    rows: usize,
    /// One for each field asked for, in the order asked.
    columns: Vec<Arc<TypedColumn>>,
}

impl ColumnBatch {
    pub(crate) fn new(stamp: u64, rows: usize, columns: Vec<Arc<TypedColumn>>) -> Self {
        Self { stamp, rows, columns }
    }

    /// The same for two batches exactly when nothing was committed between
    /// them, so that row `n` of one is row `n` of the other.
    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// How many fields' columns the batch holds.
    pub fn fields(&self) -> usize {
        self.columns.len()
    }

    /// How many rows the batch holds. Row `n` of every column is the same
    /// row: the `n`th the store gives when asked for the collection's rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The column of the field asked for at position `field`.
    pub fn column(&self, field: usize) -> Column<'_> {
        Column {
            column: &self.columns[field],
        }
    }
}

/// One field of every row of a [`ColumnBatch`].
#[derive(Debug, Clone, Copy)]
pub struct Column<'a> {
    column: &'a TypedColumn,
}

/// A column's values. A row without a value holds a placeholder here; ask
/// [`Column::has_value`].
#[derive(Debug, Clone, Copy)]
pub enum ColumnData<'a> {
    /// The text of row `n` is `bytes[offsets[n]..offsets[n + 1]]`, valid UTF-8.
    Strings { offsets: &'a [u32], bytes: &'a [u8] },
    Integers(&'a [i64]),
    Floats(&'a [f64]),
    /// 0 or 1.
    Booleans(&'a [u8]),
    DateTimes(&'a [DateTime<Utc>]),
    References(&'a [crate::document::ObjRef]),
    /// Row `n` is `values[n * dimension..(n + 1) * dimension]`.
    Vectors { dimension: usize, values: &'a [f32] },
}

impl<'a> Column<'a> {
    pub fn data(&self) -> ColumnData<'a> {
        match &self.column.values {
            ColumnValues::Strings { offsets, bytes } => ColumnData::Strings { offsets, bytes },
            ColumnValues::Integers(values) => ColumnData::Integers(values),
            ColumnValues::Floats(values) => ColumnData::Floats(values),
            ColumnValues::Booleans(values) => ColumnData::Booleans(values),
            ColumnValues::DateTimes(values) => ColumnData::DateTimes(values),
            ColumnValues::References(values) => ColumnData::References(values),
            ColumnValues::Vectors { dimension, values } => {
                ColumnData::Vectors { dimension: *dimension, values }
            }
            ColumnValues::Blobs { .. } => {
                unreachable!("a column given out is built from one field of one kind")
            }
        }
    }

    /// Whether the row holds a value: the field is there and is not null.
    #[inline]
    pub fn has_value(&self, row: usize) -> bool {
        let (byte, bit) = (row / 8, 1u8 << (row % 8));
        self.column.presence[byte] & bit != 0 && self.column.nulls[byte] & bit == 0
    }

    /// Whether the row holds the field at all, null or not.
    #[inline]
    pub fn is_present(&self, row: usize) -> bool {
        self.column.presence[row / 8] & (1u8 << (row % 8)) != 0
    }

    /// The text of a row of a column of strings.
    #[inline]
    pub fn text(offsets: &[u32], bytes: &'a [u8], row: usize) -> &'a str {
        // The segment was checked to hold valid UTF-8 when it was loaded.
        std::str::from_utf8(&bytes[offsets[row] as usize..offsets[row + 1] as usize]).unwrap_or("")
    }
}

/// The rows a search is confined to.
#[derive(Clone, Copy, Debug)]
pub enum VectorCandidates<'a> {
    /// The rows at these positions of the columns stamped `stamp`: what a
    /// filter judged from columns chose.
    Positions { stamp: u64, positions: &'a [u32] },
    /// The rows of the collection searched that refer to this row, through
    /// `field` when one is named and through any field otherwise.
    Referring {
        target_schema: &'a str,
        target_id: &'a str,
        field: Option<&'a str>,
    },
}

static STATEMENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Told by the executor that a statement is starting. A store that builds
/// something on a collection's second read counts reads by this, so that
/// one statement asking twice is one read.
pub fn statement_begins() {
    STATEMENTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Which statement is running: a number that moves when one starts.
pub fn statement_now() -> u64 {
    STATEMENTS.load(std::sync::atomic::Ordering::Relaxed)
}

pub struct ProjectedRows<'a> {
    batch: &'a ProjectedRowBatch,
    index: usize,
}

impl<'a> Iterator for ProjectedRows<'a> {
    type Item = ProjectedRowRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = (self.index < self.batch.len()).then_some(ProjectedRowRef {
            batch: self.batch,
            index: self.index,
        });
        self.index += usize::from(row.is_some());
        row
    }
}

#[derive(Debug)]
struct ProjectedColumn {
    name: String,
    values: Vec<Option<crate::document::Value>>,
}

impl ProjectedRowBatch {
    pub fn with_capacity(schema: String, fields: &[String], capacity: usize) -> Self {
        Self {
            schema,
            shared_rows: None,
            typed_rows: None,
            ids: Vec::with_capacity(capacity),
            created_at: Vec::with_capacity(capacity),
            updated_at: Vec::with_capacity(capacity),
            versions: Vec::with_capacity(capacity),
            columns: fields
                .iter()
                .map(|name| ProjectedColumn {
                    name: name.clone(),
                    values: Vec::with_capacity(capacity),
                })
                .collect(),
        }
    }

    pub fn shared_with_capacity(schema: String, fields: &[String], capacity: usize) -> Self {
        let mut batch = Self::with_capacity(schema, fields, 0);
        batch.shared_rows = Some(Vec::with_capacity(capacity));
        batch
    }

    pub(crate) fn typed(
        schema: String,
        fields: &[String],
        field_ids: Vec<Option<u16>>,
        segment: Arc<TypedSegment>,
        capacity: usize,
    ) -> Self {
        debug_assert_eq!(fields.len(), field_ids.len());
        let mut batch = Self::with_capacity(schema, fields, 0);
        batch.typed_rows = Some(TypedProjectedRows {
            segment,
            indices: Vec::with_capacity(capacity),
            field_ids,
        });
        batch
    }

    pub(crate) fn push_typed(&mut self, row: usize) {
        self.typed_rows
            .as_mut()
            .expect("typed row batch was not initialized")
            .indices
            .push(row);
    }

    pub fn push(&mut self, document: &Document) {
        debug_assert!(self.shared_rows.is_none());
        self.ids.push(document.id.clone());
        self.created_at.push(document.created_at);
        self.updated_at.push(document.updated_at);
        self.versions.push(document.version);
        for column in &mut self.columns {
            column
                .values
                .push(document.fields.get(&column.name).cloned());
        }
    }

    pub fn push_shared(&mut self, document: Arc<Document>) {
        self.shared_rows
            .as_mut()
            .expect("shared row batch was not initialized for shared ownership")
            .push(document);
    }

    pub fn len(&self) -> usize {
        self.shared_rows.as_ref().map_or_else(
            || {
                self.typed_rows
                    .as_ref()
                    .map_or(self.ids.len(), |rows| rows.indices.len())
            },
            Vec::len,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn rows(&self) -> ProjectedRows<'_> {
        ProjectedRows {
            batch: self,
            index: 0,
        }
    }

    pub fn truncate(&mut self, len: usize) {
        if let Some(rows) = &mut self.shared_rows {
            rows.truncate(len);
            return;
        }
        if let Some(rows) = &mut self.typed_rows {
            rows.indices.truncate(len);
            return;
        }
        self.ids.truncate(len);
        self.created_at.truncate(len);
        self.updated_at.truncate(len);
        self.versions.truncate(len);
        for column in &mut self.columns {
            column.values.truncate(len);
        }
    }

    pub fn split_off(&mut self, at: usize) -> Self {
        if let Some(rows) = &mut self.shared_rows {
            return Self {
                schema: self.schema.clone(),
                shared_rows: Some(rows.split_off(at)),
                typed_rows: None,
                ids: Vec::new(),
                created_at: Vec::new(),
                updated_at: Vec::new(),
                versions: Vec::new(),
                columns: self
                    .columns
                    .iter()
                    .map(|column| ProjectedColumn {
                        name: column.name.clone(),
                        values: Vec::new(),
                    })
                    .collect(),
            };
        }
        if let Some(rows) = &mut self.typed_rows {
            return Self {
                schema: self.schema.clone(),
                shared_rows: None,
                typed_rows: Some(TypedProjectedRows {
                    segment: rows.segment.clone(),
                    indices: rows.indices.split_off(at),
                    field_ids: rows.field_ids.clone(),
                }),
                ids: Vec::new(),
                created_at: Vec::new(),
                updated_at: Vec::new(),
                versions: Vec::new(),
                columns: self
                    .columns
                    .iter()
                    .map(|column| ProjectedColumn {
                        name: column.name.clone(),
                        values: Vec::new(),
                    })
                    .collect(),
            };
        }
        Self {
            schema: self.schema.clone(),
            shared_rows: None,
            typed_rows: None,
            ids: self.ids.split_off(at),
            created_at: self.created_at.split_off(at),
            updated_at: self.updated_at.split_off(at),
            versions: self.versions.split_off(at),
            columns: self
                .columns
                .iter_mut()
                .map(|column| ProjectedColumn {
                    name: column.name.clone(),
                    values: column.values.split_off(at),
                })
                .collect(),
        }
    }

    pub fn into_documents(self) -> Vec<Document> {
        if let Some(rows) = self.shared_rows {
            return rows
                .into_iter()
                .map(|document| {
                    let projected = self
                        .columns
                        .iter()
                        .filter_map(|column| {
                            document
                                .fields
                                .get(&column.name)
                                .cloned()
                                .map(|value| (column.name.clone(), value))
                        })
                        .collect();
                    document.with_projected_fields(projected)
                })
                .collect();
        }
        if self.typed_rows.is_some() {
            return self
                .rows()
                .map(|row| Document {
                    id: row.id().to_owned(),
                    schema: row.schema().into(),
                    fields: row
                        .fields()
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect(),
                    created_at: row.created_at(),
                    updated_at: row.updated_at(),
                    version: row.version(),
                })
                .collect();
        }
        let row_count = self.ids.len();
        let mut documents = self
            .ids
            .into_iter()
            .zip(self.created_at)
            .zip(self.updated_at)
            .zip(self.versions)
            .map(|(((id, created_at), updated_at), version)| Document {
                id,
                schema: self.schema.as_str().into(),
                fields: crate::document::Fields::with_capacity_and_hasher(self.columns.len(), Default::default()),
                created_at,
                updated_at,
                version,
            })
            .collect::<Vec<_>>();
        debug_assert_eq!(documents.len(), row_count);
        for column in self.columns {
            for (document, value) in documents.iter_mut().zip(column.values) {
                if let Some(value) = value {
                    document.fields.insert(column.name.clone(), value);
                }
            }
        }
        documents
    }
}

#[cfg(test)]
mod projected_batch_tests {
    use super::*;
    use crate::document::Value;

    fn row(id: &str, include_optional: bool) -> Arc<Document> {
        let mut fields = crate::document::Fields::from_iter([(
            "message".to_string(),
            Value::String(format!("message-{id}").into()),
        )]);
        if include_optional {
            fields.insert("optional".to_string(), Value::Null);
        }
        Arc::new(Document::with_id(
            id.to_string(),
            "events".to_string(),
            fields,
        ))
    }

    #[test]
    fn shared_projection_preserves_missing_and_explicit_null() {
        let fields = vec!["message".to_string(), "optional".to_string()];
        let first = row("one", false);
        let second = row("two", true);
        let first_created_at = first.created_at;

        let mut batch = ProjectedRowBatch::shared_with_capacity("events".into(), &fields, 2);
        batch.push_shared(first);
        batch.push_shared(second);

        let tail = batch.split_off(1);
        let head = batch.into_documents();
        let tail = tail.into_documents();

        assert_eq!(head[0].id, "one");
        assert_eq!(head[0].created_at, first_created_at);
        assert!(!head[0].fields.contains_key("optional"));
        assert_eq!(tail[0].fields.get("optional"), Some(&Value::Null));
        assert_eq!(
            tail[0].fields.get("message"),
            Some(&Value::String("message-two".into()))
        );
    }

    #[test]
    fn owned_projection_truncates_metadata_and_columns_together() {
        let fields = vec!["message".to_string(), "optional".to_string()];
        let first = row("one", false);
        let second = row("two", true);
        let mut batch = ProjectedRowBatch::with_capacity("events".into(), &fields, 2);
        batch.push(&first);
        batch.push(&second);
        batch.truncate(1);

        let documents = batch.into_documents();
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].id, "one");
        assert_eq!(
            documents[0].fields.get("message"),
            Some(&Value::String("message-one".into()))
        );
        assert!(!documents[0].fields.contains_key("optional"));
    }
}

pub trait DocumentStore: Send + Sync + 'static {
    /// Whether this store can authoritatively evaluate pushed scalar boolean
    /// predicates and materialize only requested result fields.
    fn supports_storage_owned_scan(&self) -> bool {
        false
    }

    /// Whether this store has transaction-local writes that are not yet
    /// represented in committed access paths.
    fn has_pending_writes(&self) -> OQLResult<bool> {
        Ok(false)
    }

    fn get_document(&self, schema: &str, id: &DocumentId) -> OQLResult<Option<Document>>;
    /// Those of the documents named by `ids` that there are, in the order
    /// asked. A store that others write to must give them as they stood at
    /// one moment, as a scan does: a commit is seen in all of them or none.
    fn get_documents(&self, schema: &str, ids: &[DocumentId]) -> OQLResult<Vec<Document>> {
        let mut documents = Vec::with_capacity(ids.len());
        for id in ids {
            documents.extend(self.get_document(schema, id)?);
        }
        Ok(documents)
    }
    fn put_document(&self, document: &Document) -> OQLResult<()>;
    /// Persist a document batch. Backends may override this to provide one
    /// atomic durability boundary; the default preserves compatibility.
    fn put_documents(&self, documents: &[Document]) -> OQLResult<()> {
        for document in documents {
            self.put_document(document)?;
        }
        Ok(())
    }
    fn delete_document(&self, schema: &str, id: &DocumentId) -> OQLResult<bool>;
    fn scan_documents(&self, schema: &str) -> OQLResult<Vec<Document>>;
    /// Scan documents while materializing only the requested top-level user
    /// fields. Document identity and system metadata are always preserved.
    ///
    /// The default keeps storage implementations compatible. Engines with a
    /// decoded object directory or projection-aware record format should
    /// override this to avoid cloning or decoding unneeded values.
    fn scan_documents_projection(
        &self,
        schema: &str,
        fields: &[String],
    ) -> OQLResult<Vec<Document>> {
        let documents = self.scan_documents(schema)?;
        Ok(documents
            .into_iter()
            .map(|document| {
                let projected = fields
                    .iter()
                    .filter_map(|field| {
                        document
                            .fields
                            .get(field)
                            .cloned()
                            .map(|value| (field.clone(), value))
                    })
                    .collect();
                document.with_projected_fields(projected)
            })
            .collect())
    }
    /// Attempt a storage-local filtered scan. `None` asks the executor to use
    /// the ordinary scan plus filter operators. Implementations must preserve
    /// the same comparison semantics and transaction visibility as OQL.
    fn scan_documents_filtered_projection(
        &self,
        _schema: &str,
        _filters: &[ScanPredicate],
        _fields: Option<&[String]>,
    ) -> OQLResult<Option<Vec<Document>>> {
        Ok(None)
    }
    /// Every document of a collection, shared rather than copied when the
    /// store already holds it, in the order `scan_documents` gives. `None`
    /// when the store cannot lend them, as while a transaction has writes
    /// of its own to overlay.
    fn scan_documents_shared(&self, _schema: &str) -> OQLResult<Option<Vec<Arc<Document>>>> {
        Ok(None)
    }
    /// Show `visit` every document of a collection, in the order
    /// `scan_documents` gives, a bounded number at a time, so that reading
    /// a collection does not need all of it in memory at once. `visit`
    /// returns whether to go on. With `fields`, a document read from its
    /// record may hold only those fields; one the store already holds is
    /// shown whole.
    ///
    /// `Some(true)` when every document was shown, `Some(false)` when
    /// `visit` stopped it. `None` when the store cannot do this, or the
    /// collection was written to part way through: what the caller made
    /// of the documents shown so far is then of no use to it.
    fn scan_documents_in_chunks(
        &self,
        _schema: &str,
        _fields: Option<&[String]>,
        _visit: &mut dyn FnMut(&[Arc<Document>]) -> OQLResult<bool>,
    ) -> OQLResult<Option<bool>> {
        Ok(None)
    }
    /// How many documents a collection holds, when the store knows without
    /// reading them.
    fn collection_len(&self, _schema: &str) -> OQLResult<Option<usize>> {
        Ok(None)
    }

    /// Whether a collection of this name has ever been written to or
    /// declared, even if it holds nothing now. A store that cannot say
    /// answers no.
    fn collection_was_made(&self, _schema: &str) -> OQLResult<bool> {
        Ok(false)
    }

    /// The first `limit` rows, in order of id, that pass `filters`, reading
    /// no further than the last of them. `None` asks the executor to scan.
    fn scan_first_documents(
        &self,
        _schema: &str,
        _filters: &[ScanPredicate],
        _fields: Option<&[String]>,
        _limit: usize,
    ) -> OQLResult<Option<Vec<Document>>> {
        Ok(None)
    }
    /// The whole columns of `fields`, for every row of a collection, in
    /// the order `scan_documents_shared` gives the rows. `None` when the
    /// store cannot give them: a field's type has no column form, the rows
    /// are not all held, or there are writes not yet committed.
    fn scan_columns(&self, _schema: &str, _fields: &[String]) -> OQLResult<Option<Vec<ColumnBatch>>> {
        Ok(None)
    }
    /// [`Self::scan_columns`], for a caller whose only other way is to
    /// read every row: when the columns are more than the store may keep
    /// between queries, it makes them all the same, gives them for this
    /// once and lets them go. Making them is a pass over the collection,
    /// so a caller with a cheaper way, such as an index, asks
    /// `scan_columns` and takes its `None`.
    fn scan_columns_for_once(&self, schema: &str, fields: &[String]) -> OQLResult<Option<Vec<ColumnBatch>>> {
        self.scan_columns(schema, fields)
    }
    /// Every row's vector in `field`, packed one after another, for a
    /// search to compare: row `n` of the column is row `n` of the
    /// collection as `scan_documents_shared` gives it. Kept until the next
    /// commit when it fits what the store may keep, and otherwise made for
    /// this once. `None` when the store cannot give it: the field is not a
    /// vector, a row holds one of another length, or there are writes not
    /// yet committed.
    fn scan_vector_column(&self, _schema: &str, _field: &str) -> OQLResult<Option<ColumnBatch>> {
        Ok(None)
    }
    /// The `k` rows whose vector in `field` is nearest `query`, nearest
    /// first with rows equally near in order of id, each with its score,
    /// from an index the store keeps for the field; and what the search
    /// did. `exact` compares every vector the index holds. Otherwise the
    /// nearest of its lists are compared until `compare` vectors have
    /// been, or as many as the index chooses when that is not given.
    ///
    /// `None` when there is no such index to ask: none is declared for the
    /// field with this metric, the store keeps none, or there are writes
    /// not yet committed.
    #[allow(clippy::too_many_arguments)]
    fn search_vector_index(
        &self,
        _schema: &str,
        _field: &str,
        _query: &[f32],
        _metric: crate::vector::Metric,
        _k: usize,
        _exact: bool,
        _compare: Option<usize>,
    ) -> OQLResult<Option<(Vec<(Arc<Document>, f32)>, crate::storage_engine::VectorSearched)>> {
        Ok(None)
    }
    /// [`Self::search_vector_index`], confined to rows chosen some other
    /// way. Every one of those rows that has a vector is compared, so the
    /// answer is exact: the `k` nearest of them. `None` as there, and when
    /// the rows chosen are no longer what they were chosen from.
    fn search_vector_index_among(
        &self,
        _schema: &str,
        _field: &str,
        _query: &[f32],
        _metric: crate::vector::Metric,
        _k: usize,
        _among: VectorCandidates<'_>,
    ) -> OQLResult<Option<(Vec<(Arc<Document>, f32)>, crate::storage_engine::VectorSearched)>> {
        Ok(None)
    }
    /// Something the caller made from columns stamped `stamp`, kept under
    /// `key` for as long as those columns are good. `None` when nothing was
    /// kept, or something has been committed since.
    fn kept_with_columns(
        &self,
        _key: &str,
        _stamp: u64,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        None
    }
    /// Keep `value` under `key` until the next commit, if the columns
    /// stamped `stamp` are still good.
    fn keep_with_columns(&self, _key: &str, _stamp: u64, _value: Arc<dyn std::any::Any + Send + Sync>) {}
    /// The same rows as `scan_referencing_documents_shared`, of which only
    /// `read` will be read. A row the store holds decoded is given whole. A
    /// row it would have to decode is decoded only so far: it may hold
    /// nothing but those fields, and is not kept.
    fn scan_referencing_documents_reading(
        &self,
        target_schema: &str,
        target_id: &DocumentId,
        source_schema: Option<&str>,
        field_path: Option<&str>,
        _read: &[String],
    ) -> OQLResult<Vec<Arc<Document>>> {
        self.scan_referencing_documents_shared(target_schema, target_id, source_schema, field_path)
    }
    /// The rows at `positions` in the columns stamped `stamp`, in that
    /// order. This is how rows chosen by their columns are read: only they
    /// are, and a store that does not hold them decoded decodes just them.
    /// `None` when those columns are no longer the collection's.
    fn rows_of_columns(
        &self,
        _schema: &str,
        _stamp: u64,
        _positions: &[u32],
    ) -> OQLResult<Option<Vec<Arc<Document>>>> {
        Ok(None)
    }
    /// The collection's rows as `scan_documents_shared` gives them, and the
    /// columns of `fields` over exactly those rows: row `n` of each column
    /// is row `n` of the rows. For choosing rows by their columns and then
    /// reading only the rows chosen.
    fn scan_rows_and_columns(
        &self,
        _schema: &str,
        _fields: &[String],
    ) -> OQLResult<Option<(Arc<Vec<Arc<Document>>>, ColumnBatch)>> {
        Ok(None)
    }
    /// Attempt the same pushed scan while retaining projected fields in
    /// column-major batches. Stores should return batches in authoritative scan
    /// order and keep each batch reasonably cache-sized.
    fn scan_projected_batches(
        &self,
        _schema: &str,
        _filters: &[ScanPredicate],
        _fields: &[String],
        _batch_rows: usize,
    ) -> OQLResult<Option<Vec<ProjectedRowBatch>>> {
        Ok(None)
    }
    fn get_schema(&self, name: &str) -> OQLResult<Option<Schema>>;
    /// The schema without copying it, for a reader that only looks.
    fn get_schema_shared(&self, name: &str) -> OQLResult<Option<std::sync::Arc<Schema>>> {
        Ok(self.get_schema(name)?.map(std::sync::Arc::new))
    }
    fn put_schema(&self, schema: &Schema) -> OQLResult<()>;

    fn delete_schema(&self, _name: &str) -> OQLResult<bool> {
        Ok(false)
    }

    fn list_schemas(&self) -> OQLResult<Vec<String>>;

    fn upsert_scalar_index(&self, _index: ScalarIndexDefinition) -> OQLResult<()> {
        Err(OQLError::generic(
            "scalar indexes are not supported by this store",
        ))
    }

    fn delete_scalar_index(&self, _schema: &str, _name: &str) -> OQLResult<bool> {
        Err(OQLError::generic(
            "scalar indexes are not supported by this store",
        ))
    }

    fn list_scalar_indexes(&self, _schema: Option<&str>) -> OQLResult<Vec<ScalarIndexDefinition>> {
        Ok(Vec::new())
    }

    /// Scan a native typed scalar index. `None` means this storage backend has
    /// no native execution path and the caller may use a compatibility path.
    fn scan_scalar_index(
        &self,
        _schema: &str,
        _name: &str,
        _range: &ScalarIndexRange,
    ) -> OQLResult<Option<ScalarIndexScanPage>> {
        Ok(None)
    }

    /// The internal reference of every row of a collection, for asking
    /// something of each row by its reference alone, with the stamp a
    /// [`ColumnBatch`] of the same rows would have. Of a batch with that
    /// stamp and as many rows, row `n` is the row referred to by the `n`th.
    /// `None` when this backend cannot list them.
    fn collection_object_refs(&self, _schema: &str) -> OQLResult<Option<(u64, Arc<Vec<ObjRef>>)>> {
        Ok(None)
    }

    /// Show `visitor` every entry of a native scalar index in `range`, as
    /// its encoded key and the object filed under it, in key order, without
    /// copying the keys. The range's limit and cursor are not applied. The
    /// visitor must not call back into the store. `false` means this backend
    /// has no such index.
    fn visit_scalar_index(
        &self,
        _schema: &str,
        _name: &str,
        _range: &ScalarIndexRange,
        _visitor: &mut dyn FnMut(&[u8], crate::document::ObjRef),
    ) -> OQLResult<bool> {
        Ok(false)
    }

    fn list_references_to(
        &self,
        _target_schema: &str,
        _target_id: &DocumentId,
        _source_schema: Option<&str>,
        _field_path: Option<&str>,
    ) -> OQLResult<Vec<ReverseReferenceEntry>> {
        Ok(Vec::new())
    }

    fn scan_referencing_documents(
        &self,
        target_schema: &str,
        target_id: &DocumentId,
        source_schema: Option<&str>,
        field_path: Option<&str>,
    ) -> OQLResult<Vec<Document>> {
        let edges = self.list_references_to(target_schema, target_id, source_schema, field_path)?;
        let mut seen = HashSet::new();
        let mut documents = Vec::new();
        for edge in edges {
            let key = (edge.source_schema, edge.source_id);
            if seen.insert(key.clone()) {
                if let Some(document) = self.get_document(&key.0, &key.1)? {
                    documents.push(document);
                }
            }
        }
        Ok(documents)
    }

    /// Run `work`, which reads and then writes through this store, so that
    /// its writes apply only if what it wrote had not been changed by
    /// someone else since it began. A store that can tell runs `work` again
    /// when it had been, so `work` must compute its writes afresh each
    /// time. The default runs it once, for stores with a single writer.
    fn run_atomically(&self, work: &mut dyn FnMut() -> OQLResult<()>) -> OQLResult<()> {
        work()
    }

    /// Whether a document with this id exists, counting what the open
    /// transaction has written. A store answers without reading the
    /// document when it can.
    fn document_exists(&self, schema: &str, id: &DocumentId) -> OQLResult<bool> {
        Ok(self.get_document(schema, id)?.is_some())
    }

    /// The value by which a document being written points at this one:
    /// `None` when there is no such document, counting what the open
    /// transaction has written.
    fn reference_to(&self, schema: &str, id: &DocumentId) -> OQLResult<Option<Value>> {
        if !self.document_exists(schema, id)? {
            return Ok(None);
        }
        if let Some(reference) = self.get_global_objref(schema, id)? {
            return Ok(Some(Value::GlobalReference(reference)));
        }
        Ok(self.get_objref(schema, id)?.map(Value::Reference))
    }

    /// The reference by which stored documents point at this document, when
    /// the store can say without reading it.
    fn object_ref_of(
        &self,
        _schema: &str,
        _id: &DocumentId,
    ) -> OQLResult<Option<crate::document::ObjRef>> {
        Ok(None)
    }

    /// For each of `targets`, the rows of `source` that refer to it through
    /// `field`, or through any field when none is named: the rows that
    /// `scan_referencing_documents` gives, by reference and in its order,
    /// without reading them. `None` when the store cannot say so, as for a
    /// transaction with writes of its own.
    fn walk_referrers(
        &self,
        _targets: &[crate::document::ObjRef],
        _source: &str,
        _field: Option<&str>,
    ) -> OQLResult<Option<Vec<Vec<crate::document::ObjRef>>>> {
        Ok(None)
    }

    /// The rows of `source` whose `field` refers to any of the documents
    /// `ids` names, as they stood at one moment: a row that a commit points
    /// from one of them to another is given once. `None` when there are more
    /// than `at_most`, or the store cannot say, as for a transaction with
    /// writes of its own. `field` holds one reference.
    fn rows_referring_to_any(
        &self,
        _target_schema: &str,
        _ids: &[DocumentId],
        _source: &str,
        _field: &str,
        _at_most: usize,
    ) -> OQLResult<Option<Vec<Arc<Document>>>> {
        Ok(None)
    }

    /// Show `visit` each row of `source` that refers to the target through
    /// `field`, in the order `scan_referencing_documents` gives them, where
    /// the store holds it: nothing is listed or copied. `false` when the
    /// store cannot show them all, and whatever was shown is then to be
    /// disregarded. `field` holds one reference, so no row refers twice.
    /// `visit` must not read the store.
    fn visit_referrers(
        &self,
        _target_schema: &str,
        _target_id: &DocumentId,
        _source: &str,
        _field: &str,
        _visit: &mut dyn FnMut(&Document) -> OQLResult<()>,
    ) -> OQLResult<bool> {
        Ok(false)
    }

    /// For each of `rows`, the live row its `field` refers to, if any.
    /// `None` when the store cannot say, or a row holds something else there.
    fn walk_references(
        &self,
        _rows: &[crate::document::ObjRef],
        _field: &str,
    ) -> OQLResult<Option<Vec<Option<crate::document::ObjRef>>>> {
        Ok(None)
    }

    /// The rows themselves, lent where the store holds them. `None` when
    /// the store cannot give every one of them.
    fn walk_rows_shared(
        &self,
        _rows: &[crate::document::ObjRef],
    ) -> OQLResult<Option<Vec<std::sync::Arc<Document>>>> {
        Ok(None)
    }

    /// The rows themselves, with only the fields `wanted` when some are
    /// named. `None` when the store cannot give every one of them.
    fn walk_rows(
        &self,
        _rows: &[crate::document::ObjRef],
        _wanted: Option<&[String]>,
    ) -> OQLResult<Option<Vec<Document>>> {
        Ok(None)
    }

    /// The same rows as `scan_referencing_documents`, in the same order,
    /// shared rather than copied when the store already holds them.
    fn scan_referencing_documents_shared(
        &self,
        target_schema: &str,
        target_id: &DocumentId,
        source_schema: Option<&str>,
        field_path: Option<&str>,
    ) -> OQLResult<Vec<Arc<Document>>> {
        Ok(self
            .scan_referencing_documents(target_schema, target_id, source_schema, field_path)?
            .into_iter()
            .map(Arc::new)
            .collect())
    }

    fn upsert_vector_index(&self, _index: VectorIndexDefinition) -> OQLResult<()> {
        Err(OQLError::generic(
            "vector indexes are not supported by this store",
        ))
    }

    fn delete_vector_index(&self, _schema: &str, _name: &str) -> OQLResult<bool> {
        Err(OQLError::generic(
            "vector indexes are not supported by this store",
        ))
    }

    fn list_vector_indexes(&self, _schema: Option<&str>) -> OQLResult<Vec<VectorIndexDefinition>> {
        Ok(Vec::new())
    }

    fn vector_ann_search(
        &self,
        _index: &VectorIndexDefinition,
        _documents: &[Document],
        _query: &[f32],
        _k: usize,
        _num_candidates: usize,
    ) -> OQLResult<Option<Vec<VectorAnnHit>>> {
        Ok(None)
    }

    fn build_vector_index(
        &self,
        _schema: &str,
        _name: &str,
        _force_rebuild: bool,
    ) -> OQLResult<VectorIndexBuildReport> {
        Err(OQLError::generic("vector index build is not implemented"))
    }

    fn vector_index_status(
        &self,
        _schema: &str,
        _name: &str,
    ) -> OQLResult<Option<VectorIndexStatus>> {
        Ok(None)
    }

    fn navigate_reference(
        &self,
        _object_ref: &crate::document::ObjRef,
    ) -> OQLResult<Option<Document>> {
        Ok(None)
    }

    /// The document a reference points at, shared rather than copied when
    /// the store already holds it.
    fn navigate_reference_shared(
        &self,
        object_ref: &crate::document::ObjRef,
    ) -> OQLResult<Option<Arc<Document>>> {
        Ok(self.navigate_reference(object_ref)?.map(Arc::new))
    }

    fn navigate_references(
        &self,
        object_refs: &[crate::document::ObjRef],
    ) -> OQLResult<Vec<Option<Document>>> {
        object_refs
            .iter()
            .map(|object_ref| self.navigate_reference(object_ref))
            .collect()
    }

    fn navigate_reference_projection(
        &self,
        object_ref: &crate::document::ObjRef,
        fields: &[String],
    ) -> OQLResult<Option<Document>> {
        let Some(mut document) = self.navigate_reference(object_ref)? else {
            return Ok(None);
        };
        let selected = fields.iter().collect::<HashSet<_>>();
        document.fields.retain(|name, _| selected.contains(name));
        for field in fields {
            if let Some(system_field) = DocumentSystemField::from_name(field) {
                let value = system_field.value(&document);
                document.fields.insert(field.clone(), value);
            }
        }
        Ok(Some(document))
    }

    /// Resolve a group of stable references with one projection description.
    ///
    /// Backends can override this to amortize catalog lookups, locks, and
    /// projection compilation across an execution chunk.
    fn navigate_references_projection(
        &self,
        object_refs: &[crate::document::ObjRef],
        fields: &[String],
    ) -> OQLResult<Vec<Option<Document>>> {
        object_refs
            .iter()
            .map(|object_ref| self.navigate_reference_projection(object_ref, fields))
            .collect()
    }

    fn navigate_global_reference(&self, _object_ref: &GlobalObjRef) -> OQLResult<Option<Document>> {
        Ok(None)
    }

    fn get_objref(
        &self,
        _schema: &str,
        _id: &DocumentId,
    ) -> OQLResult<Option<crate::document::ObjRef>> {
        Ok(None)
    }

    fn get_global_objref(
        &self,
        _schema: &str,
        _id: &DocumentId,
    ) -> OQLResult<Option<GlobalObjRef>> {
        Ok(None)
    }

    fn as_any(&self) -> &dyn std::any::Any;
}

pub type Storage = Arc<dyn DocumentStore>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScalarIndexDefinition {
    pub name: String,
    pub schema: String,
    pub fields: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScalarIndexBound {
    pub values: Vec<crate::document::Value>,
    pub inclusive: bool,
    /// Advance to the first key after this encoded component prefix. This is
    /// used for composite-prefix and range bounds without inventing sentinels.
    pub prefix_end: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ScalarIndexDirection {
    #[default]
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScalarIndexRange {
    pub lower: Option<ScalarIndexBound>,
    pub upper: Option<ScalarIndexBound>,
    pub limit: Option<usize>,
    pub after: Option<ScalarIndexCursor>,
    pub direction: ScalarIndexDirection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScalarIndexCursor {
    pub version: u8,
    pub schema: String,
    pub index_name: String,
    pub key: Vec<u8>,
    pub object_ref: crate::document::ObjRef,
    pub direction: ScalarIndexDirection,
}

impl ScalarIndexCursor {
    pub fn encode(&self) -> OQLResult<String> {
        use base64::Engine;
        let bytes = bincode::serialize(self).map_err(|error| {
            OQLError::serialization_error(&format!("cannot encode index cursor: {error}"), None)
        })?;
        let mut framed = bytes;
        let checksum = crc32fast::hash(&framed);
        framed.extend_from_slice(&checksum.to_le_bytes());
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(framed))
    }

    pub fn decode(encoded: &str) -> OQLResult<Self> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|error| OQLError::generic(&format!("invalid index cursor: {error}")))?;
        if bytes.len() < 4 {
            return Err(OQLError::generic("index cursor is truncated"));
        }
        let (payload, checksum) = bytes.split_at(bytes.len() - 4);
        if crc32fast::hash(payload) != u32::from_le_bytes(checksum.try_into().unwrap()) {
            return Err(OQLError::generic("index cursor checksum mismatch"));
        }
        let cursor: Self = bincode::deserialize(payload).map_err(|error| {
            OQLError::serialization_error(&format!("cannot decode index cursor: {error}"), None)
        })?;
        if cursor.version != 2 || cursor.key.is_empty() || cursor.object_ref.is_null() {
            return Err(OQLError::generic("invalid index cursor contents"));
        }
        Ok(cursor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalarIndexScanPage {
    pub object_refs: Vec<crate::document::ObjRef>,
    /// Encoded typed key corresponding one-for-one with `object_refs`.
    pub encoded_keys: Vec<Vec<u8>>,
    pub next_cursor: Option<ScalarIndexCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReverseReferenceEntry {
    pub source_schema: String,
    pub source_id: DocumentId,
    pub field_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorIndexState {
    Creating,
    Ready,
    Rebuilding,
    Degraded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorIndexType {
    Exact,
    Hnsw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VectorMetricType {
    Cosine,
    L2,
    Dot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorIndexDefinition {
    pub name: String,
    pub schema: String,
    pub field: String,
    pub dimension: u32,
    pub metric: VectorMetricType,
    pub index_type: VectorIndexType,
    pub quantization: Option<String>,
    pub state: VectorIndexState,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorAnnHit {
    pub index: usize,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorIndexBuildReport {
    pub indexed_documents: usize,
    pub skipped_documents: usize,
    pub total_documents: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VectorIndexStatus {
    pub schema: String,
    pub name: String,
    pub state: VectorIndexState,
    pub file_exists: bool,
    pub file_size_bytes: Option<u64>,
    pub file_mtime_unix_seconds: Option<u64>,
}

pub fn create_storage_with_fs(
    path: &str,
    size: usize,
    filesystem: Arc<dyn crate::simulation::filesystem::FileSystem>,
) -> OQLResult<Storage> {
    Ok(Arc::new(RustStore::new_with_fs(path, size, filesystem)?))
}

pub fn create_storage(path: &str, size: usize) -> OQLResult<Storage> {
    #[cfg(test)]
    let path = &unit_test_path(path);
    Ok(Arc::new(RustStore::new(path, size)?))
}

/// Where a unit test's database goes: a directory of this test process's
/// own. Unit tests name their databases with fixed relative paths; opened
/// where they stand, a file left by an earlier run, possibly in an older
/// format, is read back as if it were this run's.
#[cfg(test)]
fn unit_test_path(path: &str) -> String {
    static DIRECTORY: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    if std::path::Path::new(path).is_absolute() {
        return path.to_string();
    }
    let directory = DIRECTORY.get_or_init(|| tempfile::TempDir::new().expect("a temporary directory"));
    directory.path().join(path).to_string_lossy().into_owned()
}
