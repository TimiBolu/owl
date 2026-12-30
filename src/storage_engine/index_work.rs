//! Changing indexes beside the rows.
//!
//! About half of what applying a commit takes is moving its rows in the
//! indexes, and no index needs anything of another or of the rows. So while
//! the thread that applies a group of commits puts their rows in place, it
//! leaves the index work, index by index and in the order of the commits,
//! for helper threads to do at the same time. It holds the state for
//! writing until all of it is done, so no reader sees an index and the rows
//! apart. What no helper has begun by then it does itself: a machine with
//! no thread to spare loses next to nothing.

use super::commit_trace::{self, Part};
use super::{BTreeIndex, ObjRef};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// Groups that write fewer rows than this are not worth waking a helper.
const LEAST_ROWS: usize = 4;
const MOST_HELPERS: usize = 2;

enum Move {
    Remove(Vec<u8>, ObjRef),
    Insert(Vec<u8>, ObjRef, bool),
}

/// What is to be done to one index, by whichever thread claims it.
struct Lane {
    index: Arc<BTreeIndex>,
    moves: Mutex<Vec<Move>>,
    /// Nothing more will be put in `moves`.
    closed: AtomicBool,
    claimed: AtomicBool,
    outcome: Mutex<Result<(), String>>,
    /// Set last, by the thread that claimed it, however its work ended.
    done: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Lane {
    fn new(index: Arc<BTreeIndex>) -> Self {
        Self {
            index,
            moves: Mutex::default(),
            closed: AtomicBool::new(false),
            claimed: AtomicBool::new(false),
            outcome: Mutex::new(Ok(())),
            done: AtomicBool::new(false),
        }
    }

    /// Do the lane's work to its end, unless another thread has begun it.
    fn run_if_unclaimed(&self) {
        if self.claimed.swap(true, Ordering::AcqRel) {
            return;
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| self.run()))
            .unwrap_or_else(|_| Err("a change to an index panicked".to_string()));
        *lock(&self.outcome) = outcome;
        self.done.store(true, Ordering::Release);
    }

    fn run(&self) -> Result<(), String> {
        let mut pause = Pause::default();
        loop {
            // Asked before the moves are taken: any put in before the lane
            // closed are then among them.
            let closed = self.closed.load(Ordering::Acquire);
            let moves = std::mem::take(&mut *lock(&self.moves));
            if moves.is_empty() {
                if closed {
                    return Ok(());
                }
                pause.wait();
                continue;
            }
            pause = Pause::default();
            for step in moves {
                match step {
                    Move::Remove(key, row) => {
                        self.index.delete_key(&key, row)?;
                    }
                    Move::Insert(key, row, unique) => self.index.insert_key(key, row, unique)?,
                }
            }
        }
    }
}

/// Waiting for a thread that is at work: a few microseconds awake, then out
/// of the way of others, then asleep a little at a time.
#[derive(Default)]
struct Pause(u32);

impl Pause {
    fn wait(&mut self) {
        self.0 = self.0.saturating_add(1);
        match self.0 {
            0..=200 => std::hint::spin_loop(),
            201..=2_000 => std::thread::yield_now(),
            _ => std::thread::sleep(Duration::from_micros(50)),
        }
    }
}

/// The helpers, shared by every store of the process.
struct Helpers {
    offered: Mutex<Vec<Arc<Lane>>>,
    some: Condvar,
    count: usize,
}

impl Helpers {
    /// Started when first asked for. There are none on a small machine, or
    /// where threads cannot be started.
    fn get() -> &'static Self {
        static HELPERS: OnceLock<&'static Helpers> = OnceLock::new();
        HELPERS.get_or_init(|| {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            Self::start((cores / 4).min(MOST_HELPERS))
        })
    }

    fn start(wanted: usize) -> &'static Self {
        // The threads need them for as long as the process runs. How many
        // there are is known before any thread looks.
        let helpers: &'static Self = Box::leak(Box::new(Self {
            offered: Mutex::default(),
            some: Condvar::new(),
            count: wanted,
        }));
        let started = (0..wanted)
            .filter(|_| {
                std::thread::Builder::new()
                    .name("owl-index".to_string())
                    .spawn(move || helpers.help())
                    .is_ok()
            })
            .count();
        if started > 0 || wanted == 0 {
            return helpers;
        }
        Box::leak(Box::new(Self { offered: Mutex::default(), some: Condvar::new(), count: 0 }))
    }

    fn help(&self) {
        loop {
            let lane = {
                let mut offered = lock(&self.offered);
                loop {
                    match offered.pop() {
                        Some(lane) => break lane,
                        None => {
                            offered = self
                                .some
                                .wait(offered)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                    }
                }
            };
            lane.run_if_unclaimed();
        }
    }

    fn offer(&self, lane: Arc<Lane>) {
        lock(&self.offered).push(lane);
        self.some.notify_one();
    }

    /// Take back what nobody began, which is not work any more.
    fn withdraw(&self, lanes: &[Arc<Lane>]) {
        lock(&self.offered).retain(|offered| !lanes.iter().any(|lane| Arc::ptr_eq(lane, offered)));
    }
}

/// The index work of the commits being applied: done at once, or left to
/// the helpers until [`IndexWork::finish`].
#[derive(Default)]
pub(super) struct IndexWork {
    helpers: Option<&'static Helpers>,
    lanes: Vec<Arc<Lane>>,
}

impl IndexWork {
    /// Every change is made as it comes.
    pub(super) fn inline() -> Self {
        Self::default()
    }

    /// The work of commits that write `rows` rows. Nothing else may read or
    /// change the indexes until it is finished.
    pub(super) fn of(rows: usize) -> Self {
        if rows < LEAST_ROWS {
            return Self::inline();
        }
        Self::with(Helpers::get())
    }

    fn with(helpers: &'static Helpers) -> Self {
        Self { helpers: (helpers.count > 0).then_some(helpers), lanes: Vec::new() }
    }

    /// Take `row` from under `old` in an index and put it under `new`.
    pub(super) fn change(
        &mut self,
        index: &Arc<BTreeIndex>,
        row: ObjRef,
        old: Option<Vec<u8>>,
        new: Option<Vec<u8>>,
        unique: bool,
    ) -> Result<(), String> {
        let Some(helpers) = self.helpers else {
            if let Some(key) = old {
                index.delete_key(&key, row)?;
            }
            if let Some(key) = new {
                index.insert_key(key, row, unique)?;
            }
            return Ok(());
        };
        // A collection has a few indexes, so they are looked through.
        let at = match self.lanes.iter().position(|lane| Arc::ptr_eq(&lane.index, index)) {
            Some(at) => at,
            None => {
                let lane = Arc::new(Lane::new(index.clone()));
                helpers.offer(lane.clone());
                self.lanes.push(lane);
                self.lanes.len() - 1
            }
        };
        let mut moves = lock(&self.lanes[at].moves);
        moves.extend(old.map(|key| Move::Remove(key, row)));
        moves.extend(new.map(|key| Move::Insert(key, row, unique)));
        Ok(())
    }

    /// Return once every change has been made, making those no helper has
    /// begun on.
    pub(super) fn finish(mut self) -> Result<(), String> {
        let waited = commit_trace::now();
        let lanes = self.close();
        for lane in &lanes {
            lane.run_if_unclaimed();
        }
        let mut outcome = Ok(());
        for lane in &lanes {
            let mut pause = Pause::default();
            while !lane.done.load(Ordering::Acquire) {
                pause.wait();
            }
            outcome = outcome.and(std::mem::replace(&mut *lock(&lane.outcome), Ok(())));
        }
        commit_trace::since(Part::ApplyHelpers, waited);
        outcome
    }

    fn close(&mut self) -> Vec<Arc<Lane>> {
        let lanes = std::mem::take(&mut self.lanes);
        for lane in &lanes {
            lane.closed.store(true, Ordering::Release);
        }
        if let (Some(helpers), false) = (self.helpers, lanes.is_empty()) {
            helpers.withdraw(&lanes);
        }
        lanes
    }
}

/// Applying failed part way: no helper is left waiting for more.
impl Drop for IndexWork {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Arc<BTreeIndex> {
        Arc::new(BTreeIndex::create(16, 0).unwrap())
    }

    fn row(number: u32) -> ObjRef {
        ObjRef::from_parts(1, number, 1)
    }

    /// Move rows about, and return what each index then holds under each key.
    fn moved(mut work: IndexWork) -> Vec<Vec<ObjRef>> {
        let indexes = [index(), index(), index()];
        let mut at = [[None; 3]; 50];
        for step in 0..5_000_u32 {
            let number = step * 7 % 50;
            for (place, index) in indexes.iter().enumerate() {
                let old = at[number as usize][place];
                let new = (step % 11 != 0).then_some((step * (place as u32 + 3) % 17) as u8);
                at[number as usize][place] = new;
                work.change(index, row(number), old.map(|key| vec![key]), new.map(|key| vec![key]), false).unwrap();
            }
        }
        work.finish().unwrap();
        indexes.iter().flat_map(|index| (0..17).map(|key| index.search_key(&[key]).unwrap())).collect()
    }

    #[test]
    fn helpers_leave_the_indexes_as_doing_it_inline_does() {
        let inline = moved(IndexWork::inline());
        assert!(inline.iter().any(|rows| rows.len() > 1));
        for helpers in [1, 2, 5] {
            let helpers = Helpers::start(helpers);
            for _ in 0..20 {
                assert_eq!(moved(IndexWork::with(helpers)), inline);
            }
        }
    }

    #[test]
    fn work_no_helper_takes_is_done_by_who_asked_for_it() {
        // Said to be there, and never started.
        let absent: &'static Helpers = Box::leak(Box::new(Helpers {
            offered: Mutex::default(),
            some: Condvar::new(),
            count: 1,
        }));
        assert_eq!(moved(IndexWork::with(absent)), moved(IndexWork::inline()));
        assert!(lock(&absent.offered).is_empty(), "work already done is still offered");
    }

    #[test]
    fn a_change_that_fails_is_told_and_leaves_the_helpers_working() {
        let helpers = Helpers::start(1);
        for _ in 0..3 {
            let index = index();
            index.insert_key(vec![1], row(1), true).unwrap();
            let mut work = IndexWork::with(helpers);
            work.change(&index, row(2), None, Some(vec![1]), true).unwrap();
            assert!(work.finish().is_err());
        }
        assert_eq!(moved(IndexWork::with(helpers)), moved(IndexWork::inline()));
    }

    #[test]
    fn work_that_is_dropped_lets_its_helper_go() {
        let helpers = Helpers::start(1);
        let mut work = IndexWork::with(helpers);
        work.change(&index(), row(1), None, Some(vec![1]), false).unwrap();
        let lane = work.lanes[0].clone();
        while !lane.claimed.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        drop(work);
        while !lane.done.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
    }
}
