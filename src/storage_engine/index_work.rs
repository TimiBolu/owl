//! Changing indexes beside the rows.
//!
//! About half of what applying a commit takes is moving its rows in the
//! indexes, the index of references among them, and no index needs anything
//! of another or of the rows. So while the thread that applies a group of
//! commits puts their rows in place, it leaves the index work, index by
//! index and in the order of the commits, for helper threads to do at the
//! same time. It holds the state for writing until all of it is done, so no
//! reader sees an index and the rows apart.
//!
//! The work is handed over some moves at a time. A helper does what there is
//! and turns to something else: one that waited for more would keep a core
//! from the clients. What is too little to hand over, or no helper has begun
//! by the end, the applying thread does itself.

use super::commit_trace::{self, Part};
use super::{BTreeIndex, ObjRef};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// Moves in one index that are worth waking a helper for.
const HANDED_OVER: usize = 64;
const MOST_HELPERS: usize = 2;

enum Move {
    Remove(Vec<u8>, ObjRef),
    Insert(Vec<u8>, ObjRef, bool),
    /// Whatever is under a key that begins with these bytes.
    Clear([u8; 8]),
}

impl Move {
    fn make(self, index: &BTreeIndex) -> Result<(), String> {
        match self {
            Self::Remove(key, row) => index.delete_key(&key, row).map(|_| ()),
            Self::Insert(key, row, unique) => index.insert_key(key, row, unique),
            Self::Clear(prefix) => index.delete_prefix(prefix),
        }
    }
}

/// What is to be done to one index, by one thread at a time.
struct Lane {
    index: Arc<BTreeIndex>,
    queue: Mutex<Queue>,
}

struct Queue {
    moves: Vec<Move>,
    /// A thread is making them, and will not stop while there are any.
    running: bool,
    /// The first failure. Nothing is done to the index after one.
    outcome: Result<(), String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Lane {
    fn new(index: Arc<BTreeIndex>) -> Self {
        Self {
            index,
            queue: Mutex::new(Queue { moves: Vec::new(), running: false, outcome: Ok(()) }),
        }
    }

    /// Add to the moves. Whether a thread has yet to be found for them.
    fn put(&self, moves: &mut Vec<Move>) -> bool {
        let mut queue = lock(&self.queue);
        queue.moves.append(moves);
        !queue.running
    }

    /// Make every move there is, unless another thread is at it.
    fn run(&self) {
        let mut queue = lock(&self.queue);
        if queue.running {
            return;
        }
        queue.running = true;
        while !queue.moves.is_empty() {
            let moves = std::mem::take(&mut queue.moves);
            if queue.outcome.is_err() {
                continue;
            }
            drop(queue);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                moves.into_iter().try_for_each(|step| step.make(&self.index))
            }))
            .unwrap_or_else(|_| Err("a change to an index panicked".to_string()));
            queue = lock(&self.queue);
            queue.outcome = outcome;
        }
        queue.running = false;
    }

    /// Return once no thread is at it, with how it went.
    fn finished(&self) -> Result<(), String> {
        let mut pause = Pause::default();
        loop {
            let mut queue = lock(&self.queue);
            if !queue.running {
                return std::mem::replace(&mut queue.outcome, Ok(()));
            }
            drop(queue);
            pause.wait();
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
            lane.run();
        }
    }

    fn offer(&self, lane: Arc<Lane>) {
        lock(&self.offered).push(lane);
        self.some.notify_one();
    }

    /// Take back what nobody began, which is not work any more.
    fn withdraw(&self, lanes: &[(Arc<Lane>, Vec<Move>)]) {
        lock(&self.offered).retain(|offered| !lanes.iter().any(|(lane, _)| Arc::ptr_eq(lane, offered)));
    }
}

/// The index work of the commits being applied: done at once, or left to
/// the helpers until [`IndexWork::finish`].
#[derive(Default)]
pub(super) struct IndexWork {
    helpers: Option<&'static Helpers>,
    /// Each index with work, and the moves not handed over yet.
    lanes: Vec<(Arc<Lane>, Vec<Move>)>,
}

impl IndexWork {
    /// Every change is made as it comes.
    pub(super) fn inline() -> Self {
        Self::default()
    }

    /// The work of commits that write `rows` rows. Nothing else may read or
    /// change the indexes until it is finished.
    pub(super) fn of(rows: usize) -> Self {
        if rows < HANDED_OVER {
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
        let removed = old.map(|key| Move::Remove(key, row));
        let added = new.map(|key| Move::Insert(key, row, unique));
        self.make(index, removed.into_iter().chain(added))
    }

    /// Take `row` from under each of the keys `old` in an index that is not
    /// unique, and put it under each of `new`.
    pub(super) fn refile(
        &mut self,
        index: &Arc<BTreeIndex>,
        row: ObjRef,
        old: impl Iterator<Item = Vec<u8>>,
        new: impl Iterator<Item = Vec<u8>>,
    ) -> Result<(), String> {
        let removed = old.map(|key| Move::Remove(key, row));
        self.make(index, removed.chain(new.map(|key| Move::Insert(key, row, false))))
    }

    /// Empty an index of every key that begins with `prefix`.
    pub(super) fn clear(&mut self, index: &Arc<BTreeIndex>, prefix: [u8; 8]) -> Result<(), String> {
        self.make(index, std::iter::once(Move::Clear(prefix)))
    }

    fn make(&mut self, index: &Arc<BTreeIndex>, steps: impl Iterator<Item = Move>) -> Result<(), String> {
        let mut steps = steps.peekable();
        if steps.peek().is_none() {
            return Ok(());
        }
        let Some(helpers) = self.helpers else {
            return steps.try_for_each(|step| step.make(index));
        };
        // A collection has a few indexes, so they are looked through.
        let at = match self.lanes.iter().position(|(lane, _)| Arc::ptr_eq(&lane.index, index)) {
            Some(at) => at,
            None => {
                self.lanes.push((Arc::new(Lane::new(index.clone())), Vec::new()));
                self.lanes.len() - 1
            }
        };
        let (lane, waiting) = &mut self.lanes[at];
        waiting.extend(steps);
        if waiting.len() >= HANDED_OVER && lane.put(waiting) {
            helpers.offer(lane.clone());
        }
        Ok(())
    }

    /// Return once every change has been made, making those no helper has
    /// begun on.
    pub(super) fn finish(mut self) -> Result<(), String> {
        let waited = commit_trace::now();
        for (lane, waiting) in &mut self.lanes {
            lane.put(waiting);
        }
        for (lane, _) in &self.lanes {
            lane.run();
        }
        let mut outcome = Ok(());
        for (lane, _) in &self.lanes {
            outcome = outcome.and(lane.finished());
        }
        commit_trace::since(Part::ApplyHelpers, waited);
        outcome
    }
}

/// What was offered is done by now, or applying failed part way.
impl Drop for IndexWork {
    fn drop(&mut self) {
        if let (Some(helpers), false) = (self.helpers, self.lanes.is_empty()) {
            helpers.withdraw(&self.lanes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound;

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

    /// Refer rows to others under several keys each, now and then clearing
    /// all that is under one, and return every entry left.
    fn referred(mut work: IndexWork) -> Vec<(Vec<u8>, ObjRef)> {
        let index = index();
        let key = |target: u32, field: u8| {
            let mut key = row(target).packed().to_be_bytes().to_vec();
            key.push(field);
            key
        };
        let mut held = vec![Vec::new(); 40];
        for step in 0..4_000_u32 {
            let number = step * 7 % 40;
            let new = vec![key(step % 13, 0), key(step % 9, 1)];
            let old = std::mem::replace(&mut held[number as usize], new.clone());
            work.refile(&index, row(number), old.into_iter(), new.into_iter()).unwrap();
            if step % 17 == 0 {
                work.clear(&index, row(step % 13).packed().to_be_bytes()).unwrap();
            }
        }
        work.finish().unwrap();
        index.range_entry_page(Bound::Unbounded, Bound::Unbounded, None, None, false).unwrap().0
    }

    #[test]
    fn helpers_refile_and_clear_in_the_order_asked() {
        let inline = referred(IndexWork::inline());
        assert!(inline.len() > 20);
        let helpers = Helpers::start(2);
        for _ in 0..20 {
            assert_eq!(referred(IndexWork::with(helpers)), inline);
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
    fn work_that_is_dropped_leaves_the_helpers_working() {
        let helpers = Helpers::start(1);
        for number in 0..50 {
            let mut work = IndexWork::with(helpers);
            let indexes = [index(), index()];
            for step in 0..HANDED_OVER as u32 + number {
                work.change(&indexes[0], row(step), None, Some(vec![1]), false).unwrap();
                work.change(&indexes[1], row(step), None, Some(vec![2]), false).unwrap();
            }
        }
        assert_eq!(moved(IndexWork::with(helpers)), moved(IndexWork::inline()));
        assert!(lock(&helpers.offered).is_empty());
    }

    #[test]
    fn a_little_work_wakes_nobody() {
        let helpers = Helpers::start(0);
        let mut work = IndexWork { helpers: Some(helpers), lanes: Vec::new() };
        let index = index();
        for step in 1..HANDED_OVER as u32 {
            work.change(&index, row(step), None, Some(vec![1]), false).unwrap();
        }
        assert!(lock(&helpers.offered).is_empty());
        work.finish().unwrap();
        assert_eq!(index.search_key(&[1]).unwrap().len(), HANDED_OVER - 1);
    }
}
