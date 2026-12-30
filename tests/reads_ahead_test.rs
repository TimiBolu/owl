//! A statement whose tracked reads depend on nothing unsynced is answered at
//! once. What it is answered must be what the database held before the
//! commit still being synced: a crash now would leave just that.
//!
//! The sync is held by a sink for the log that does not return, so the
//! commit is applied, is read by whoever looks, and is not yet durable.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use owl_db::storage::RustStore;
use owl_db::storage_engine::{AutoCheckpointPolicy, WalSink};
use owl_db::{execute_oql_file_quietly, parse_oql, parse_oql_file, OQLResult, QueryExecutor};

/// Holds the next shipment until told to let it go.
#[derive(Default)]
struct Held {
    armed: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

impl WalSink for Held {
    fn ship_wal(&self, _first: u64, _last: u64, _bytes: &[u8]) -> OQLResult<()> {
        let armed = self.armed.lock().unwrap().take();
        if let Some((entered, release)) = armed {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        Ok(())
    }
}

fn script(store: &Arc<RustStore>, source: &str) {
    let file = parse_oql_file(source).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let report = execute_oql_file_quietly(&file, &QueryExecutor::new_with_real_clock(store.clone())).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

fn answer(executor: &QueryExecutor<RustStore>, query: &str) -> String {
    let parsed = parse_oql(query).unwrap_or_else(|error| panic!("{error}\n{query}"));
    match executor.execute_query(&parsed) {
        Ok(rows) => format!("{:?}", rows.iter().map(|row| (&row.id, &row.fields)).collect::<Vec<_>>()),
        Err(error) => format!("refused: {error}"),
    }
}

const READS: &[&str] = &[
    // By id, with and without references followed.
    r#"orders.where { .id == "o1" }"#,
    r#"orders.where { .id == "o2" }.select { id, status, who: .customer.name }"#,
    r#"orders.where { .id == "o3" }.select { id, status, who: .customer.name }"#,
    r#"orders.where { .id == "o3" }.select { id, items: .items.select { qty, what: .product.name } }"#,
    r#"orders.where { .id == "o9" }"#,
    r#"customers.where { .id == "c1" }.select { id, name }"#,
    r#"customers.where { .id == "c2" }"#,
    r#"products.where { .id == "p1" }"#,
    // By everything else.
    r#"orders.where { .id == "o3" }.select { id, others: .customer.orders.count() }"#,
    r#"orders.where { .status == "paid" }.sort { .id }.select { id }"#,
    r#"orders.where { .customer == "c1" }.sort { .id }.select { id, status }"#,
    r#"orders.count()"#,
    r#"orders.group_by { .status }.select { status, n: count(), total: sum(.total) }"#,
    r#"orders.sort { .total.desc }.limit(2).select { id }"#,
    r#"customers.select { id, spent: sum(.orders.total) }"#,
];

const SCHEMA: &str = r#"
    schema customers { id: String, name: String }
    schema products { id: String, name: String }
    schema orders {
      id: String, customer: Ref(customers) as orders, status: String, total: Float,
      items: List({ product: Ref(products), qty: Integer }),
      index(.status), index(.customer)
    }
    customers.insert [ { id: "c1", name: "Ada" } ]
    customers.insert [ { id: "c2", name: "Bo" } ]
    products.insert [ { id: "p1", name: "Lamp" } ]
    products.insert [ { id: "p2", name: "Desk" } ]
    orders.insert [ { id: "o1", customer: "c1", status: "paid", total: 5.0, items: [{ product: "p1", qty: 1 }] } ]
    orders.insert [ { id: "o2", customer: "c2", status: "new", total: 7.0, items: [{ product: "p1", qty: 2 }] } ]
    orders.insert [ { id: "o3", customer: "c1", status: "new", total: 9.0, items: [{ product: "p2", qty: 3 }] } ]
"#;

#[test]
fn an_answer_given_at_once_holds_nothing_unsynced() {
    let directory = tempfile::TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("ahead.owl"), 1 << 30).unwrap());
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    let held = Arc::new(Held::default());
    store.replicate_wal(held.clone()).unwrap();
    script(&store, SCHEMA);

    let writes = [
        r#"orders.where { .id == "o1" }.update { status: "sent" }"#,
        r#"orders.insert [ { id: "o9", customer: "c2", status: "paid", total: 1.0, items: [] } ]"#,
        r#"customers.where { .id == "c1" }.update { name: "Ada L" }"#,
        r#"products.where { .id == "p2" }.update { name: "Table" }"#,
        r#"orders.where { .id == "o2" }.delete()"#,
        r#"orders.where { .id == "o3" }.update { customer: "c2", status: "paid" }"#,
        r#"fn twice(x) { x * 2.0 }"#,
        r#"schema extra { id: String }"#,
    ];
    for write in writes {
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let before: Vec<String> = READS.iter().map(|query| answer(&executor, query)).collect();
        let (entered, has_entered) = channel();
        let (release, released) = channel();
        *held.armed.lock().unwrap() = Some((entered, released));
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || script(&store, write))
        };
        has_entered
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("nothing was shipped for: {write}"));
        assert!(store.durable_lsn() < store.committed_lsn(), "nothing is held: {write}");

        // Made before the reads are tracked, as the server makes it.
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let mut at_once = Vec::new();
        for (query, before) in READS.iter().zip(&before) {
            let (now, floor) = store.track_reads(|| answer(&executor, query));
            let ready = floor <= store.durable_floor();
            if ready {
                assert_eq!(&now, before, "answered at once, after {write}: {query}");
            }
            at_once.push(ready);
        }
        // The write is not one everything waits for, or this would test
        // nothing: a row it did not touch is answered at once.
        if write.starts_with(r#"orders.where { .id == "o1" }"#) {
            assert!(!at_once[0], "the order being written did not wait");
            assert!(at_once[1] && at_once[2] && at_once[3], "other orders waited: {at_once:?}");
            assert!(at_once[5] && at_once[7], "other collections' rows waited: {at_once:?}");
        }
        release.send(()).unwrap();
        writer.join().unwrap();
    }
}

/// A way of reading the store that went to its state directly would be
/// taken to read nothing, and answered ahead of the disk. Each must go
/// through `read_state`, which counts it, or say what it read.
#[test]
fn the_state_is_read_only_where_it_is_accounted_for() {
    let source = include_str!("../src/storage_engine/store.rs");
    let source = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
    let packed: String = source.split_whitespace().collect();
    // In `read_state`, in `reading` and in `track_reads`; and where a group
    // of commits is ordered and where the catalog is copied for commits to
    // be made ready by, neither of which answers a read.
    assert_eq!(packed.matches("state.read()").count(), 5);
    assert_eq!(packed.matches("state.try_read()").count(), 0);
}

/// Reads answered from one index or from reverse references, over many
/// writes that move rows into, out of and within what they cover.
#[test]
fn list_reads_given_at_once_hold_nothing_unsynced() {
    let directory = tempfile::TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("lists.owl"), 1 << 30).unwrap());
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    let held = Arc::new(Held::default());
    store.replicate_wal(held.clone()).unwrap();
    script(
        &store,
        r#"
        schema customers { id: String, name: String }
        schema orders {
          id: String, customer: Ref(customers) as orders, status: String, placed: Integer,
          total: Float,
          index(.status, .placed), index(.placed)
        }
        customers.insert [ { id: "c0", name: "Ada" } ]
        customers.insert [ { id: "c1", name: "Bo" } ]
        customers.insert [ { id: "c2", name: "Cy" } ]
        "#,
    );
    const STATUSES: [&str; 3] = ["new", "paid", "sent"];
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % below
    };
    let mut live: Vec<u64> = Vec::new();
    let mut made = 0;
    let insert = |id: u64, random: &mut dyn FnMut(u64) -> u64| {
        format!(
            r#"orders.insert [ {{ id: "o{id}", customer: "c{}", status: "{}", placed: {}, total: {}.0 }} ]"#,
            random(3),
            STATUSES[random(3) as usize],
            random(1000),
            random(50),
        )
    };
    for _ in 0..30 {
        script(&store, &insert(made, &mut random));
        live.push(made);
        made += 1;
    }

    let mut reads = Vec::new();
    for status in STATUSES {
        for order in [".placed.desc", ".placed"] {
            reads.push(format!(
                r#"orders.where {{ .status == "{status}" }}.sort {{ {order}, .id.asc }}.limit(3).select {{ id, placed, total }}"#
            ));
        }
        reads.push(format!(r#"orders.where {{ .status == "{status}" && .placed >= 500 }}.select {{ id }}"#));
    }
    for customer in 0..3 {
        reads.push(format!(
            r#"orders.where {{ .customer == "c{customer}" }}.sort {{ .placed.desc, .id.asc }}.limit(4).select {{ id, placed, status, total }}"#
        ));
    }
    reads.push(r#"orders.sort { .placed.desc, .id.asc }.limit(3).select { id, status }"#.to_string());

    let mut at_once = vec![0_usize; reads.len()];
    let mut waited = vec![0_usize; reads.len()];
    for _ in 0..300 {
        let chosen = live[random(live.len() as u64) as usize];
        let target = format!(r#"orders.where {{ .id == "o{chosen}" }}"#);
        let write = match random(7) {
            0 => {
                live.push(made);
                made += 1;
                insert(made - 1, &mut random)
            }
            1 if live.len() > 10 => {
                live.retain(|id| *id != chosen);
                format!("{target}.delete()")
            }
            2 => format!(r#"{target}.update {{ customer: "c{}" }}"#, random(3)),
            3 => format!(r#"{target}.update {{ placed: {} }}"#, random(1000)),
            4 => format!(r#"{target}.update {{ total: {}.0 }}"#, 100 + random(900)),
            _ => format!(r#"{target}.update {{ status: "{}" }}"#, STATUSES[random(3) as usize]),
        };
        let executor = QueryExecutor::new_with_real_clock(store.clone());
        let before: Vec<String> = reads.iter().map(|query| answer(&executor, query)).collect();
        let (entered, has_entered) = channel();
        let (release, released) = channel();
        *held.armed.lock().unwrap() = Some((entered, released));
        let writer = {
            let (store, write) = (store.clone(), write.clone());
            std::thread::spawn(move || script(&store, &write))
        };
        // A write that changes nothing is not logged, so nothing is held.
        let holding = loop {
            if has_entered.recv_timeout(std::time::Duration::from_millis(20)).is_ok() {
                break true;
            }
            if writer.is_finished() {
                break false;
            }
        };
        if holding {
            let executor = QueryExecutor::new_with_real_clock(store.clone());
            for (number, (query, before)) in reads.iter().zip(&before).enumerate() {
                let (now, floor) = store.track_reads(|| answer(&executor, query));
                if floor <= store.durable_floor() {
                    at_once[number] += 1;
                    assert_eq!(&now, before, "answered at once, after {write}: {query}");
                } else {
                    waited[number] += 1;
                }
            }
            release.send(()).unwrap();
        }
        writer.join().unwrap();
        *held.armed.lock().unwrap() = None;
    }
    // Each read was answered at once after some writes and made to wait
    // after others, or nothing above was tried.
    for (number, query) in reads.iter().enumerate() {
        println!("{} at once, {} waited: {query}", at_once[number], waited[number]);
        assert!(at_once[number] > 0, "always waited: {query}");
        assert!(waited[number] > 0, "never waited: {query}");
    }
}
