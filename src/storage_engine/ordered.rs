//! What a commit is checked against before it is applied.
//!
//! Commits are ordered first and applied after. While a group of them is
//! being ordered each is checked, planned, given its sequence number and
//! logged, and readers carry on; only then is the state locked and the
//! group applied to it. So a commit cannot go by the state alone: it must
//! also see what the commits ahead of it, ordered but not applied, will
//! have done. [`ConflictLog`] holds that for transactions and [`Ordered`]
//! for the rows and unique keys.

use super::object_ref::{ByObjRef, ObjRefHasher};
use super::store::WriteOperation;
use super::ObjRef;
use crate::document::DocumentId;
use crate::error::{OQLError, OQLResult};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::{BuildHasher, BuildHasherDefault, RandomState};
use std::sync::OnceLock;

/// The documents one batch writes: a hash of each one's collection and id,
/// in the order of the batch. Two documents that share a hash only make a
/// transaction try again.
#[derive(Debug, Default)]
pub(super) struct WrittenKeys {
    /// A change to a schema or an index, which bears on every document.
    everything: bool,
    documents: Vec<u64>,
}

impl WrittenKeys {
    pub(super) fn of(operations: &[WriteOperation]) -> Self {
        let mut keys = Self::default();
        for operation in operations {
            match named(operation) {
                Some((schema, id)) => keys.documents.push(Self::hash(schema, id)),
                None => keys.everything = true,
            }
        }
        keys
    }

    fn hash(schema: &str, id: &str) -> u64 {
        static HASHER: OnceLock<RandomState> = OnceLock::new();
        HASHER.get_or_init(RandomState::new).hash_one((schema, id))
    }
}

/// The document an operation writes, or `None` for a schema or an index.
fn named(operation: &WriteOperation) -> Option<(&str, &str)> {
    match operation {
        WriteOperation::PutDocument(document) => Some((&document.schema, &document.id)),
        WriteOperation::DeleteDocument { schema, id } => Some((schema, id)),
        _ => None,
    }
}

/// Commits that an open transaction may conflict with.
///
/// A transaction conflicts when a batch committed after it began wrote a
/// document it also writes. Batches are remembered only while a transaction
/// that began before them is still open, or they are not yet applied, so
/// that with neither this holds nothing.
#[derive(Debug, Default)]
pub(super) struct ConflictLog {
    /// Open transactions and the commit each one began after.
    open: BTreeMap<u64, u64>,
    /// The last commit applied. A transaction begins after it: what it
    /// reads has this commit in it, and may lack any later one, though that
    /// one has been ordered already.
    applied: u64,
    /// The last commit noted.
    ordered: u64,
    /// The last commit that wrote each document, by hash.
    written: HashMap<u64, u64, BuildHasherDefault<ObjRefHasher>>,
    /// The last commit that changed a schema or an index.
    everything: u64,
    /// The batches `written` is made of, to forget them by.
    recent: VecDeque<(u64, Vec<u64>)>,
    /// Batches at or below this commit were forgotten to bound memory, so
    /// a transaction that began before it cannot be checked and is refused.
    forgotten_through: u64,
}

impl ConflictLog {
    /// Batches remembered for the sake of one long-open transaction.
    const MOST_BATCHES: usize = 65_536;

    fn refuse(message: String) -> OQLError {
        OQLError::TransactionConflict { message }
    }

    /// Whether transaction `id` may commit `operations`, which write
    /// `keys`.
    pub(super) fn check(&self, id: u64, keys: &WrittenKeys, operations: &[WriteOperation]) -> OQLResult<()> {
        let began_after = *self.open.get(&id).ok_or_else(|| OQLError::TransactionError {
            message: format!("transaction {id} is not open"),
        })?;
        if began_after < self.forgotten_through {
            return Err(Self::refuse(
                "the transaction was open for too long to be checked against later commits"
                    .to_string(),
            ));
        }
        let changed = |what: String| {
            Self::refuse(format!("{what} was changed by another commit after this transaction began"))
        };
        if self.everything > began_after || (keys.everything && self.ordered > began_after) {
            return Err(changed("a schema or an index".to_string()));
        }
        let later = |key: &u64| self.written.get(key).is_some_and(|lsn| *lsn > began_after);
        if let Some(at) = keys.documents.iter().position(later) {
            let (schema, id) = operations.iter().filter_map(named).nth(at).unwrap_or_default();
            return Err(changed(format!("'{schema}' document '{id}'")));
        }
        Ok(())
    }

    /// Note a batch that has its place in the order. It is kept at least
    /// until it is applied: a transaction that begins before then does not
    /// read it.
    pub(super) fn ordered(&mut self, lsn: u64, keys: WrittenKeys, transaction: Option<u64>) {
        if let Some(id) = transaction {
            self.open.remove(&id);
        }
        self.ordered = lsn;
        if keys.everything {
            self.everything = lsn;
        }
        for key in &keys.documents {
            self.written.insert(*key, lsn);
        }
        self.recent.push_back((lsn, keys.documents));
        if self.recent.len() > Self::MOST_BATCHES {
            self.forgotten_through = self.recent.front().map_or(0, |(lsn, _)| *lsn);
            self.forget_through(self.forgotten_through);
        }
    }

    /// Every batch up to `lsn` has been applied.
    pub(super) fn applied(&mut self, lsn: u64) {
        self.applied = lsn;
        self.forget_unneeded();
    }

    pub(super) fn begin(&mut self, id: u64) {
        self.open.insert(id, self.applied);
    }

    pub(super) fn close(&mut self, id: u64) {
        self.open.remove(&id);
        self.forget_unneeded();
    }

    /// How many batches are remembered.
    pub(super) fn len(&self) -> usize {
        self.recent.len()
    }

    fn forget_unneeded(&mut self) {
        let oldest = self.open.values().min().copied().unwrap_or(self.applied);
        self.forget_through(oldest.min(self.applied));
    }

    fn forget_through(&mut self, through: u64) {
        while self.recent.front().is_some_and(|(lsn, _)| *lsn <= through) {
            let Some((lsn, keys)) = self.recent.pop_front() else {
                break;
            };
            for key in keys {
                // A later batch that wrote it too still counts.
                if self.written.get(&key) == Some(&lsn) {
                    self.written.remove(&key);
                }
            }
        }
        if self.recent.is_empty() && self.written.capacity() > 4_096 {
            self.written.shrink_to(1_024);
        }
    }
}

/// A key of a unique index: the collection, the index's place among the
/// collection's, and the key itself.
pub(super) type UniqueKey = (u16, usize, Vec<u8>);

/// The unique keys of rows written but not yet in the indexes.
#[derive(Debug, Default)]
pub(super) struct UniqueKeys {
    /// Every key such a row now has: none once it is deleted. What the
    /// indexes say of these rows no longer holds.
    rows: ByObjRef<Vec<UniqueKey>>,
    holders: HashMap<UniqueKey, ObjRef>,
}

impl UniqueKeys {
    /// `row` now has `keys` and no others.
    pub(super) fn set(&mut self, row: ObjRef, keys: Vec<UniqueKey>) {
        for key in &keys {
            self.holders.insert(key.clone(), row);
        }
        for old in self.rows.insert(row, keys).unwrap_or_default() {
            if self.holders.get(&old) == Some(&row) && !self.rows[&row].contains(&old) {
                self.holders.remove(&old);
            }
        }
    }

    pub(super) fn holder(&self, key: &UniqueKey) -> Option<ObjRef> {
        self.holders.get(key).copied()
    }

    pub(super) fn rewrites(&self, row: ObjRef) -> bool {
        self.rows.contains_key(&row)
    }
}

/// What a planned commit changes that a commit after it must know of
/// before either is applied.
#[derive(Debug, Default)]
pub(super) struct Changes {
    /// Rows that came or went. One written again keeps its reference.
    pub(super) rows: Vec<(String, DocumentId, Option<ObjRef>)>,
    pub(super) next_object_ids: HashMap<u16, u32>,
    pub(super) unique: UniqueKeys,
}

/// What the commits ordered but not yet applied change, over the state.
/// They change only rows: one that changes a schema, an index or a
/// collection's fields is applied before another is ordered.
#[derive(Debug, Default)]
pub(super) struct Ordered {
    rows: HashMap<String, HashMap<DocumentId, Option<ObjRef>>>,
    next_object_ids: HashMap<u16, u32>,
    pub(super) unique: UniqueKeys,
}

impl Ordered {
    /// The row under an id, if a commit ordered here brought or removed it.
    pub(super) fn row(&self, schema: &str, id: &str) -> Option<Option<ObjRef>> {
        self.rows.get(schema)?.get(id).copied()
    }

    pub(super) fn next_object_id(&self, collection: u16) -> Option<u32> {
        self.next_object_ids.get(&collection).copied()
    }

    pub(super) fn add(&mut self, changes: Changes) {
        for (schema, id, row) in changes.rows {
            self.rows.entry(schema).or_default().insert(id, row);
        }
        self.next_object_ids.extend(changes.next_object_ids);
        for (row, keys) in changes.unique.rows {
            self.unique.set(row, keys);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writes(id: &str) -> Vec<WriteOperation> {
        vec![WriteOperation::DeleteDocument { schema: "orders".into(), id: id.into() }]
    }

    fn check(log: &ConflictLog, transaction: u64, id: &str) -> OQLResult<()> {
        let operations = writes(id);
        log.check(transaction, &WrittenKeys::of(&operations), &operations)
    }

    fn commit(log: &mut ConflictLog, lsn: u64, id: &str) {
        log.ordered(lsn, WrittenKeys::of(&writes(id)), None);
        log.applied(lsn);
    }

    #[test]
    fn a_transaction_conflicts_only_with_commits_made_after_it_began() {
        let mut log = ConflictLog::default();
        // With no transaction open a commit is not kept, only counted.
        commit(&mut log, 7, "a");
        assert_eq!((log.len(), log.written.len()), (0, 0));

        log.begin(1);
        assert!(check(&log, 1, "a").is_ok(), "commit 7 was made before it began");
        commit(&mut log, 8, "a");
        log.begin(2);
        let refused = check(&log, 1, "a").unwrap_err();
        assert!(refused.is_transaction_conflict());
        assert!(refused.to_string().contains("'orders' document 'a'"), "{refused}");
        assert!(check(&log, 1, "b").is_ok());
        assert!(check(&log, 2, "a").is_ok(), "commit 8 was made before it began");

        // What is kept goes when the transactions it was kept for close.
        log.close(1);
        assert_eq!((log.len(), log.written.len()), (0, 0));
        log.close(2);
        assert!(check(&log, 2, "a").is_err(), "a closed transaction is not open");
    }

    #[test]
    fn a_transaction_that_begins_before_a_commit_is_applied_conflicts_with_it() {
        let mut log = ConflictLog::default();
        log.ordered(1, WrittenKeys::of(&writes("a")), None);
        // It cannot have read commit 1, which readers do not see yet.
        log.begin(1);
        log.applied(1);
        assert!(check(&log, 1, "a").unwrap_err().is_transaction_conflict());
        log.begin(2);
        assert!(check(&log, 2, "a").is_ok());
    }

    #[test]
    fn a_document_written_twice_is_remembered_until_the_later_commit_is_forgotten() {
        let mut log = ConflictLog::default();
        log.begin(1);
        commit(&mut log, 1, "a");
        log.begin(2);
        commit(&mut log, 2, "a");
        log.close(1);
        assert_eq!(log.len(), 1);
        assert!(check(&log, 2, "a").is_err());
    }

    #[test]
    fn a_schema_change_conflicts_with_every_write_and_every_write_with_it() {
        let schema = vec![WriteOperation::DeleteSchema { name: "orders".into() }];
        let mut log = ConflictLog::default();
        log.begin(1);
        log.begin(2);
        assert!(log.check(1, &WrittenKeys::of(&schema), &schema).is_ok());
        commit(&mut log, 1, "a");
        assert!(log.check(1, &WrittenKeys::of(&schema), &schema).is_err());
        assert!(check(&log, 2, "b").is_ok());
        log.ordered(2, WrittenKeys::of(&schema), None);
        log.applied(2);
        assert!(check(&log, 2, "b").is_err());
    }

    #[test]
    fn a_transaction_open_past_what_is_remembered_is_refused() {
        let mut log = ConflictLog::default();
        log.begin(1);
        for lsn in 1..=ConflictLog::MOST_BATCHES as u64 + 1 {
            commit(&mut log, lsn, "a");
        }
        assert_eq!(log.len(), ConflictLog::MOST_BATCHES);
        assert!(check(&log, 1, "b").unwrap_err().is_transaction_conflict());
    }

    #[test]
    fn a_unique_key_belongs_to_the_row_last_given_it() {
        let (a, b) = (ObjRef::from_parts(1, 1, 1), ObjRef::from_parts(1, 2, 1));
        let key = |value: u8| (1, 0, vec![value]);
        let mut keys = UniqueKeys::default();
        keys.set(a, vec![key(1)]);
        keys.set(a, vec![key(1)]);
        assert_eq!(keys.holder(&key(1)), Some(a));
        keys.set(a, vec![key(2)]);
        assert_eq!(keys.holder(&key(1)), None);
        // In either order, as a batch that moves both rows is added.
        keys.set(b, vec![key(2)]);
        keys.set(a, vec![]);
        assert_eq!(keys.holder(&key(2)), Some(b));
        assert!(keys.rewrites(a));
    }
}
