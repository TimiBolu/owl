//! A checkpoint that lands while a piece of log is being shipped.
//!
//! The sync that acknowledges a commit ships the log after it lets go of
//! the log. A checkpoint seals that log and starts another. If it does
//! not wait for the ship under way, the two ship the same frames, and
//! the ship that finishes last leaves the store believing it has shipped
//! up to a place in a file that is no longer the log. Commits after that
//! would be acknowledged without being shipped.

use owl_db::document::Fields;
use owl_db::simulation::SimulatedFileSystem;
use owl_db::storage_engine::{AutoCheckpointPolicy, RustStore, WalSink, WriteOperation};
use owl_db::{Document, OQLResult, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// Keeps what it is given, and can be told to hold one ship up.
#[derive(Default)]
struct Slow {
    /// The ship with this number waits at the gate. Zero holds none.
    hold: AtomicUsize,
    ships: AtomicUsize,
    under_way: AtomicUsize,
    overlapped: AtomicBool,
    gate: Mutex<Gate>,
    moved: Condvar,
    shipped: Mutex<Vec<(u64, u64)>>,
}

#[derive(Default)]
struct Gate {
    waiting: bool,
    open: bool,
}

impl WalSink for Slow {
    fn ship_wal(&self, first_lsn: u64, last_lsn: u64, _bytes: &[u8]) -> OQLResult<()> {
        if self.under_way.fetch_add(1, Ordering::AcqRel) > 0 {
            self.overlapped.store(true, Ordering::Release);
        }
        let number = self.ships.fetch_add(1, Ordering::AcqRel) + 1;
        if number == self.hold.load(Ordering::Acquire) {
            let mut gate = self.gate.lock().unwrap();
            gate.waiting = true;
            self.moved.notify_all();
            while !gate.open {
                gate = self.moved.wait(gate).unwrap();
            }
        }
        self.shipped.lock().unwrap().push((first_lsn, last_lsn));
        self.under_way.fetch_sub(1, Ordering::AcqRel);
        Ok(())
    }
}

fn note(id: &str) -> WriteOperation {
    WriteOperation::PutDocument(Document::with_id(
        id.to_string(),
        "notes".to_string(),
        Fields::from_iter([("n".to_string(), Value::Integer(1))]),
    ))
}

#[test]
fn a_checkpoint_waits_for_the_piece_of_log_being_shipped() {
    let filesystem = Arc::new(SimulatedFileSystem::new(7));
    let store = Arc::new(RustStore::new_with_fs(Path::new("db"), 1 << 30, filesystem).unwrap());
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    let sink = Arc::new(Slow::default());
    store.replicate_wal(sink.clone()).unwrap();
    store.write_batch(vec![note("a")]).unwrap();

    // The next ship is held up, with its commit waiting on it.
    sink.hold.store(sink.ships.load(Ordering::Acquire) + 1, Ordering::Release);
    let committing = {
        let store = store.clone();
        thread::spawn(move || store.write_batch(vec![note("b")]).unwrap())
    };
    {
        let mut gate = sink.gate.lock().unwrap();
        while !gate.waiting {
            gate = sink.moved.wait(gate).unwrap();
        }
    }

    // A checkpoint arrives meanwhile, and is given time to do harm.
    let checkpointing = {
        let store = store.clone();
        thread::spawn(move || store.checkpoint().map(|_| ()))
    };
    thread::sleep(Duration::from_millis(200));
    sink.gate.lock().unwrap().open = true;
    sink.moved.notify_all();
    committing.join().unwrap();
    checkpointing.join().unwrap().unwrap();

    // What is committed after the checkpoint is shipped like the rest.
    let last = store.write_batch(vec![note("c")]).unwrap();

    assert!(!sink.overlapped.load(Ordering::Acquire), "two pieces of log were shipped at once");
    let shipped = sink.shipped.lock().unwrap().clone();
    for pair in shipped.windows(2) {
        assert_eq!(pair[1].0, pair[0].1 + 1, "the pieces do not follow one another: {shipped:?}");
    }
    assert_eq!(shipped.last().map(|piece| piece.1), Some(last), "the last commit was not shipped: {shipped:?}");
}
