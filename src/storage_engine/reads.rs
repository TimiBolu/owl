//! What a read was made from, as far as it matters to whether its answer
//! may be given before everything committed is on disk.
//!
//! A commit is applied to memory before it is synced. An answer made from
//! it must wait for the sync; an answer made from rows no unsynced commit
//! touched need not. See docs/READS_AHEAD_OF_SYNC_DESIGN.md.
//!
//! While a statement's reads are tracked, the store keeps on the statement's
//! thread the last commit its answer depends on. It starts at none. A read
//! the store cannot account for row by row raises it to the last commit
//! made, which is the safe answer, so a way of reading that nobody has
//! looked at waits as if nothing were tracked. Only lookups by id and
//! references followed to a row are accounted for.
//!
//! A statement runs on one thread, so what is kept there is all it read.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};

use crate::document::DocumentId;
use crate::storage_engine::object_ref::ObjRef;

thread_local! {
    /// The last commit the tracked reads depend on, or `None` when nothing
    /// is tracked.
    static NEEDS: Cell<Option<u64>> = const { Cell::new(None) };
    /// Set while a read that accounts for itself runs what would otherwise
    /// count as reads of everything.
    static PAUSED: Cell<bool> = const { Cell::new(false) };
}

/// The last commit that what a statement read depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReadFloor(pub(crate) u64);

/// Run `work`, tracking what it reads.
pub(crate) fn track<T>(work: impl FnOnce() -> T) -> (T, ReadFloor) {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            NEEDS.set(self.0);
        }
    }
    let outer = Restore(NEEDS.replace(Some(0)));
    let result = work();
    let needs = NEEDS.get().unwrap_or(0);
    drop(outer);
    // Reads inside another tracked piece of work are its reads too.
    note(needs);
    (result, ReadFloor(needs))
}

/// The answer depends on commit `lsn`.
pub(crate) fn note(lsn: u64) {
    if PAUSED.get() {
        return;
    }
    if let Some(needs) = NEEDS.get() {
        NEEDS.set(Some(needs.max(lsn)));
    }
}

/// Whether reads on this thread are being tracked and counted.
pub(crate) fn counting() -> bool {
    NEEDS.get().is_some() && !PAUSED.get()
}

/// Run `work` without counting what it reads. The caller accounts for it.
pub(crate) fn uncounted<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PAUSED.set(self.0);
        }
    }
    let _restore = Restore(PAUSED.replace(true));
    work()
}

/// What commits not yet on disk wrote. An entry is added in the same hold of
/// the state lock that applies the write, so no reader can see a write
/// before its entry. One is dropped only once its commit is on disk.
#[derive(Default)]
pub(crate) struct Unsynced {
    /// The last commit that changed anything but rows: a schema or an index.
    pub(crate) catalog: u64,
    refs: HashMap<ObjRef, u64>,
    ids: HashMap<String, HashMap<DocumentId, u64>>,
    /// The writes in commit order, to drop them by.
    order: VecDeque<(u64, ObjRef, String, DocumentId)>,
}

impl Unsynced {
    pub(crate) fn wrote(&mut self, lsn: u64, row: ObjRef, schema: &str, id: &DocumentId) {
        // A stored function is part of what every statement means.
        if schema == crate::functions::STORED_FUNCTIONS {
            self.catalog = lsn;
        }
        self.refs.insert(row, lsn);
        match self.ids.get_mut(schema) {
            Some(ids) => {
                ids.insert(id.clone(), lsn);
            }
            None => {
                self.ids.insert(schema.to_string(), HashMap::from([(id.clone(), lsn)]));
            }
        }
        self.order.push_back((lsn, row, schema.to_string(), id.clone()));
    }

    /// Drop what commits up to `synced` wrote.
    pub(crate) fn forget_through(&mut self, synced: u64) {
        while self.order.front().is_some_and(|(lsn, ..)| *lsn <= synced) {
            let Some((lsn, row, schema, id)) = self.order.pop_front() else {
                break;
            };
            if self.refs.get(&row) == Some(&lsn) {
                self.refs.remove(&row);
            }
            if let Some(ids) = self.ids.get_mut(&schema) {
                if ids.get(&id) == Some(&lsn) {
                    ids.remove(&id);
                }
            }
        }
    }

    pub(crate) fn of_row(&self, row: ObjRef) -> u64 {
        self.refs.get(&row).copied().unwrap_or(0)
    }

    pub(crate) fn of_id(&self, schema: &str, id: &DocumentId) -> u64 {
        self.ids.get(schema).and_then(|ids| ids.get(id)).copied().unwrap_or(0)
    }
}
