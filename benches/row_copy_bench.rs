//! Whether readers can go without the state lock, tried on the rows held in
//! memory: `cargo bench --bench row_copy_bench`.
//!
//! The first part is what a write costs the rows' own structures: as the
//! engine keeps them now, changed in place, against one tree copied where it
//! changes, whose root is handed to readers after every group of commits.
//!
//! The second part is what readers gain. Clients on sockets send reads and
//! writes to a thread each, commits are applied in groups and flushed, and
//! the rows are read either under one lock or from the root last handed
//! over. What the engine does besides is stood in for by busy time, set from
//! the commit trace: the run is a model of the server, not the server.

use owl_db::document::{Document, Fields, Value};
use owl_db::storage_engine::ObjRef;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::hint::black_box;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// As the engine hashes a row's reference.
#[derive(Default)]
struct RefHasher(u64);

impl Hasher for RefHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|byte| self.write_u64(u64::from(*byte)));
    }
    fn write_u64(&mut self, value: u64) {
        let mixed = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

type ByRef<T> = HashMap<ObjRef, T, BuildHasherDefault<RefHasher>>;

fn row_ref(row: usize) -> ObjRef {
    ObjRef::from_parts(4, row as u32 + 1, 1)
}

fn document(row: usize, version: u64) -> Arc<Document> {
    let mut fields = Fields::default();
    fields.insert("status".to_string(), Value::String("paid".to_string().into()));
    fields.insert("customer".to_string(), Value::String(format!("c{:05}", row % 20_000).into()));
    fields.insert("total".to_string(), Value::Integer(version as i64));
    Arc::new(Document::with_id(format!("o{row:07}"), "Order".to_string(), fields))
}

fn record(row: usize) -> Arc<[u8]> {
    vec![row as u8; 160].into()
}

/// The rows, whichever way they are held.
trait Rows: Send + Sync + 'static {
    fn put(&mut self, row: ObjRef, document: Arc<Document>, record: Arc<[u8]>);
    fn get(&self, row: ObjRef) -> Option<&Arc<Document>>;
}

const SHARDS: usize = 256;

/// The structures a write of a row changes now, besides the indexes.
struct InPlace {
    documents: ByRef<Arc<Document>>,
    versions: ByRef<u32>,
    located: ByRef<u64>,
    deleted: HashSet<ObjRef>,
    records: Vec<Arc<BTreeMap<ObjRef, Arc<[u8]>>>>,
    ids: BTreeMap<String, ObjRef>,
    changed: BTreeMap<String, Option<ObjRef>>,
}

impl InPlace {
    fn new() -> Self {
        Self {
            documents: Default::default(),
            versions: Default::default(),
            located: Default::default(),
            deleted: HashSet::new(),
            records: (0..SHARDS).map(|_| Default::default()).collect(),
            ids: BTreeMap::new(),
            changed: BTreeMap::new(),
        }
    }
}

impl Rows for InPlace {
    fn put(&mut self, row: ObjRef, document: Arc<Document>, record: Arc<[u8]>) {
        self.ids.insert(document.id.clone(), row);
        self.changed.insert(document.id.clone(), Some(row));
        self.documents.insert(row, document);
        self.located.insert(row, 0);
        self.versions.insert(row, 1);
        self.deleted.remove(&row);
        let shard = row.object_id() as usize % SHARDS;
        Arc::make_mut(&mut self.records[shard]).insert(row, record);
    }

    fn get(&self, row: ObjRef) -> Option<&Arc<Document>> {
        self.documents.get(&row)
    }
}

/// All that is kept of a row, in one place.
struct Held {
    document: Arc<Document>,
    #[allow(dead_code)]
    record: Arc<[u8]>,
    #[allow(dead_code)]
    version: u32,
}

/// A tree over the rows' numbers, `1 << BITS` to a node, copied where it is
/// changed. A node nothing else holds is changed in place, so a group of
/// commits copies a node once.
#[derive(Clone)]
enum Node {
    Leaf(Vec<Option<Arc<Held>>>),
    Inner(Vec<Option<Arc<Node>>>),
}

#[derive(Clone)]
struct Copied<const BITS: u32> {
    root: Arc<Node>,
    /// How many levels stand above the leaves.
    height: u32,
    /// The rows by id, copied the same way: a write of a row that is there
    /// already does not change them.
    ids: Arc<BTreeMap<String, ObjRef>>,
}

impl<const BITS: u32> Copied<BITS> {
    const WIDTH: usize = 1 << BITS;

    fn new() -> Self {
        Self { root: Arc::new(Node::Leaf(vec![None; Self::WIDTH])), height: 0, ids: Default::default() }
    }
}

impl<const BITS: u32> Rows for Copied<BITS> {
    fn put(&mut self, row: ObjRef, document: Arc<Document>, record: Arc<[u8]>) {
        // The id is looked for, as the engine would, and only a new row is
        // added: the loads below are the only writes that add one.
        if !self.ids.contains_key(&document.id) {
            Arc::make_mut(&mut self.ids).insert(document.id.clone(), row);
        }
        let at = row.object_id() as usize;
        while at >> (BITS * (self.height + 1)) != 0 {
            let mut children = vec![None; Self::WIDTH];
            children[0] = Some(self.root.clone());
            self.root = Arc::new(Node::Inner(children));
            self.height += 1;
        }
        let mut node = &mut self.root;
        let mut level = self.height;
        loop {
            let slot = (at >> (BITS * level)) & (Self::WIDTH - 1);
            match Arc::make_mut(node) {
                Node::Leaf(rows) => {
                    rows[slot] = Some(Arc::new(Held { document, record, version: 1 }));
                    return;
                }
                Node::Inner(children) => {
                    level -= 1;
                    node = children[slot].get_or_insert_with(|| {
                        Arc::new(if level == 0 {
                            Node::Leaf(vec![None; 1 << BITS])
                        } else {
                            Node::Inner(vec![None; 1 << BITS])
                        })
                    });
                }
            }
        }
    }

    fn get(&self, row: ObjRef) -> Option<&Arc<Document>> {
        let at = row.object_id() as usize;
        if at >> (BITS * (self.height + 1)) != 0 {
            return None;
        }
        let mut node = &self.root;
        let mut level = self.height;
        loop {
            let slot = (at >> (BITS * level)) & (Self::WIDTH - 1);
            match &**node {
                Node::Leaf(rows) => return rows[slot].as_ref().map(|held| &held.document),
                Node::Inner(children) => {
                    node = children[slot].as_ref()?;
                    level -= 1;
                }
            }
        }
    }
}

const WRITES: usize = 200_000;

/// Nanoseconds a write and a read, with `hand_over` called after every
/// `group` writes. The new rows are made beforehand.
fn cost<R: Rows, Kept>(mut rows: R, count: usize, group: usize, hand_over: impl Fn(&R) -> Kept) -> (f64, f64) {
    for row in 0..count {
        rows.put(row_ref(row), document(row, 0), record(row));
    }
    let mut random = Random(0xD1B5_4A32_D192_ED03);
    let written: Vec<_> = (0..WRITES)
        .map(|_| {
            let row = random.below(count);
            (row, document(row, 1), record(row))
        })
        .collect();
    let mut kept = Some(hand_over(&rows));
    let began = Instant::now();
    for (at, (row, document, record)) in written.into_iter().enumerate() {
        rows.put(row_ref(row), document, record);
        if at % group == group - 1 {
            kept = Some(hand_over(&rows));
        }
    }
    let write = began.elapsed().as_nanos() as f64 / WRITES as f64;
    black_box(kept);
    let read: Vec<_> = (0..WRITES * 5).map(|_| row_ref(random.below(count))).collect();
    let began = Instant::now();
    let mut found = 0;
    for row in &read {
        found += rows.get(*row).map_or(0, |document| document.id.len());
    }
    assert_eq!(found, read.len() * 8);
    (write, began.elapsed().as_nanos() as f64 / read.len() as f64)
}

/// Stay busy, as the engine is over work not modelled here.
fn busy(micros: f64) {
    let until = Instant::now() + Duration::from_nanos((micros * 1_000.0) as u64);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

/// How readers come by the rows.
trait Shared: Send + Sync + 'static {
    type Reader: Default + Send;
    fn read<T>(&self, reader: &mut Self::Reader, work: impl FnOnce(&dyn Fn(ObjRef) -> usize) -> T) -> T;
    /// Apply a group, each commit busy for `each` µs besides its row.
    fn write(&self, group: &[usize], each: f64);
}

struct Locked(RwLock<InPlace>);

impl Shared for Locked {
    type Reader = ();
    fn read<T>(&self, _: &mut (), work: impl FnOnce(&dyn Fn(ObjRef) -> usize) -> T) -> T {
        let rows = self.0.read().unwrap();
        work(&|row| rows.get(row).map_or(0, |document| document.fields.len()))
    }
    fn write(&self, group: &[usize], each: f64) {
        let mut rows = self.0.write().unwrap();
        for row in group {
            busy(each);
            rows.put(row_ref(*row), document(*row, 1), record(*row));
        }
    }
}

type Tree = Copied<4>;

/// The writer's own tree and the root last handed over. A reader keeps the
/// root it had until it sees another was handed over.
struct HandedOver {
    writer: Mutex<Tree>,
    latest: Mutex<Arc<Tree>>,
    stamp: AtomicU64,
}

impl Shared for HandedOver {
    type Reader = Option<(u64, Arc<Tree>)>;
    fn read<T>(&self, reader: &mut Self::Reader, work: impl FnOnce(&dyn Fn(ObjRef) -> usize) -> T) -> T {
        let stamp = self.stamp.load(Acquire);
        if reader.as_ref().is_none_or(|(held, _)| *held != stamp) {
            let latest = self.latest.lock().unwrap().clone();
            *reader = Some((stamp, latest));
        }
        let rows = &reader.as_ref().unwrap().1;
        work(&|row| rows.get(row).map_or(0, |document| document.fields.len()))
    }
    fn write(&self, group: &[usize], each: f64) {
        let mut rows = self.writer.lock().unwrap();
        for row in group {
            busy(each);
            rows.put(row_ref(*row), document(*row, 1), record(*row));
        }
        let latest = Arc::new(rows.clone());
        let before = std::mem::replace(&mut *self.latest.lock().unwrap(), latest);
        self.stamp.fetch_add(1, Release);
        drop(before);
    }
}

/// The server's work, in µs, as the commit trace and the read-only runs
/// give it.
#[derive(Clone, Copy)]
struct Work {
    /// Times a request takes the state to read.
    takes: usize,
    /// Held to read, each time.
    under: f64,
    /// Of a request, away from the state.
    away: f64,
    /// Of a commit, on the state, besides its row.
    commit: f64,
    /// A flush of the log.
    flush: u64,
}

struct Seen {
    requests: f64,
    /// µs a request waits to come by the rows.
    waiting: f64,
    /// µs from a write being sent to its answer.
    write: f64,
}

fn served<S: Shared>(shared: S, rows: usize, clients: usize, writes_in_ten: usize, work: Work) -> Seen {
    let shared = Arc::new(shared);
    let stop = Arc::new(AtomicBool::new(false));
    let counting = Arc::new(AtomicBool::new(false));
    let (done, waited, wrote, writing) =
        (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (commit, commits) = channel::<(usize, Sender<()>)>();
    let (flush, flushes) = channel::<Vec<(usize, Sender<()>)>>();
    let applying = shared.clone();
    let mut threads = vec![
        std::thread::spawn(move || {
            while let Ok(first) = commits.recv() {
                let group: Vec<_> = std::iter::once(first).chain(commits.try_iter()).collect();
                applying.write(&group.iter().map(|(row, _)| *row).collect::<Vec<_>>(), work.commit);
                if flush.send(group).is_err() {
                    return;
                }
            }
        }),
        std::thread::spawn(move || {
            while let Ok(first) = flushes.recv() {
                let groups: Vec<_> = std::iter::once(first).chain(flushes.try_iter()).collect();
                std::thread::sleep(Duration::from_micros(work.flush));
                for (_, answer) in groups.into_iter().flatten() {
                    let _ = answer.send(());
                }
            }
        }),
    ];
    for client in 0..clients {
        let (mut near, mut far) = UnixStream::pair().unwrap();
        let (shared, commit, count, waited) = (shared.clone(), commit.clone(), counting.clone(), waited.clone());
        threads.push(std::thread::spawn(move || {
            let mut random = Random(0x9E37_79B9 + client as u64 * 7_919);
            let mut reader = S::Reader::default();
            let mut request = [0; 32];
            while far.read_exact(&mut request).is_ok() {
                busy(work.away);
                let mut waits = 0;
                for _ in 0..work.takes {
                    let asked = Instant::now();
                    shared.read(&mut reader, |get| {
                        waits += asked.elapsed().as_nanos() as u64;
                        for _ in 0..4 {
                            black_box(get(row_ref(random.below(rows))));
                        }
                        busy(work.under);
                    });
                }
                if count.load(Relaxed) {
                    waited.fetch_add(waits, Relaxed);
                }
                if request[0] == 1 {
                    let (answer, answered) = channel();
                    if commit.send((random.below(rows), answer)).is_err() || answered.recv().is_err() {
                        return;
                    }
                }
                if far.write_all(&[0; 256]).is_err() {
                    return;
                }
            }
        }));
        let (stop, counting, done, wrote, writing) =
            (stop.clone(), counting.clone(), done.clone(), wrote.clone(), writing.clone());
        threads.push(std::thread::spawn(move || {
            let mut random = Random(0xC2B2_AE35 + client as u64 * 104_729);
            let mut answer = [0; 256];
            while !stop.load(Relaxed) {
                let write = random.below(10) < writes_in_ten;
                let sent = Instant::now();
                near.write_all(&[u8::from(write); 32]).unwrap();
                near.read_exact(&mut answer).unwrap();
                if counting.load(Relaxed) {
                    done.fetch_add(1, Relaxed);
                    if write {
                        wrote.fetch_add(1, Relaxed);
                        writing.fetch_add(sent.elapsed().as_nanos() as u64, Relaxed);
                    }
                }
            }
        }));
    }
    drop(commit);
    std::thread::sleep(Duration::from_millis(500));
    counting.store(true, Relaxed);
    let began = Instant::now();
    std::thread::sleep(Duration::from_millis(2_000));
    counting.store(false, Relaxed);
    let took = began.elapsed().as_secs_f64();
    stop.store(true, Relaxed);
    for thread in threads {
        thread.join().unwrap();
    }
    let requests = done.load(Relaxed) as f64;
    Seen {
        requests: requests / took,
        waiting: waited.load(Relaxed) as f64 / requests / 1_000.0,
        write: writing.load(Relaxed) as f64 / wrote.load(Relaxed).max(1) as f64 / 1_000.0,
    }
}

fn loaded<R: Rows>(mut rows: R, count: usize) -> R {
    for row in 0..count {
        rows.put(row_ref(row), document(row, 0), record(row));
    }
    rows
}

fn middle(mut runs: Vec<Seen>) -> Seen {
    runs.sort_by(|a, b| a.requests.total_cmp(&b.requests));
    let at = runs.len() / 2;
    runs.swap_remove(at)
}

fn costs() {
    for count in [100_000, 500_000] {
        println!("\n{count} rows, {WRITES} written at random: ns a write, and a read after");
        let show = |name: &str, run: &dyn Fn() -> (f64, f64)| {
            let runs = [run(), run(), run()];
            let write = runs.iter().map(|run| run.0).fold(f64::MAX, f64::min);
            let read = runs.iter().map(|run| run.1).fold(f64::MAX, f64::min);
            println!("  {name:<54}{write:>8.0}{read:>8.0}");
        };
        show("as now, changed in place", &|| cost(InPlace::new(), count, 1, |_| ()));
        for (name, group) in [("never", WRITES + 1), ("every 9", 9), ("every write", 1)] {
            show(&format!("a copied tree, 8 wide, handed over {name}"), &|| cost(Copied::<3>::new(), count, group, Clone::clone));
            show(&format!("a copied tree, 16 wide, handed over {name}"), &|| cost(Copied::<4>::new(), count, group, Clone::clone));
            show(&format!("a copied tree, 32 wide, handed over {name}"), &|| cost(Copied::<5>::new(), count, group, Clone::clone));
        }
    }
}

fn number(name: &str, otherwise: f64) -> f64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(otherwise)
}

fn main() {
    let only = std::env::var("PART").unwrap_or_default();
    if only != "served" {
        costs();
    }
    if only == "costs" {
        return;
    }
    let rows = 100_000;
    let work = Work {
        takes: number("TAKES", 13.0) as usize,
        under: number("UNDER", 2.0),
        away: number("AWAY", 64.0),
        commit: number("COMMIT", 58.0),
        flush: number("FLUSH", 1_000.0) as u64,
    };
    // What two indexes copied where they change add to a commit, from
    // `index_key_bench`.
    let copied = Work { commit: work.commit + number("INDEXES", 4.0), ..work };
    println!(
        "\nserved: {} takes of {} µs a request, {} µs away from the state, {} µs a commit, a {} µs flush",
        work.takes, work.under, work.away, work.commit, work.flush
    );
    println!("  {:<24}{:>12}{:>12}{:>12}", "", "requests/s", "waiting µs", "a write µs");
    for (clients, mixes) in [(8, vec![1]), (64, vec![0, 1, 10])] {
        for writes in mixes {
            let (mut locked, mut handed) = (Vec::new(), Vec::new());
            for _ in 0..3 {
                locked.push(served(Locked(RwLock::new(loaded(InPlace::new(), rows))), rows, clients, writes, work));
                let tree = loaded(Tree::new(), rows);
                let latest = Mutex::new(Arc::new(tree.clone()));
                let shared = HandedOver { writer: Mutex::new(tree), latest, stamp: AtomicU64::new(0) };
                handed.push(served(shared, rows, clients, writes, copied));
            }
            println!("  {clients} clients, {}% writes", writes * 10);
            for (name, runs) in [("one lock", locked), ("the root handed over", handed)] {
                let seen = middle(runs);
                println!("    {name:<22}{:>12.0}{:>12.1}{:>12.0}", seen.requests, seen.waiting, seen.write);
            }
        }
    }
}
