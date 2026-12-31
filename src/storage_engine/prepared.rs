//! What can be made of a commit before it queues.
//!
//! Checking documents against their schema, encoding them and making their
//! unique keys needs the catalog and nothing of the rows. So the thread that
//! commits does it by a shared copy of the catalog, without the state,
//! while the documents are still in its own cache; the thread that orders
//! the group is left with what depends on the commits ahead. A copy that is
//! no longer the state's is told by its identity, and the commit is then
//! planned as if nothing had been prepared.

use super::ordered::UniqueKey;
use super::store::{document_index_key, WriteOperation};
use super::{CompiledSchema, ObjRef, RecordCodec};
use crate::document::Document;
use crate::schema::Schema;
use crate::storage::ScalarIndexDefinition;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Which catalog this is: every change to one gives it another, and no two
/// in the process are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CatalogId(u64);

impl Default for CatalogId {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// What writing to one collection goes by.
pub(super) struct CollectionCatalog {
    pub(super) id: u16,
    pub(super) schema: Option<Arc<Schema>>,
    /// What its records are encoded with now.
    pub(super) compiled: CompiledSchema,
    pub(super) indexes: Vec<ScalarIndexDefinition>,
}

pub(super) struct Catalog {
    pub(super) id: CatalogId,
    pub(super) schemas: HashMap<String, Arc<Schema>>,
    /// Every collection's indexes, as the state lists them.
    pub(super) indexes: HashMap<String, Vec<ScalarIndexDefinition>>,
    /// The stored functions, which are rows and yet part of what every
    /// statement means. `None` if they could not be read.
    pub(super) functions: Option<Vec<Document>>,
    /// The collections a document can be prepared for. One whose fields are
    /// still to be compiled is not among them.
    pub(super) collections: HashMap<String, CollectionCatalog>,
}

/// One document to be put, but for the reference it will have.
pub(super) struct PreparedPut {
    pub(super) record: Vec<u8>,
    pub(super) unique_keys: Vec<UniqueKey>,
}

pub(super) struct Prepared {
    pub(super) catalog: CatalogId,
    /// One for each document put, in the order of the operations.
    pub(super) puts: Vec<PreparedPut>,
    /// The same documents as their records give them back.
    pub(super) documents: Vec<Document>,
}

impl Prepared {
    /// `operations` made ready, or `None` for what has to be planned beside
    /// the state. What is wrong with a commit is left for the planning to
    /// find, so that it is told in the one way.
    pub(super) fn of(catalog: &Catalog, operations: &[WriteOperation]) -> Option<Self> {
        let mut puts = Vec::with_capacity(operations.len());
        let mut documents = Vec::with_capacity(operations.len());
        for operation in operations {
            let document = match operation {
                WriteOperation::PutDocument(document) => document,
                WriteOperation::DeleteDocument { .. } => continue,
                _ => return None,
            };
            let collection = catalog.collections.get(document.schema.as_str())?;
            match &collection.schema {
                Some(schema) => schema.validate_document(&document.fields).ok()?,
                // A field not seen before is compiled in first.
                None => {
                    let known = |name: &String| collection.compiled.fields.iter().any(|field| field.name == *name);
                    if !document.fields.keys().all(known) {
                        return None;
                    }
                }
            }
            let mut unique_keys = Vec::new();
            for (place, index) in collection.indexes.iter().enumerate() {
                let key = document_index_key(document, index).ok()?;
                if index.unique {
                    unique_keys.push((collection.id, place, key));
                }
            }
            let unplaced = ObjRef::from_parts(collection.id, 0, 0);
            let record = RecordCodec::encode(document, unplaced, &collection.compiled).ok()?;
            documents.push(RecordCodec::decode(&record, &collection.compiled).ok()?);
            puts.push(PreparedPut { record, unique_keys });
        }
        Some(Self { catalog: catalog.id, puts, documents })
    }
}
