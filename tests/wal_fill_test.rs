//! The log is filled with zeros ahead of its frames. The zeros are the end
//! of the log to a store that opens it, and are no part of what is sealed,
//! measured or kept.

use owl_db::storage::{AutoCheckpointPolicy, DocumentStore, RustStore};
use owl_db::{Document, Fields, Value};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn document(id: usize, bytes: usize) -> Document {
    Document::with_id(
        format!("d{id:05}"),
        "events".to_string(),
        Fields::from_iter([("note".to_string(), Value::String("n".repeat(bytes).into()))]),
    )
}

fn open(path: &Path) -> RustStore {
    let store = RustStore::new(path, 64 << 20).unwrap();
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    store
}

/// Where the zeros at the end of the file begin.
fn end_of_data(path: &Path) -> (u64, u64) {
    let bytes = std::fs::read(path).unwrap();
    let data = bytes.iter().rposition(|byte| *byte != 0).map_or(0, |at| at + 1);
    (data as u64, bytes.len() as u64)
}

fn database() -> (TempDir, PathBuf) {
    let home = TempDir::new().unwrap();
    let path = home.path().join("fill.owl");
    (home, path)
}

#[test]
fn a_filled_log_reopens_to_every_commit() {
    let (_home, path) = database();
    let mut written = 0;
    // Small frames, then frames larger than one fill, over several reopens.
    for (count, bytes) in [(1, 10), (200, 500), (3, 200_000), (1, 5_000_000), (5, 10)] {
        let store = open(&path);
        assert_eq!(store.scan_documents("events").unwrap().len(), written);
        for _ in 0..count {
            store.put_document(&document(written, bytes)).unwrap();
            written += 1;
        }
        let logged = store.maintenance_status().unwrap().wal_bytes;
        drop(store);
        let (data, length) = end_of_data(&path);
        assert!(length > data, "the log was not filled: {length}");
        // The size reported is the frames', which may themselves end in a zero.
        assert!(logged >= data && logged < length, "{logged} {data} {length}");
        RustStore::check_integrity(&path).unwrap();
    }
    assert_eq!(open(&path).scan_documents("events").unwrap().len(), written);
}

#[test]
fn a_torn_frame_among_the_zeros_ends_the_log() {
    let (_home, path) = database();
    let logged = {
        let store = open(&path);
        store.put_document(&document(0, 100)).unwrap();
        store.maintenance_status().unwrap().wal_bytes
    };
    let kept = std::fs::read(&path).unwrap();
    // The start of a second frame, and part of its body further on, as a
    // crash may leave a write that was never synced.
    for (at, bytes) in [(logged, &kept[..20]), (logged + 4096, &kept[24..60])] {
        std::fs::write(&path, &kept).unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(bytes).unwrap();
        drop(file);
        let store = open(&path);
        assert_eq!(store.scan_documents("events").unwrap().len(), 1);
        store.put_document(&document(1, 100)).unwrap();
        drop(store);
        assert_eq!(open(&path).scan_documents("events").unwrap().len(), 2);
    }
}

#[test]
fn a_checkpoint_seals_the_frames_alone() {
    let (_home, path) = database();
    let store = open(&path);
    for round in 0..3 {
        for n in 0..50 {
            store.put_document(&document(round * 50 + n, 300)).unwrap();
        }
        store.checkpoint().unwrap();
        assert_eq!(store.maintenance_status().unwrap().wal_bytes, 0);
    }
    store.put_document(&document(150, 300)).unwrap();
    drop(store);
    RustStore::check_integrity(&path).unwrap();
    assert_eq!(open(&path).scan_documents("events").unwrap().len(), 151);
}

#[test]
fn a_size_limit_bounds_the_fill() {
    let (_home, path) = database();
    let store = RustStore::new(&path, 32 * 1024).unwrap();
    store.configure_auto_checkpoint(AutoCheckpointPolicy::disabled()).unwrap();
    store.put_document(&document(0, 100)).unwrap();
    drop(store);
    assert!(std::fs::metadata(&path).unwrap().len() <= 32 * 1024);
}
