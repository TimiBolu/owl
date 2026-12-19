use owl_db::document::{Document, Value};
use owl_db::schema::{FieldType, Schema};
use owl_db::storage::{DocumentStore, RustStore};
use std::collections::HashMap;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn setup_store(seed_rows: usize) -> (TempDir, Arc<RustStore>) {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(
        RustStore::new(dir.path().join("concurrency.owl"), 256 * 1024 * 1024).expect("open store"),
    );
    store
        .put_schema(&Schema::new(
            "items".to_string(),
            HashMap::from([
                ("name".to_string(), FieldType::String),
                ("counter".to_string(), FieldType::Integer),
            ]),
        ))
        .expect("schema");
    if seed_rows > 0 {
        let docs: Vec<Document> = (0..seed_rows)
            .map(|i| {
                Document::with_id(
                    format!("item-{i}"),
                    "items".to_string(),
                    owl_db::Fields::from_iter([
                        ("name".to_string(), Value::String(format!("name-{i}").into())),
                        ("counter".to_string(), Value::Integer(i as i64)),
                    ]),
                )
            })
            .collect();
        store.put_documents(&docs).expect("seed");
    }
    (dir, store)
}

fn percentiles(mut latencies_ns: Vec<u64>) -> (f64, f64) {
    if latencies_ns.is_empty() {
        return (0.0, 0.0);
    }
    latencies_ns.sort_unstable();
    let p50 = latencies_ns[latencies_ns.len() / 2] as f64 / 1_000_000.0;
    let p99_idx = ((latencies_ns.len() as f64) * 0.99).floor() as usize;
    let p99 = latencies_ns[p99_idx.min(latencies_ns.len() - 1)] as f64 / 1_000_000.0;
    (p50, p99)
}

fn run_writes(threads: usize, ops_per_thread: usize) {
    let (_dir, store) = setup_store(0);
    let barrier = Arc::new(Barrier::new(threads));
    let start_all = Arc::new(std::sync::Mutex::new(None::<Instant>));

    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let store = store.clone();
            let barrier = barrier.clone();
            let start_all = start_all.clone();
            thread::spawn(move || {
                let mut lats = Vec::with_capacity(ops_per_thread);
                barrier.wait();
                if tid == 0 {
                    *start_all.lock().unwrap() = Some(Instant::now());
                }
                barrier.wait();
                for i in 0..ops_per_thread {
                    let doc = Document::with_id(
                        format!("t{tid}-{i}"),
                        "items".to_string(),
                        owl_db::Fields::from_iter([
                            ("name".to_string(), Value::String("payload".to_string().into())),
                            ("counter".to_string(), Value::Integer(i as i64)),
                        ]),
                    );
                    let t0 = Instant::now();
                    store.put_document(&doc).expect("put");
                    lats.push(t0.elapsed().as_nanos() as u64);
                }
                lats
            })
        })
        .collect();

    let mut all_lats = Vec::with_capacity(threads * ops_per_thread);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    let elapsed = start_all.lock().unwrap().unwrap().elapsed();
    let total_ops = threads * ops_per_thread;
    let ops_sec = total_ops as f64 / elapsed.as_secs_f64();
    let (p50, p99) = percentiles(all_lats);
    println!(
        "| writes (durable) | {threads:>7} | {total_ops:>6} | {:>8.1} ms | {:>10.0} ops/s | {:>6.2} ms | {:>6.2} ms |",
        elapsed.as_secs_f64() * 1000.0,
        ops_sec,
        p50,
        p99
    );
}

fn run_reads(threads: usize, duration: Duration) {
    let seed = 10_000usize;
    let (_dir, store) = setup_store(seed);
    let barrier = Arc::new(Barrier::new(threads));

    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let store = store.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let mut count = 0usize;
                let mut lats = Vec::with_capacity(4096);
                let mut idx = (tid * 997) % seed;
                barrier.wait();
                let start = Instant::now();
                while start.elapsed() < duration {
                    let id = format!("item-{idx}");
                    let t0 = Instant::now();
                    let got = store.get_document("items", &id).expect("get");
                    assert!(got.is_some());
                    if count % 8 == 0 {
                        lats.push(t0.elapsed().as_nanos() as u64);
                    }
                    count += 1;
                    idx = (idx + 1) % seed;
                }
                (count, lats)
            })
        })
        .collect();

    let mut total_ops = 0usize;
    let mut all_lats = Vec::new();
    for h in handles {
        let (c, l) = h.join().unwrap();
        total_ops += c;
        all_lats.extend(l);
    }
    let ops_sec = total_ops as f64 / duration.as_secs_f64();
    let (p50, p99) = percentiles(all_lats);
    println!(
        "| reads (point)    | {threads:>7} | {total_ops:>6} | {:>8.1} ms | {:>10.0} ops/s | {:>6.3} ms | {:>6.3} ms |",
        duration.as_secs_f64() * 1000.0,
        ops_sec,
        p50,
        p99
    );
}

fn run_mixed(threads: usize, duration: Duration) {
    let seed = 10_000usize;
    let (_dir, store) = setup_store(seed);
    let barrier = Arc::new(Barrier::new(threads));

    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let store = store.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let mut reads = 0usize;
                let mut writes = 0usize;
                let mut read_lats = Vec::with_capacity(2048);
                let mut write_lats = Vec::with_capacity(512);
                let mut idx = (tid * 997) % seed;
                barrier.wait();
                let start = Instant::now();
                let mut step = 0usize;
                while start.elapsed() < duration {
                    if step % 5 == 0 {
                        let doc = Document::with_id(
                            format!("m-{tid}-{writes}"),
                            "items".to_string(),
                            owl_db::Fields::from_iter([
                                ("name".to_string(), Value::String("mixed".to_string().into())),
                                ("counter".to_string(), Value::Integer(writes as i64)),
                            ]),
                        );
                        let t0 = Instant::now();
                        store.put_document(&doc).expect("put");
                        write_lats.push(t0.elapsed().as_nanos() as u64);
                        writes += 1;
                    } else {
                        let id = format!("item-{idx}");
                        let t0 = Instant::now();
                        let _ = store.get_document("items", &id).expect("get");
                        if reads % 8 == 0 {
                            read_lats.push(t0.elapsed().as_nanos() as u64);
                        }
                        reads += 1;
                        idx = (idx + 1) % seed;
                    }
                    step += 1;
                }
                (reads, writes, read_lats, write_lats)
            })
        })
        .collect();

    let mut total_reads = 0usize;
    let mut total_writes = 0usize;
    let mut all_read_lats = Vec::new();
    let mut all_write_lats = Vec::new();
    for h in handles {
        let (r, w, rl, wl) = h.join().unwrap();
        total_reads += r;
        total_writes += w;
        all_read_lats.extend(rl);
        all_write_lats.extend(wl);
    }
    let total_ops = total_reads + total_writes;
    let ops_sec = total_ops as f64 / duration.as_secs_f64();
    let (rp50, rp99) = percentiles(all_read_lats);
    let (wp50, wp99) = percentiles(all_write_lats);
    println!(
        "| mixed (80R/20W)  | {threads:>7} | {total_ops:>6} | {:>8.1} ms | {ops_sec:>10.0} ops/s | r:{rp50:.2}/w:{wp50:.2} | r:{rp99:.2}/w:{wp99:.2} |",
        duration.as_secs_f64() * 1000.0
    );
}

fn main() {
    println!("| Workload         | Threads |    Ops |    Elapsed |     Throughput |       p50 |       p99 |");
    println!("|------------------|---------|--------|------------|----------------|----------|----------|");
    for threads in [1, 8, 32, 64, 128] {
        let ops = if threads <= 8 { 200 } else { 80 };
        run_writes(threads, ops);
    }
    for threads in [1, 8, 32, 64, 128] {
        run_reads(threads, Duration::from_secs(2));
    }
    for threads in [1, 8, 32, 64, 128] {
        run_mixed(threads, Duration::from_secs(2));
    }
}
