//! What moving one row in an index costs under different layouts of the
//! index's keys: `cargo bench --bench index_key_bench`.
//!
//! The rows are the storefront's orders and the two indexes are its
//! `index(.status, .placed)` and `index(.status, .customer)`. A move is what
//! a change of an order's status does to each: its old key is taken out and
//! its new one put in. Every layout holds the same keys in the same order,
//! which the run checks before it times anything.

use owl_db::document::Value;
use owl_db::storage_engine::{BTreeIndex, ObjRef, TypedKey};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const ROWS: usize = 100_000;
const MOVES: usize = 400_000;
const STATUSES: [&str; 5] = ["pending", "paid", "shipped", "delivered", "cancelled"];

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

/// A layout of keys: how the bytes `TypedKey` makes are held in the map.
trait Layout: Ord + Sized {
    const NAME: &'static str;
    fn of(key: &[u8]) -> Self;
}

impl Layout for Vec<u8> {
    const NAME: &'static str = "bytes on the heap (as now)";
    fn of(key: &[u8]) -> Self {
        key.to_vec()
    }
}

/// The first eight bytes as a number compared first, the rest on the heap.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Prefixed(u64, Vec<u8>);

impl Layout for Prefixed {
    const NAME: &'static str = "8-byte prefix, rest on the heap";
    fn of(key: &[u8]) -> Self {
        let mut first = [0; 8];
        let held = key.len().min(8);
        first[..held].copy_from_slice(&key[..held]);
        Prefixed(u64::from_be_bytes(first), key[held..].to_vec())
    }
}

/// Up to 31 bytes held in the key itself, longer ones on the heap.
enum Inline {
    Here([u8; 31], u8),
    Heap(Vec<u8>),
}

impl Inline {
    fn bytes(&self) -> &[u8] {
        match self {
            Inline::Here(bytes, length) => &bytes[..*length as usize],
            Inline::Heap(bytes) => bytes,
        }
    }
}

impl PartialEq for Inline {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}
impl Eq for Inline {}
impl PartialOrd for Inline {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Inline {
    fn cmp(&self, other: &Self) -> Ordering {
        self.bytes().cmp(other.bytes())
    }
}

impl Layout for Inline {
    const NAME: &'static str = "31 bytes in the key, compared as bytes";
    fn of(key: &[u8]) -> Self {
        if key.len() <= 31 {
            let mut bytes = [0; 31];
            bytes[..key.len()].copy_from_slice(key);
            Inline::Here(bytes, key.len() as u8)
        } else {
            Inline::Heap(key.to_vec())
        }
    }
}

/// Up to 32 bytes held in the key as four numbers, compared number by
/// number and then by length; longer keys keep the rest on the heap.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Words([u64; 4], u32, Vec<u8>);

impl Layout for Words {
    const NAME: &'static str = "32 bytes in the key, compared as 4 numbers";
    fn of(key: &[u8]) -> Self {
        let held = key.len().min(32);
        let mut bytes = [0; 32];
        bytes[..held].copy_from_slice(&key[..held]);
        let mut words = [0; 4];
        for (word, chunk) in words.iter_mut().zip(bytes.chunks_exact(8)) {
            *word = u64::from_be_bytes(chunk.try_into().unwrap());
        }
        Words(words, held as u32, key[held..].to_vec())
    }
}

/// The same with what every key of the index starts with left out.
struct Stripped<const SKIP: usize>(Words);

impl<const SKIP: usize> PartialEq for Stripped<SKIP> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<const SKIP: usize> Eq for Stripped<SKIP> {}
impl<const SKIP: usize> PartialOrd for Stripped<SKIP> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<const SKIP: usize> Ord for Stripped<SKIP> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}
impl<const SKIP: usize> Layout for Stripped<SKIP> {
    const NAME: &'static str = "the same, without the 2 bytes all keys share";
    fn of(key: &[u8]) -> Self {
        Stripped(Words::of(&key[SKIP..]))
    }
}

/// One order: its row, and what its two keys are under each status.
struct Order {
    row: ObjRef,
    status: usize,
    placed: chrono::DateTime<chrono::Utc>,
    customer: String,
}

impl Order {
    fn key(&self, index: usize, status: usize) -> Vec<u8> {
        let second = match index {
            0 => Value::DateTime(self.placed),
            _ => Value::String(self.customer.clone().into()),
        };
        TypedKey::encode(&[Value::String(STATUSES[status].into()), second]).unwrap()
    }
}

fn orders() -> Vec<Order> {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let start = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").unwrap().to_utc();
    (0..ROWS)
        .map(|row| Order {
            row: ObjRef::from_parts(4, row as u32 + 1, 1),
            status: random.below(STATUSES.len()),
            placed: start + chrono::Duration::seconds(random.below(60 * 60 * 24 * 365) as i64),
            customer: format!("c{:05}", random.below(20_000)),
        })
        .collect()
}

/// Which order moves to which status, the same for every layout.
fn moves(orders: &[Order]) -> Vec<(usize, usize)> {
    let mut random = Random(0xD1B5_4A32_D192_ED03);
    (0..MOVES).map(|_| (random.below(orders.len()), random.below(STATUSES.len()))).collect()
}

/// Rows under a key: one, or a few in order.
type Rows = Vec<ObjRef>;

fn put<K: Layout>(map: &mut BTreeMap<K, Rows>, key: &[u8], row: ObjRef) {
    let rows = map.entry(K::of(key)).or_default();
    if let Err(at) = rows.binary_search(&row) {
        rows.insert(at, row);
    }
}

fn take<K: Layout>(map: &mut BTreeMap<K, Rows>, key: &[u8], row: ObjRef) {
    let key = K::of(key);
    if let Some(rows) = map.get_mut(&key) {
        if let Ok(at) = rows.binary_search(&row) {
            rows.remove(at);
        }
        if rows.is_empty() {
            map.remove(&key);
        }
    }
}

/// The map alone, under one layout of its keys. Returns nanoseconds a move
/// and the rows in key order, to compare with the other layouts.
fn map_alone<K: Layout>(orders: &[Order], moves: &[(usize, usize)], index: usize) -> (f64, Vec<ObjRef>) {
    let mut map = BTreeMap::<K, Rows>::new();
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        put(&mut map, &order.key(index, order.status), order.row);
    }
    // Keys are made beforehand, as the engine has them made before the
    // index is touched.
    let keys: Vec<(Vec<u8>, Vec<u8>)> = moves
        .iter()
        .map(|&(order, to)| {
            let from = std::mem::replace(&mut status[order], to);
            (orders[order].key(index, from), orders[order].key(index, to))
        })
        .collect();
    let began = Instant::now();
    for ((old, new), &(order, _)) in keys.iter().zip(moves) {
        take(&mut map, old, orders[order].row);
        put(&mut map, new, orders[order].row);
    }
    let each = began.elapsed().as_nanos() as f64 / moves.len() as f64;
    (each, black_box(map).into_values().flatten().collect())
}

/// The map with the two sets the index keeps beside it, as three maps.
fn with_sets_beside(orders: &[Order], moves: &[(usize, usize)], index: usize) -> f64 {
    let mut map = BTreeMap::<Vec<u8>, Rows>::new();
    let (mut gone, mut dirty) = (BTreeSet::<Vec<u8>>::new(), BTreeSet::<Vec<u8>>::new());
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        put(&mut map, &order.key(index, order.status), order.row);
    }
    let keys: Vec<(Vec<u8>, Vec<u8>)> = moves
        .iter()
        .map(|&(order, to)| {
            let from = std::mem::replace(&mut status[order], to);
            (orders[order].key(index, from), orders[order].key(index, to))
        })
        .collect();
    let began = Instant::now();
    for ((old, new), &(order, _)) in keys.iter().zip(moves) {
        let row = orders[order].row;
        if !map.contains_key(old) {
            black_box(gone.contains(old));
        }
        take(&mut map, old, row);
        if !map.contains_key(old) {
            gone.insert(old.clone());
        }
        dirty.insert(old.clone());
        put(&mut map, new, row);
        gone.remove(new);
        dirty.insert(new.clone());
    }
    black_box((map, gone, dirty));
    began.elapsed().as_nanos() as f64 / moves.len() as f64
}

/// The map with the same two facts kept in its entries: a key with no rows
/// is one that is gone, and each entry says whether it changed.
fn with_sets_within(orders: &[Order], moves: &[(usize, usize)], index: usize) -> f64 {
    let mut map = BTreeMap::<Words, (Rows, bool)>::new();
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        map.entry(Words::of(&order.key(index, order.status))).or_default().0.push(order.row);
    }
    for (rows, _) in map.values_mut() {
        rows.sort();
    }
    let keys: Vec<(Vec<u8>, Vec<u8>)> = moves
        .iter()
        .map(|&(order, to)| {
            let from = std::mem::replace(&mut status[order], to);
            (orders[order].key(index, from), orders[order].key(index, to))
        })
        .collect();
    let began = Instant::now();
    for ((old, new), &(order, _)) in keys.iter().zip(moves) {
        let row = orders[order].row;
        if let Some((rows, changed)) = map.get_mut(&Words::of(old)) {
            if let Ok(at) = rows.binary_search(&row) {
                rows.remove(at);
            }
            *changed = true;
        }
        let (rows, changed) = map.entry(Words::of(new)).or_default();
        if let Err(at) = rows.binary_search(&row) {
            rows.insert(at, row);
        }
        *changed = true;
    }
    black_box(map);
    began.elapsed().as_nanos() as f64 / moves.len() as f64
}

/// The engine's own index, as it is.
fn engine(orders: &[Order], moves: &[(usize, usize)], index: usize) -> f64 {
    let held = BTreeIndex::create(0, 0).unwrap();
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        held.insert_key(order.key(index, order.status), order.row, false).unwrap();
    }
    let keys: Vec<(Vec<u8>, Vec<u8>)> = moves
        .iter()
        .map(|&(order, to)| {
            let from = std::mem::replace(&mut status[order], to);
            (orders[order].key(index, from), orders[order].key(index, to))
        })
        .collect();
    let began = Instant::now();
    for ((old, new), &(order, _)) in keys.iter().zip(moves) {
        held.delete_key(old, orders[order].row).unwrap();
        held.insert_key(new.clone(), orders[order].row, false).unwrap();
    }
    black_box(held);
    began.elapsed().as_nanos() as f64 / moves.len() as f64
}

/// The engine's index with the moves taken a group at a time, as commits
/// are applied: each group's removals and insertions in the order they
/// came, or sorted by key first.
fn engine_in_groups(orders: &[Order], moves: &[(usize, usize)], index: usize, group: usize, sorted: bool) -> f64 {
    let held = BTreeIndex::create(0, 0).unwrap();
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        held.insert_key(order.key(index, order.status), order.row, false).unwrap();
    }
    // An order moves once in a group at most, so that sorting a group
    // cannot change what it does.
    let mut steps: Vec<Vec<(Vec<u8>, ObjRef, bool)>> = Vec::new();
    for chunk in moves.chunks(group) {
        let mut seen = std::collections::HashSet::new();
        let mut step = Vec::with_capacity(chunk.len() * 2);
        for &(order, to) in chunk {
            if !seen.insert(order) {
                continue;
            }
            let from = std::mem::replace(&mut status[order], to);
            step.push((orders[order].key(index, from), orders[order].row, false));
            step.push((orders[order].key(index, to), orders[order].row, true));
        }
        steps.push(step);
    }
    let count: usize = steps.iter().map(|step| step.len() / 2).sum();
    let began = Instant::now();
    for mut step in steps {
        if sorted {
            // Removals before insertions under one key, as they came.
            step.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
        }
        for (key, row, put) in step {
            if put {
                held.insert_key(key, row, false).unwrap();
            } else {
                held.delete_key(&key, row).unwrap();
            }
        }
    }
    black_box(held);
    began.elapsed().as_nanos() as f64 / count as f64
}

/// Rows under a key, as the engine holds them: one without an allocation.
#[derive(Clone)]
enum Under {
    One(ObjRef),
    Few(Vec<ObjRef>),
}

/// A node of a tree that is copied where it is changed, so that a reader
/// holding an earlier root goes on seeing the tree as it was.
#[derive(Clone)]
enum Node {
    Leaf(Vec<(Arc<[u8]>, Under)>),
    /// Each child with the least key it may hold.
    Inner(Vec<(Arc<[u8]>, Arc<Node>)>),
}

struct Copied<const WIDTH: usize> {
    root: Arc<Node>,
}

impl<const WIDTH: usize> Copied<WIDTH> {
    fn new() -> Self {
        Self { root: Arc::new(Node::Leaf(Vec::new())) }
    }

    fn child(children: &[(Arc<[u8]>, Arc<Node>)], key: &[u8]) -> usize {
        children.partition_point(|(least, _)| &least[..] <= key).saturating_sub(1)
    }

    /// Change what is under `key`. Returns the node's upper half when it
    /// grew past the width.
    fn change(
        node: &mut Arc<Node>,
        key: &[u8],
        change: &mut dyn FnMut(Option<&mut Under>) -> Change,
    ) -> Option<(Arc<[u8]>, Arc<Node>)> {
        match Arc::make_mut(node) {
            Node::Leaf(entries) => {
                match entries.binary_search_by(|(held, _)| held[..].cmp(key)) {
                    Ok(at) => {
                        if let Change::Remove = change(Some(&mut entries[at].1)) {
                            entries.remove(at);
                        }
                    }
                    Err(at) => {
                        if let Change::Add(under) = change(None) {
                            entries.insert(at, (key.into(), under));
                        }
                    }
                }
                (entries.len() > WIDTH).then(|| {
                    let upper = entries.split_off(entries.len() / 2);
                    (upper[0].0.clone(), Arc::new(Node::Leaf(upper)))
                })
            }
            Node::Inner(children) => {
                let at = Self::child(children, key);
                if let Some(split) = Self::change(&mut children[at].1, key, change) {
                    children.insert(at + 1, split);
                }
                (children.len() > WIDTH).then(|| {
                    let upper = children.split_off(children.len() / 2);
                    (upper[0].0.clone(), Arc::new(Node::Inner(upper)))
                })
            }
        }
    }

    fn apply(&mut self, key: &[u8], mut change: impl FnMut(Option<&mut Under>) -> Change) {
        if let Some(split) = Self::change(&mut self.root, key, &mut change) {
            let least: Arc<[u8]> = Vec::new().into();
            let lower = std::mem::replace(&mut self.root, Arc::new(Node::Leaf(Vec::new())));
            self.root = Arc::new(Node::Inner(vec![(least, lower), split]));
        }
    }

    fn put(&mut self, key: &[u8], row: ObjRef) {
        self.apply(key, |under| match under {
            None => Change::Add(Under::One(row)),
            Some(Under::One(held)) if *held == row => Change::Keep,
            Some(under) => {
                let mut rows = match under {
                    Under::One(held) => vec![*held],
                    Under::Few(rows) => std::mem::take(rows),
                };
                if let Err(at) = rows.binary_search(&row) {
                    rows.insert(at, row);
                }
                *under = Under::Few(rows);
                Change::Keep
            }
        });
    }

    fn take(&mut self, key: &[u8], row: ObjRef) {
        self.apply(key, |under| match under {
            None => Change::Keep,
            Some(Under::One(held)) => {
                if *held == row {
                    Change::Remove
                } else {
                    Change::Keep
                }
            }
            Some(Under::Few(rows)) => {
                if let Ok(at) = rows.binary_search(&row) {
                    rows.remove(at);
                }
                if rows.is_empty() {
                    Change::Remove
                } else {
                    Change::Keep
                }
            }
        });
    }

    fn rows(node: &Node, into: &mut Vec<ObjRef>) {
        match node {
            Node::Leaf(entries) => {
                for (_, under) in entries {
                    match under {
                        Under::One(row) => into.push(*row),
                        Under::Few(rows) => into.extend(rows),
                    }
                }
            }
            Node::Inner(children) => children.iter().for_each(|(_, child)| Self::rows(child, into)),
        }
    }
}

enum Change {
    Keep,
    Add(Under),
    Remove,
}

/// A tree copied where it changes, with the root handed to a reader after
/// every `group` moves and held until the next: what a writer pays to let
/// readers go on without a lock. A group of 0 never hands the root over.
fn copied_where_changed<const WIDTH: usize>(
    orders: &[Order],
    moves: &[(usize, usize)],
    index: usize,
    group: usize,
) -> (f64, Vec<ObjRef>) {
    let mut tree = Copied::<WIDTH>::new();
    let mut status: Vec<usize> = orders.iter().map(|order| order.status).collect();
    for order in orders {
        tree.put(&order.key(index, order.status), order.row);
    }
    let keys: Vec<(Vec<u8>, Vec<u8>)> = moves
        .iter()
        .map(|&(order, to)| {
            let from = std::mem::replace(&mut status[order], to);
            (orders[order].key(index, from), orders[order].key(index, to))
        })
        .collect();
    let mut read = (group > 0).then(|| tree.root.clone());
    let began = Instant::now();
    for (at, ((old, new), &(order, _))) in keys.iter().zip(moves).enumerate() {
        tree.take(old, orders[order].row);
        tree.put(new, orders[order].row);
        if group > 0 && at % group == group - 1 {
            read = Some(tree.root.clone());
        }
    }
    let each = began.elapsed().as_nanos() as f64 / moves.len() as f64;
    black_box(read);
    let mut rows = Vec::new();
    Copied::<WIDTH>::rows(&tree.root, &mut rows);
    (each, rows)
}

/// The least of three runs, which is the one least disturbed.
fn least(mut run: impl FnMut() -> f64) -> f64 {
    (0..3).map(|_| run()).fold(f64::MAX, f64::min)
}

fn main() {
    let orders = orders();
    let moves = moves(&orders);
    let names = ["index(.status, .placed)", "index(.status, .customer)"];
    for (index, name) in names.iter().enumerate() {
        let lengths: Vec<usize> = orders.iter().map(|order| order.key(index, order.status).len()).collect();
        println!(
            "\n{name}: {ROWS} rows, keys of {} to {} bytes, {MOVES} moves",
            lengths.iter().min().unwrap(),
            lengths.iter().max().unwrap()
        );
        println!("{:<52}{:>10}", "", "ns a move");
        println!("{:<52}{:>10.0}", "the engine's index as it is", least(|| engine(&orders, &moves, index)));
        println!(
            "{:<52}{:>10.0}",
            "one map and two sets beside it, bytes on the heap",
            least(|| with_sets_beside(&orders, &moves, index))
        );
        println!(
            "{:<52}{:>10.0}",
            "one map with both facts in its entries, 4 numbers",
            least(|| with_sets_within(&orders, &moves, index))
        );
        println!("the engine's index, a group of moves at a time:      as they came   sorted by key");
        for group in [10, 30, 100, 1_000, 10_000] {
            println!(
                "  {:<50}{:>10.0}{:>16.0}",
                format!("groups of {group}"),
                least(|| engine_in_groups(&orders, &moves, index, group, false)),
                least(|| engine_in_groups(&orders, &moves, index, group, true)),
            );
        }
        println!("the map alone, by layout of its keys:");
        let (_, expected) = map_alone::<Vec<u8>>(&orders, &moves, index);
        fn show<K: Layout>(orders: &[Order], moves: &[(usize, usize)], index: usize, expected: &[ObjRef]) {
            let mut order = Vec::new();
            let each = least(|| {
                let (each, rows) = map_alone::<K>(orders, moves, index);
                order = rows;
                each
            });
            assert!(order == expected, "{} orders its keys differently", K::NAME);
            println!("  {:<50}{:>10.0}", K::NAME, each);
        }
        show::<Vec<u8>>(&orders, &moves, index, &expected);
        show::<Prefixed>(&orders, &moves, index, &expected);
        show::<Inline>(&orders, &moves, index, &expected);
        show::<Words>(&orders, &moves, index, &expected);
        show::<Stripped<2>>(&orders, &moves, index, &expected);
        println!("a tree copied where it changes, its root handed to a reader:");
        println!("  {:<34}{:>12}{:>12}{:>12}", "", "16 wide", "32 wide", "64 wide");
        for (group, name) in [(0, "never"), (1_000, "every 1,000 moves"), (100, "every 100"), (18, "every 18"), (4, "every 4"), (1, "every move")] {
            fn run<const WIDTH: usize>(orders: &[Order], moves: &[(usize, usize)], index: usize, group: usize, expected: &[ObjRef]) -> f64 {
                let mut order = Vec::new();
                let each = least(|| {
                    let (each, rows) = copied_where_changed::<WIDTH>(orders, moves, index, group);
                    order = rows;
                    each
                });
                assert!(order == expected, "the copied tree orders its keys differently");
                each
            }
            println!(
                "  {:<34}{:>12.0}{:>12.0}{:>12.0}",
                name,
                run::<16>(&orders, &moves, index, group, &expected),
                run::<32>(&orders, &moves, index, group, &expected),
                run::<64>(&orders, &moves, index, group, &expected),
            );
        }
    }
}
