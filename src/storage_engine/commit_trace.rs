//! Where a commit's time goes.
//!
//! Nothing is timed unless `OWL_COMMIT_TRACE` names a file when the process
//! starts. Then every part of a commit adds its time to a running total, and
//! after every hundredth flush the totals are appended to that file as one
//! line of `name=value`: the time of day in milliseconds, counts, and
//! nanoseconds. Two lines taken apart give what happened between them;
//! `tools/commit_trace/report.py` does the arithmetic.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use web_time::Instant;

/// What is counted, in the order a line gives it.
#[derive(Clone, Copy)]
pub(crate) enum Part {
    /// Commits that succeeded.
    Commits,
    /// Commits that waited for another thread to apply them.
    Followers,
    /// Groups of commits applied under one hold of the locks.
    Groups,
    /// Flushes of the log.
    Flushes,
    /// A commit from start to finish, as its own thread saw it.
    Commit,
    /// Opening a transaction, which takes the state lock for writing.
    Begin,
    /// Closing a transaction, which takes the state lock for writing.
    Close,
    /// A group's leader waiting for the commit lock.
    LockWait,
    /// The leader waiting for the log and the state.
    StateWait,
    /// The state held for writing by a group.
    Hold,
    /// For each commit in a group, in turn: the keys it writes and the check
    /// against other transactions; planning its changes; validating them;
    /// encoding the log frame; writing the group's frames; applying it to memory, once the
    /// whole group is ordered; recording it for later conflict checks.
    Keys,
    Plan,
    Validate,
    Encode,
    Append,
    Apply,
    Record,
    /// The leader from the end of its group to the end of the flush that
    /// covers it, another thread's flush included.
    SyncWait,
    /// The flush itself, and shipping the log where that is set up.
    Flush,
    /// Handing each commit in a group its result.
    Notify,
    /// From a follower's result being handed over to the follower running.
    Wake,
    /// What a commit does after it has its result.
    After,
    /// Inside the hold: dropping what commits now on disk wrote.
    Forget,
    /// Inside the hold: letting the state go, which wakes who waits for it.
    Unlock,
    /// Inside apply: reading the record's header and the row as it was.
    ApplyBefore,
    /// Inside apply: the row's keys in its collection's indexes.
    ApplyIndexes,
    /// Inside apply: what the row refers to.
    ApplyReferences,
    /// Inside apply: putting the row and its record where reads find them.
    ApplyRow,
    /// Inside apply: letting rows go to keep to the memory budget.
    ApplyBudget,
    /// Times the state was taken to read, and the time spent waiting for it.
    StateReads,
    StateReadWait,
    /// Ordering a group: from the state being taken to read to its being
    /// let go, with every commit of the group planned and logged.
    Order,
    /// Inside apply: once the rows are done, finishing the index work, or
    /// waiting for the helpers that are.
    ApplyHelpers,
    /// Making a commit ready on its own thread, before it queues.
    Prepare,
}

const NAMES: [&str; 34] = [
    "commits", "followers", "groups", "flushes", "commit", "begin", "close",
    "lock_wait", "state_wait", "hold", "keys", "plan", "validate", "encode", "append", "apply",
    "record", "sync_wait", "flush", "notify", "wake", "after", "forget", "unlock", "apply_before",
    "apply_indexes", "apply_references", "apply_row", "apply_budget", "state_reads",
    "state_read_wait", "order", "apply_helpers", "prepare",
];

static TOTALS: [AtomicU64; NAMES.len()] = [const { AtomicU64::new(0) }; NAMES.len()];

fn file() -> Option<&'static PathBuf> {
    static FILE: OnceLock<Option<PathBuf>> = OnceLock::new();
    FILE.get_or_init(|| std::env::var_os("OWL_COMMIT_TRACE").map(PathBuf::from)).as_ref()
}

/// The time now, when commits are being timed.
pub(crate) fn now() -> Option<Instant> {
    file().map(|_| Instant::now())
}

pub(crate) fn count(part: Part, by: u64) {
    if file().is_some() {
        TOTALS[part as usize].fetch_add(by, Relaxed);
    }
}

/// Add the time since `began` to `part`.
pub(crate) fn since(part: Part, began: Option<Instant>) {
    if let Some(began) = began {
        TOTALS[part as usize].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// A clock that gives each stretch of time to a part.
pub(crate) struct Timer(Option<Instant>);

pub(crate) fn start() -> Timer {
    Timer(now())
}

impl Timer {
    /// Give the time since the start, or since the last lap, to `part`.
    pub(crate) fn lap(&mut self, part: Part) {
        if let Some(began) = self.0 {
            let now = Instant::now();
            TOTALS[part as usize].fetch_add(now.duration_since(began).as_nanos() as u64, Relaxed);
            self.0 = Some(now);
        }
    }
}

/// Count a flush, and write the totals down after every hundredth.
pub(crate) fn flushed() {
    let Some(path) = file() else {
        return;
    };
    if TOTALS[Part::Flushes as usize].fetch_add(1, Relaxed) % 100 != 99 {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let mut line = format!("ms={now}");
    for (name, total) in NAMES.iter().zip(&TOTALS) {
        line.push_str(&format!(" {name}={}", total.load(Relaxed)));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
