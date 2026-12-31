//! Checkpoint parts kept in object storage.
//!
//! A checkpoint is a small root over part files, and a part is written
//! once and never changed (see `parts`). That makes a part the thing to
//! keep in an object store: put once, read by range, deleted when no root
//! lists it.
//!
//! [`ObjectFileSystem`] sits under the store as its file system. To the
//! store a part is still a file in the database's directory:
//!
//! - when a part is made durable it is also put in the object store, and
//!   the sync does not return until it is there, so a root never names a
//!   part the object store lacks;
//! - a part that is not on the local disk is read from the object store,
//!   a block at a time, through a cache on the local disk that holds no
//!   more than its budget;
//! - removing a part removes it from the object store too.
//!
//! Everything that is not a part (the log, the roots, the manifests) lives
//! on the local file system. For another machine to read the database,
//! the writer *publishes* it: [`RustStore::publish`] puts a copy of those
//! files, as they stand at one commit, in the object store under numbered
//! names, and then moves a pointer object to the new number. A reader
//! ([`ObjectFileSystem::reader`]) fetches the files the pointer names into
//! a directory of its own and opens them there, reading parts from the
//! object store. It holds nothing the writer needs and puts and deletes
//! nothing, so any number of them can come and go.
//!
//! The publication before the newest is kept, and so are the parts it
//! lists, so a reader that opened one publication goes on working through
//! the next. After that it must open again.
//!
//! One process writes a database's objects at a time. A writer claims the
//! database ([`ObjectFileSystem::writer`]), and one that has been replaced
//! can change nothing its successor relies on: see `Fence`.

use crate::error::{OQLError, OQLResult};
use crate::simulation::filesystem::{FileHandle, FileOptions, FileSystem, MemoryMap};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{self, Read, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A place that keeps whole objects under names.
///
/// What the store needs of S3 and its like, and no more: an object is put
/// whole, read by range, listed and deleted. An implementation must make a
/// put all or nothing: a reader sees the old object or the new one.
pub trait ObjectStore: Send + Sync {
    /// Keep the `len` bytes `source` gives under `key`, in place of
    /// anything already there.
    fn put(&self, key: &str, source: &mut dyn Read, len: u64) -> io::Result<()>;

    /// Read the object's bytes from `offset` into `buffer`. Gives how many
    /// were read, which is fewer than the buffer holds only at the
    /// object's end. An object that is not there is `NotFound`.
    fn read_at(&self, key: &str, offset: u64, buffer: &mut [u8]) -> io::Result<usize>;

    /// The object's length, or `None` when it is not there.
    fn len(&self, key: &str) -> io::Result<Option<u64>>;

    /// Remove the object. One that is not there is not an error.
    fn delete(&self, key: &str) -> io::Result<()>;

    /// The keys that begin with `prefix`, in order.
    fn list(&self, prefix: &str) -> io::Result<Vec<String>>;

    /// A mark that is different for every object ever put under `key`,
    /// or `None` when nothing is there. Two reads that give the same mark
    /// saw the same object.
    fn version(&self, key: &str) -> io::Result<Option<String>>;

    /// Put as [`ObjectStore::put`] does, but only if what is under `key`
    /// is still what the caller last saw: nothing, for `None`, or the
    /// object with this mark. Gives the new object's mark, or `None` when
    /// something else was there and nothing was changed. The check and
    /// the put are one step: of two callers that saw the same thing, one
    /// succeeds.
    fn put_if(
        &self,
        key: &str,
        source: &mut dyn Read,
        len: u64,
        expected: Option<&str>,
    ) -> io::Result<Option<String>>;

    /// Remove the object only if it is still the one with this mark.
    /// Says whether it was removed.
    fn delete_if(&self, key: &str, expected: &str) -> io::Result<bool>;

    /// How many reads it is worth making at once. One, unless reading is
    /// a round trip to somewhere else, where several waits can be one.
    fn at_once(&self) -> usize {
        1
    }

    /// The whole of a small object and its mark, read together; or, given
    /// the mark the caller last saw, word that it is still that object.
    ///
    /// It is what following a pointer asks again and again. Made of the
    /// other reads it is four of them: the mark, the length, the bytes,
    /// and the mark once more to know the bytes are that object's. A
    /// store that is a request away answers it in one, and answers that
    /// nothing has changed without sending the object.
    fn whole(&self, key: &str, unless: Option<&str>) -> io::Result<Whole> {
        loop {
            let Some(mark) = self.version(key)? else {
                return Ok(Whole::Gone);
            };
            if unless == Some(mark.as_str()) {
                return Ok(Whole::Same);
            }
            let Some(len) = self.len(key)? else {
                continue;
            };
            let mut bytes = vec![0u8; len as usize];
            let mut read = 0;
            while read < bytes.len() {
                match self.read_at(key, read as u64, &mut bytes[read..])? {
                    0 => break,
                    count => read += count,
                }
            }
            bytes.truncate(read);
            // The mark is of what was read only if it has not moved.
            if self.version(key)?.as_deref() == Some(mark.as_str()) {
                return Ok(Whole::Is(bytes, mark));
            }
        }
    }
}

/// One that follows a database in an object store: it remembers the
/// pointer as it last read it, so that looking again, when nothing has
/// been published or claimed since, asks the store only whether the
/// pointer has moved.
#[derive(Default)]
pub struct Follower {
    known: Option<(Published, String)>,
    /// The pointer was read by `newest` and nothing has used that yet:
    /// the catching up that follows need not ask about it again.
    looked: bool,
    /// The last commit of each piece of shipped log read so far, by the
    /// piece's name: a piece with nothing new is not fetched again.
    ends: HashMap<String, u64>,
}

impl Follower {
    /// The newest publication of `database`, if it has been published.
    pub fn newest(&mut self, objects: &dyn ObjectStore, database: &str) -> io::Result<Option<Published>> {
        self.looked = false;
        self.known = Published::with_mark_unless(objects, database, self.known.as_ref())?;
        self.looked = true;
        Ok(self.known.as_ref().map(|(published, _)| published.clone()).filter(|published| published.number > 0))
    }

    /// Bring a read-only copy up to the last commit shipped to `objects`,
    /// as [`ObjectFileSystem::catch_up_reader`] does.
    ///
    /// When there is nothing new this is two requests: whether the
    /// pointer has moved, and the names of the pieces of log. Each new
    /// piece is one more, and the pointer is asked about once again
    /// before anything is applied. Straight after [`Follower::newest`]
    /// the pointer it read is used, which saves the first request.
    pub fn catch_up(
        &mut self,
        objects: &dyn ObjectStore,
        database: &str,
        store: &super::store::RustStore,
    ) -> OQLResult<u64> {
        let failed = |what: &str, error: io::Error| OQLError::storage_error(&format!("{what}: {error}"), None);
        let current_lsn = store.committed_lsn();
        if !std::mem::take(&mut self.looked) {
            self.known = Published::with_mark_unless(objects, database, self.known.as_ref())
                .map_err(|error| failed("read the pointer", error))?;
        }
        let Some((pointer, mark)) = &self.known else {
            return Ok(current_lsn);
        };
        if pointer.log_starts.iter().any(|start| start.after.is_none()) {
            return Ok(current_lsn);
        }
        let frames = shipped_frames(objects, database, &pointer.log_starts, current_lsn, Some(&mut self.ends))
            .map_err(|error| failed("read WAL chunks", error))?;
        let mut next = current_lsn + 1;
        let mut bytes = Vec::new();
        while let Some((_, frame)) = frames.get(&next) {
            bytes.extend_from_slice(frame);
            next += 1;
        }
        if bytes.is_empty() {
            return Ok(current_lsn);
        }
        // Which pieces count was read off the pointer. If it moved while
        // they were read, a writer may have taken over and what counts is
        // no longer that: nothing is applied, and the next look reads the
        // pointer afresh.
        let unmoved = objects
            .whole(&Published::pointer(database), Some(mark.as_str()))
            .map_err(|error| failed("read the pointer", error))?;
        if unmoved != Whole::Same {
            self.known = None;
            return Ok(current_lsn);
        }
        store.apply_wal_chunk(&bytes)
    }
}

/// What reading a whole object found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Whole {
    /// Nothing is there.
    Gone,
    /// It is still the object with the mark the caller gave.
    Same,
    /// Its bytes and its mark.
    Is(Vec<u8>, String),
}

fn not_found(key: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("no object named '{key}'"))
}

/// An object store that is a directory: one file for each object.
///
/// It is what the tests and a single machine use, and it serves any object
/// store that is mounted as a directory.
pub struct DirectoryObjectStore {
    directory: PathBuf,
    next_temporary: AtomicU64,
}

impl DirectoryObjectStore {
    pub fn new(directory: impl Into<PathBuf>) -> io::Result<Self> {
        let directory = directory.into();
        std::fs::create_dir_all(&directory)?;
        Ok(Self {
            directory,
            next_temporary: AtomicU64::new(0),
        })
    }

    /// Hold the directory's lock while `work` runs, so that a check and
    /// the change that depends on it are one step for every process that
    /// uses this directory.
    fn locked<T>(&self, work: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let lock = self.directory.join(LOCK);
        let started = std::time::Instant::now();
        loop {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if started.elapsed() > std::time::Duration::from_secs(10) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{} is held; remove it if no process is using the directory", lock.display()),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => return Err(error),
            }
        }
        let outcome = work();
        let _ = std::fs::remove_file(&lock);
        outcome
    }

    /// The mark of the file at `path`: its length, when it was written
    /// and, where there is one, the number the file system knows it by. A
    /// put makes a new file, so all three change.
    fn mark(path: &Path) -> io::Result<Option<String>> {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let written = metadata
            .modified()
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        #[cfg(unix)]
        let number = std::os::unix::fs::MetadataExt::ino(&metadata);
        #[cfg(not(unix))]
        let number = 0u64;
        Ok(Some(format!("{}-{written}-{number}", metadata.len())))
    }

    fn path(&self, key: &str) -> io::Result<PathBuf> {
        // A key is a file name. Anything that could leave the directory
        // is refused.
        if key.is_empty() || key.contains(['/', '\\']) || key == "." || key == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{key}' is not a name an object can have here"),
            ));
        }
        Ok(self.directory.join(key))
    }
}

/// What a put in progress is called until it is whole.
const TEMPORARY: &str = ".putting.";

/// The file that is held while a check and a change are made together.
const LOCK: &str = ".lock";

impl ObjectStore for DirectoryObjectStore {
    fn put(&self, key: &str, source: &mut dyn Read, len: u64) -> io::Result<()> {
        let path = self.path(key)?;
        let temporary = self.directory.join(format!(
            "{TEMPORARY}{}.{}",
            std::process::id(),
            self.next_temporary.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| {
            let mut file = std::fs::File::create(&temporary)?;
            let copied = io::copy(&mut source.take(len), &mut file)?;
            if copied != len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("'{key}' was to be {len} bytes and {copied} were given"),
                ));
            }
            file.sync_all()?;
            std::fs::rename(&temporary, &path)?;
            // The name is not durable until its directory is.
            if let Ok(directory) = std::fs::File::open(&self.directory) {
                let _ = directory.sync_all();
            }
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        written
    }

    fn read_at(&self, key: &str, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        use std::io::Seek;
        let mut file = std::fs::File::open(self.path(key)?).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => not_found(key),
            _ => error,
        })?;
        file.seek(SeekFrom::Start(offset))?;
        let mut read = 0;
        while read < buffer.len() {
            match file.read(&mut buffer[read..]) {
                Ok(0) => break,
                Ok(count) => read += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(read)
    }

    fn len(&self, key: &str) -> io::Result<Option<u64>> {
        match std::fs::metadata(self.path(key)?) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        match std::fs::remove_file(self.path(key)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
        let mut keys = Vec::new();
        for entry in std::fs::read_dir(&self.directory)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(prefix) && !name.starts_with(TEMPORARY) && name != LOCK {
                keys.push(name.to_string());
            }
        }
        keys.sort();
        Ok(keys)
    }

    fn version(&self, key: &str) -> io::Result<Option<String>> {
        Self::mark(&self.path(key)?)
    }

    fn put_if(
        &self,
        key: &str,
        source: &mut dyn Read,
        len: u64,
        expected: Option<&str>,
    ) -> io::Result<Option<String>> {
        let path = self.path(key)?;
        self.locked(|| {
            if Self::mark(&path)?.as_deref() != expected {
                return Ok(None);
            }
            self.put(key, source, len)?;
            Self::mark(&path)
        })
    }

    fn delete_if(&self, key: &str, expected: &str) -> io::Result<bool> {
        let path = self.path(key)?;
        self.locked(|| {
            if Self::mark(&path)?.as_deref() != Some(expected) {
                return Ok(false);
            }
            std::fs::remove_file(&path)?;
            Ok(true)
        })
    }
}

/// An object store held in memory, which counts what is asked of it and
/// can be told to fail. For tests.
#[derive(Default)]
pub struct MemoryObjectStore {
    objects: Mutex<BTreeMap<String, (Arc<Vec<u8>>, u64)>>,
    /// The mark the next object put will have.
    next_mark: AtomicU64,
    puts: AtomicU64,
    reads: AtomicU64,
    bytes_read: AtomicU64,
    failing: AtomicBool,
}

impl MemoryObjectStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many objects have been put.
    pub fn puts(&self) -> u64 {
        self.puts.load(Ordering::Relaxed)
    }

    /// How many ranges have been read.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// How many bytes those reads gave.
    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    /// Make every call fail, or stop doing so.
    pub fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::Relaxed);
    }

    fn check(&self) -> io::Result<()> {
        if self.failing.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Other, "the object store is unreachable"));
        }
        Ok(())
    }
}

impl ObjectStore for MemoryObjectStore {
    fn put(&self, key: &str, source: &mut dyn Read, len: u64) -> io::Result<()> {
        self.check()?;
        let mut bytes = Vec::with_capacity(len as usize);
        source.take(len).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "a put was given too few bytes"));
        }
        let mark = self.next_mark.fetch_add(1, Ordering::Relaxed) + 1;
        self.objects.lock().unwrap().insert(key.to_string(), (Arc::new(bytes), mark));
        self.puts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn read_at(&self, key: &str, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        let (object, _) = self.objects.lock().unwrap().get(key).cloned().ok_or_else(|| not_found(key))?;
        let from = (offset as usize).min(object.len());
        let count = buffer.len().min(object.len() - from);
        buffer[..count].copy_from_slice(&object[from..from + count]);
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
        Ok(count)
    }

    fn len(&self, key: &str) -> io::Result<Option<u64>> {
        self.check()?;
        Ok(self.objects.lock().unwrap().get(key).map(|(object, _)| object.len() as u64))
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.check()?;
        self.objects.lock().unwrap().remove(key);
        Ok(())
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
        self.check()?;
        Ok(self
            .objects
            .lock()
            .unwrap()
            .keys()
            .filter(|key| key.starts_with(prefix))
            .cloned()
            .collect())
    }

    fn version(&self, key: &str) -> io::Result<Option<String>> {
        self.check()?;
        Ok(self.objects.lock().unwrap().get(key).map(|(_, mark)| mark.to_string()))
    }

    fn put_if(
        &self,
        key: &str,
        source: &mut dyn Read,
        len: u64,
        expected: Option<&str>,
    ) -> io::Result<Option<String>> {
        self.check()?;
        let mut bytes = Vec::with_capacity(len as usize);
        source.take(len).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "a put was given too few bytes"));
        }
        let mut objects = self.objects.lock().unwrap();
        if objects.get(key).map(|(_, mark)| mark.to_string()).as_deref() != expected {
            return Ok(None);
        }
        let mark = self.next_mark.fetch_add(1, Ordering::Relaxed) + 1;
        objects.insert(key.to_string(), (Arc::new(bytes), mark));
        self.puts.fetch_add(1, Ordering::Relaxed);
        Ok(Some(mark.to_string()))
    }

    fn delete_if(&self, key: &str, expected: &str) -> io::Result<bool> {
        self.check()?;
        let mut objects = self.objects.lock().unwrap();
        if objects.get(key).map(|(_, mark)| mark.to_string()).as_deref() != Some(expected) {
            return Ok(false);
        }
        objects.remove(key);
        Ok(true)
    }
}

/// How much of a part is fetched and kept at a time.
const BLOCK: u64 = 1 << 20;

/// What a cached block's file is called: the part's name, this, and the
/// block's number.
const CACHED: &str = ".cached.";

/// What follows a block's bytes in its file: a checksum of them.
const SUM: usize = 4;

/// When a part is read in order, how many blocks past the one asked for
/// are fetched with it.
const AHEAD: u64 = 4;

/// The most blocks fetched with one request, and at one time for one read.
const RUN: u64 = 8;
const TOGETHER: usize = 64;

/// Blocks of parts fetched from the object store, kept as files on the
/// local disk up to a budget.
///
/// A block not read since it was last passed over is the one dropped: a
/// read sets a mark and costs no more than that, and making room passes
/// over the marked blocks once, clearing the marks, before it drops one.
struct BlockCache {
    local: Arc<dyn FileSystem>,
    directory: PathBuf,
    budget: u64,
    held: Mutex<Held>,
}

/// One block kept.
struct Kept {
    /// Its open file. A block found on the disk when the cache was made is
    /// not opened until it is read.
    file: Option<Arc<dyn FileHandle>>,
    len: u64,
    /// Read since making room last passed over it.
    read: bool,
    /// Its bytes are known to be the ones that were fetched: it was kept
    /// in this run, or was found on the disk and has since been summed.
    sound: bool,
}

#[derive(Default)]
struct Held {
    blocks: HashMap<(String, u64), Kept>,
    /// The order making room goes in: the next to be looked at first.
    order: VecDeque<(String, u64)>,
    bytes: u64,
}

impl Held {
    /// Drop blocks until what is held fits, and give the ones dropped.
    fn fit(&mut self, budget: u64) -> Vec<(String, u64)> {
        let mut dropped = Vec::new();
        while self.bytes > budget {
            let Some(next) = self.order.pop_front() else { break };
            match self.blocks.get_mut(&next) {
                // Read since last time: it is passed over once.
                Some(kept) if kept.read => {
                    kept.read = false;
                    self.order.push_back(next);
                }
                Some(_) => {
                    if let Some(kept) = self.blocks.remove(&next) {
                        self.bytes -= kept.len;
                    }
                    dropped.push(next);
                }
                None => {}
            }
        }
        dropped
    }
}

impl BlockCache {
    fn path(&self, key: &str, block: u64) -> PathBuf {
        self.directory.join(format!("{key}{CACHED}{block}"))
    }

    /// Whether a block is kept, without counting as a read of it.
    fn has(&self, key: &str, block: u64) -> bool {
        self.held.lock().unwrap().blocks.contains_key(&(key.to_string(), block))
    }

    /// How many blocks the budget has room for.
    fn room(&self) -> u64 {
        self.budget / BLOCK
    }

    fn get(&self, key: &str, block: u64) -> Option<Arc<dyn FileHandle>> {
        let name = (key.to_string(), block);
        let (file, len, sound) = {
            let mut held = self.held.lock().unwrap();
            let kept = held.blocks.get_mut(&name)?;
            kept.read = true;
            (kept.file.clone(), kept.len, kept.sound)
        };
        if let (Some(file), true) = (&file, sound) {
            return Some(file.clone());
        }
        // A block from an earlier run. Its file was not synced, so a crash
        // may have left it short or empty under its name: it is summed
        // before it is believed, once.
        let opened = file.or_else(|| {
            let options = FileOptions {
                read: true,
                write: false,
                create: false,
                truncate: false,
                append: false,
            };
            self.local.open_with_options(&self.path(key, block), &options).ok().map(Arc::from)
        });
        let whole = opened.as_ref().and_then(|file| {
            let mut bytes = vec![0u8; len as usize + SUM];
            let mut done = 0;
            while done < bytes.len() {
                match file.read_at(&mut bytes[done..], done as u64) {
                    Ok(count) if count > 0 => done += count,
                    _ => return None,
                }
            }
            let (block, sum) = bytes.split_at(len as usize);
            (crc32fast::hash(block).to_le_bytes() == sum).then_some(())
        });
        let mut held = self.held.lock().unwrap();
        match (opened, whole) {
            (Some(file), Some(())) => {
                if let Some(kept) = held.blocks.get_mut(&name) {
                    kept.file = Some(file.clone());
                    kept.sound = true;
                }
                Some(file)
            }
            _ => {
                if let Some(kept) = held.blocks.remove(&name) {
                    held.bytes -= kept.len;
                    held.order.retain(|other| *other != name);
                }
                drop(held);
                let _ = self.local.remove(&self.path(key, block));
                None
            }
        }
    }

    /// Keep a block. A cache that cannot write to its disk keeps nothing
    /// and says nothing: the bytes were read, and will be read again.
    fn keep(&self, key: &str, block: u64, bytes: &[u8]) {
        if bytes.len() as u64 > self.budget {
            return;
        }
        let path = self.path(key, block);
        let options = FileOptions {
            read: true,
            write: true,
            create: true,
            truncate: true,
            append: false,
        };
        let Ok(mut file) = self.local.open_with_options(&path, &options) else {
            return;
        };
        let sum = crc32fast::hash(bytes).to_le_bytes();
        for part in [bytes, &sum[..]] {
            let mut done = 0;
            while done < part.len() {
                match file.write(&part[done..]) {
                    Ok(count) if count > 0 => done += count,
                    _ => {
                        let _ = self.local.remove(&path);
                        return;
                    }
                }
            }
        }
        let _ = file.flush();

        let dropped = {
            let mut held = self.held.lock().unwrap();
            let name = (key.to_string(), block);
            let kept = Kept {
                file: Some(Arc::from(file)),
                len: bytes.len() as u64,
                read: false,
                sound: true,
            };
            match held.blocks.insert(name.clone(), kept) {
                Some(before) => held.bytes -= before.len,
                None => held.order.push_back(name),
            }
            held.bytes += bytes.len() as u64;
            held.fit(self.budget)
        };
        for (key, block) in dropped {
            let _ = self.local.remove(&self.path(&key, block));
        }
    }

    /// Drop every block of one part.
    fn forget(&self, key: &str) {
        let dropped: Vec<_> = {
            let mut held = self.held.lock().unwrap();
            let names: Vec<_> = held.blocks.keys().filter(|(other, _)| other == key).cloned().collect();
            for name in &names {
                if let Some(kept) = held.blocks.remove(name) {
                    held.bytes -= kept.len;
                }
            }
            held.order.retain(|(other, _)| other != key);
            names
        };
        for (key, block) in dropped {
            let _ = self.local.remove(&self.path(&key, block));
        }
    }

    fn bytes(&self) -> u64 {
        self.held.lock().unwrap().bytes
    }
}

/// A cache of parts read from an object store, kept in a directory.
///
/// A file system makes one of its own unless it is given one. Giving the
/// same one to each copy a reader opens lets a newer publication read the
/// parts an older one already fetched: a part is put once and never
/// changed, so what was cached for it stays true.
#[derive(Clone)]
pub struct PartCache(Arc<BlockCache>);

impl PartCache {
    /// A cache in `directory` on `local` that holds at most `bytes`.
    ///
    /// The blocks an earlier run left there are kept, so that a node
    /// started again does not fetch again what it had: a part put by a
    /// writer with a claim is named with that writer's number and is never
    /// put again under the name, so a block of it is true for as long as
    /// the name is. Each is summed the first time it is read, since a
    /// crash may have left its file short. Blocks of a part put without a
    /// claim, whose name can be put again, are dropped as they always
    /// were, and so is anything over the budget.
    pub fn new(local: Arc<dyn FileSystem>, directory: impl Into<PathBuf>, bytes: u64) -> io::Result<Self> {
        let directory = directory.into();
        local.create_dir_all(&directory)?;
        let mut held = Held::default();
        let mut found = local.list_dir(&directory)?;
        found.sort();
        for path in found {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some((key, block)) = name.rsplit_once(CACHED) else {
                continue;
            };
            let size = local.file_size(&path).unwrap_or(0);
            let known = key.contains('~') && size > SUM as u64 && size <= BLOCK + SUM as u64;
            match (known, block.parse::<u64>()) {
                (true, Ok(block)) => {
                    let len = size - SUM as u64;
                    held.blocks.insert(
                        (key.to_string(), block),
                        Kept {
                            file: None,
                            len,
                            read: false,
                            sound: false,
                        },
                    );
                    held.order.push_back((key.to_string(), block));
                    held.bytes += len;
                }
                _ => {
                    let _ = local.remove(&path);
                }
            }
        }
        for (key, block) in held.fit(bytes) {
            let _ = local.remove(&directory.join(format!("{key}{CACHED}{block}")));
        }
        Ok(Self(Arc::new(BlockCache {
            local,
            directory,
            budget: bytes,
            held: Mutex::new(held),
        })))
    }

    /// How many bytes it holds.
    pub fn bytes(&self) -> u64 {
        self.0.bytes()
    }
}

/// The name of the part a path is, when it is one in `directory`.
fn part_key(directory: &Path, path: &Path) -> Option<String> {
    if path.parent() != Some(directory) {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let (_, number) = name.rsplit_once(".part.")?;
    (!number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())).then(|| name.to_string())
}

fn read_only() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "a part read from the object store is not written to")
}

/// A part that is not on the local disk, read from the object store
/// through the block cache.
struct RemotePart {
    key: String,
    len: u64,
    objects: Arc<dyn ObjectStore>,
    cache: Arc<BlockCache>,
    position: u64,
    /// The block after the last one read, to tell a part read in order.
    next: AtomicU64,
}

impl RemotePart {
    /// The bytes of `count` blocks from `first`, in one read.
    fn fetch(&self, first: u64, count: u64) -> io::Result<Vec<u8>> {
        let start = first * BLOCK;
        let mut bytes = vec![0u8; (count * BLOCK).min(self.len - start) as usize];
        let mut fetched = 0;
        while fetched < bytes.len() {
            let got = self.objects.read_at(&self.key, start + fetched as u64, &mut bytes[fetched..])?;
            if got == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("'{}' is shorter in the object store than it was", self.key),
                ));
            }
            fetched += got;
        }
        Ok(bytes)
    }

    /// Fetch the blocks of a read that are not kept, together: blocks
    /// next to one another with one request, and several requests at once
    /// where the object store takes them. A read of many blocks, or of a
    /// part in order, is then a few round trips and not one for each
    /// block.
    ///
    /// What is fetched is kept, in order and by this thread, and the read
    /// then finds it. A fetch that fails here is left to the read itself,
    /// which fetches what it must have and says what went wrong.
    fn fetch_together(&self, first: u64, last: u64) {
        // No more than the cache can hold beside the block being read.
        let room = self.cache.room().saturating_sub(1).min(TOGETHER as u64);
        if room < 2 {
            return;
        }
        let missing: Vec<u64> = (first..=last)
            .filter(|block| !self.cache.has(&self.key, *block))
            .take(room as usize)
            .collect();
        if missing.len() < 2 {
            return;
        }
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for block in missing {
            match runs.last_mut() {
                Some((start, count)) if *start + *count == block && *count < RUN => *count += 1,
                _ => runs.push((block, 1)),
            }
        }
        let at_once = self.objects.at_once().max(1);
        let mut fetched: Vec<Option<Vec<u8>>> = Vec::with_capacity(runs.len());
        for group in runs.chunks(at_once) {
            match group {
                [(start, count)] => fetched.push(self.fetch(*start, *count).ok()),
                _ => std::thread::scope(|scope| {
                    let asked: Vec<_> = group
                        .iter()
                        .map(|(start, count)| scope.spawn(move || self.fetch(*start, *count).ok()))
                        .collect();
                    for one in asked {
                        fetched.push(one.join().ok().flatten());
                    }
                }),
            }
        }
        for ((start, _), bytes) in runs.iter().zip(fetched) {
            let Some(bytes) = bytes else { continue };
            for (index, block) in bytes.chunks(BLOCK as usize).enumerate() {
                self.cache.keep(&self.key, start + index as u64, block);
            }
        }
    }

    /// Read from one block, fetching it if it is not kept.
    fn read_block(&self, block: u64, within: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(file) = self.cache.get(&self.key, block) {
            let mut done = 0;
            while done < buffer.len() {
                match file.read_at(&mut buffer[done..], within + done as u64) {
                    Ok(0) => break,
                    Ok(count) => done += count,
                    // A cached block that will not read is fetched again.
                    Err(_) => {
                        done = 0;
                        break;
                    }
                }
            }
            if done == buffer.len() {
                return Ok(done);
            }
        }
        let bytes = self.fetch(block, 1)?;
        let count = buffer.len().min(bytes.len() - within as usize);
        buffer[..count].copy_from_slice(&bytes[within as usize..within as usize + count]);
        self.cache.keep(&self.key, block, &bytes);
        Ok(count)
    }
}

impl FileHandle for RemotePart {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.read_at(buf, self.position)?;
        self.position += count as u64;
        Ok(count)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if !buf.is_empty() && offset < self.len {
            let end = (offset + buf.len() as u64).min(self.len);
            let (first, last) = (offset / BLOCK, (end - 1) / BLOCK);
            // A read that begins where the last one ended is a part being
            // read in order, and the blocks after it are wanted next. They
            // are fetched when the one just after is not yet kept, so a
            // few at a time and not one more with every read.
            let in_order = self.next.swap(last + 1, Ordering::Relaxed) == first;
            let ahead = if in_order && !self.cache.has(&self.key, last + 1) { AHEAD } else { 0 };
            self.fetch_together(first, (last + ahead).min((self.len - 1) / BLOCK));
        }
        let mut done = 0;
        while done < buf.len() && offset + (done as u64) < self.len {
            let at = offset + done as u64;
            let (block, within) = (at / BLOCK, at % BLOCK);
            let room = ((BLOCK - within).min(self.len - at) as usize).min(buf.len() - done);
            let count = self.read_block(block, within, &mut buf[done..done + room])?;
            if count == 0 {
                break;
            }
            done += count;
        }
        Ok(done)
    }

    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(read_only())
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> io::Result<usize> {
        Err(read_only())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        };
        self.position =
            target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start of a part"))?;
        Ok(self.position)
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.len)
    }

    fn set_len(&mut self, _len: u64) -> io::Result<()> {
        Err(read_only())
    }
}

/// Open a file to read it by position, leaving alone any cursor another
/// handle on it has. The log is read this way while it is being appended
/// to. (The simulated file system keeps one cursor for a file, and its
/// plain `open` sets that cursor back to the start.)
fn open_to_read(filesystem: &dyn FileSystem, path: &Path) -> io::Result<Box<dyn FileHandle>> {
    filesystem.open_with_options(path, &FileOptions::default())
}

/// A file's bytes from its start, for a put.
struct FromStart<'a> {
    file: &'a dyn FileHandle,
    at: u64,
}

impl Read for FromStart<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read_at(buffer, self.at)?;
        self.at += count as u64;
        Ok(count)
    }
}

/// A writer's claim on a database.
///
/// One process may write a database's objects at a time. A writer claims
/// the database by writing its number, one more than the last writer's,
/// into the pointer object, on the condition that the pointer is still as
/// it read it; of two that try together one succeeds. From then on every
/// change it makes to the object store is on the condition that the
/// object is as this writer last left it, and the parts it puts carry its
/// number in their names. So a writer that has been replaced and does not
/// know it cannot change the pointer, cannot overwrite or delete what its
/// successor put, and is told so the first time it tries.
struct Fence {
    database: String,
    /// This writer's number.
    writer: u64,
    /// The number of the first writer in this writer's line. Parts put by
    /// a writer before it are this line's only where a publication this
    /// line began from lists them.
    first: u64,
    /// The number of the newest publication when this writer claimed.
    claimed_at: u64,
    /// The name of this writer's directory, which the pointer holds it by.
    holder: String,
    /// The pointer's mark as this writer last wrote it.
    pointer: Mutex<String>,
    /// Where the writers that took the database over begin in the shipped
    /// log, as the pointer had it when this writer claimed. Every
    /// publication carries it on.
    log_starts: Vec<LogStart>,
    /// Set once the object store has shown that another writer has taken
    /// the database. Nothing more is written.
    lost: AtomicBool,
    /// What this writer last said of itself in the pointer: see
    /// [`ObjectFileSystem::renew_lease`]. Every publication carries it on.
    lease: Mutex<Lease>,
    /// The pieces of log this writer has shipped and not yet deleted:
    /// the last commit of each, by its first.
    shipped: Mutex<BTreeMap<u64, u64>>,
    /// Whether this writer has shipped a piece and seen, after, that the
    /// pointer was still its own. The first piece is checked so; the
    /// rest need not be.
    begun: AtomicBool,
}

/// What a writer says of itself in the pointer, again and again, so that
/// a standby can tell it is alive and a client can find it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Lease {
    beat: u64,
    address: String,
    lease_ms: u64,
}

impl Fence {
    fn taken(&self) -> io::Error {
        self.lost.store(true, Ordering::Release);
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("another writer has taken over '{}'; this one has stopped writing to the object store", self.database),
        )
    }

    fn held(&self) -> io::Result<()> {
        match self.lost.load(Ordering::Acquire) {
            true => Err(self.taken()),
            false => Ok(()),
        }
    }
}

/// The object each part is kept as, by the part's file name, with the
/// object's mark where the holder is a writer.
type Parts = Arc<Mutex<HashMap<String, (String, Option<String>)>>>;

/// An object that was a part until the store removed the part, kept for
/// the readers of a publication that may list it. It is the object that
/// waits, not the part's name: a part of the same name may be made again.
struct Retired {
    object: String,
    /// Its mark, where the holder is a writer with a claim.
    mark: Option<String>,
    /// The number of the newest publication when it was removed.
    when: u64,
}

type RetiredObjects = Arc<Mutex<Vec<Retired>>>;

/// The prefix of WAL chunks kept for `database`.
fn wal_chunk_prefix(database: &str) -> String {
    format!("{database}.walchunk.")
}

/// The object the piece of `writer`'s log that begins at commit
/// `first_lsn` is kept as.
///
/// The name says where the piece begins and not where it ends, so that
/// the name of a writer's next piece is known before it is written: one
/// more than the last commit it shipped. A writer puts a piece only if
/// nothing is there under its name, and a writer taking over puts an
/// empty object under the name of the old writer's next piece. Whichever
/// of the two is first is the one there, so the old writer either
/// shipped the piece before it was replaced or is told it was replaced,
/// by the one request that ships it.
fn wal_chunk_key(database: &str, writer: u64, first_lsn: u64) -> String {
    format!("{database}.walchunk.{writer:016x}.{first_lsn:016x}")
}

/// The writer and first commit a piece of log is named for, and its last
/// commit where the name gives it: pieces shipped before a name said only
/// where one begins were named `first-last`.
fn parse_wal_chunk_key(database: &str, key: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = key.strip_prefix(&wal_chunk_prefix(database))?;
    let (writer, range) = rest.split_once('.')?;
    let writer = u64::from_str_radix(writer, 16).ok()?;
    match range.split_once('-') {
        Some((first, last)) => Some((
            writer,
            u64::from_str_radix(first, 16).ok()?,
            Some(u64::from_str_radix(last, 16).ok()?),
        )),
        None => Some((writer, u64::from_str_radix(range, 16).ok()?, None)),
    }
}

/// The pieces of log among `keys` that hold nothing after commit
/// `through`, by what their names say: a piece named with its last
/// commit, and a piece followed by another of the same writer that
/// begins at or before the commit after `through`. A writer's last piece
/// named only for where it begins may hold anything, and is not one.
fn pieces_ended_by(database: &str, keys: &[String], through: u64) -> HashSet<String> {
    let mut by_writer: HashMap<u64, Vec<(u64, &String)>> = HashMap::new();
    let mut ended = HashSet::new();
    for key in keys {
        match parse_wal_chunk_key(database, key) {
            Some((_, _, Some(last))) if last <= through => {
                ended.insert(key.clone());
            }
            Some((writer, first, None)) => by_writer.entry(writer).or_default().push((first, key)),
            _ => {}
        }
    }
    for pieces in by_writer.values_mut() {
        pieces.sort();
        for pair in pieces.windows(2) {
            if pair[1].0 <= through.saturating_add(1) {
                ended.insert(pair[0].1.clone());
            }
        }
    }
    ended
}

fn read_whole_object(objects: &dyn ObjectStore, key: &str) -> io::Result<Vec<u8>> {
    match objects.whole(key, None)? {
        Whole::Is(bytes, _) => Ok(bytes),
        Whole::Gone | Whole::Same => Err(not_found(key)),
    }
}

/// The frames of the shipped log after commit `after` that count, by
/// commit number: each frame's bytes, from the chunks in `objects`.
///
/// A frame counts when its chunk's writer had not been replaced by the
/// time of that commit (see [`LogStart`]). Where two writers shipped the
/// same commit and both count, they are the same commit, one shipped
/// again by the writer that took it over, and the later writer's is kept.
///
/// `ends` is what a caller that looks again and again remembers between
/// looks: the last commit of each piece it has read, by the piece's name,
/// so that a piece with nothing new is not fetched again to find that
/// out.
fn shipped_frames(
    objects: &dyn ObjectStore,
    database: &str,
    starts: &[LogStart],
    after: u64,
    mut ends: Option<&mut HashMap<String, u64>>,
) -> io::Result<BTreeMap<u64, (u64, Vec<u8>)>> {
    let mut frames: BTreeMap<u64, (u64, Vec<u8>)> = BTreeMap::new();
    let keys = objects.list(&wal_chunk_prefix(database))?;
    let ended = pieces_ended_by(database, &keys, after);
    if let Some(ends) = ends.as_deref_mut() {
        ends.retain(|key, _| keys.contains(key));
    }
    for key in keys {
        let Some((writer, _, _)) = parse_wal_chunk_key(database, &key) else {
            continue;
        };
        if ended.contains(&key) || ends.as_deref().is_some_and(|ends| ends.get(&key).is_some_and(|last| *last <= after))
        {
            continue;
        }
        let bound = log_bound(starts, writer);
        let bytes = match read_whole_object(objects, &key) {
            Ok(bytes) => bytes,
            // Deleted since it was listed: a publication has covered it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        // An empty piece is where a writer that took over closed the log
        // of the writer before it: see `close_log`.
        let scanned = match bytes.is_empty() {
            true => Vec::new(),
            false => super::store::scan_wal_frames_in_bytes(&bytes, Path::new(&key))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?,
        };
        if let Some(ends) = ends.as_deref_mut() {
            ends.insert(key.clone(), scanned.last().map_or(0, |(lsn, _, _)| *lsn));
        }
        for (lsn, start, end) in scanned {
            if lsn <= after || bound.is_some_and(|bound| lsn > bound) {
                continue;
            }
            if frames.get(&lsn).is_none_or(|(by, _)| *by < writer) {
                frames.insert(lsn, (writer, bytes[start..end].to_vec()));
            }
        }
    }
    Ok(frames)
}

/// Close the log of a writer that is being replaced, after commit
/// `last`: put an empty object under the name its next piece would have.
///
/// `Ok(true)` when the log is closed there, by this or by an earlier try.
/// `Ok(false)` when the writer shipped that piece first: it is to be
/// replayed, and the log closed after it.
fn close_log(objects: &dyn ObjectStore, database: &str, writer: u64, last: u64) -> io::Result<bool> {
    let key = wal_chunk_key(database, writer, last.saturating_add(1));
    if objects.put_if(&key, &mut &b""[..], 0, None)?.is_some() {
        return Ok(true);
    }
    Ok(read_whole_object(objects, &key)?.is_empty())
}

/// The writers whose logs a writer claiming after `last` closes: `last`,
/// and below it for as long as the one above was a take-over that never
/// finished. Such a take-over shipped nothing and closed nothing, so the
/// writer it meant to replace may still be shipping.
fn writers_to_close(last: u64, starts: &[LogStart]) -> Vec<u64> {
    let unfinished = |writer: u64| starts.iter().any(|start| start.writer == writer && start.after.is_none());
    let mut closing = Vec::new();
    let mut writer = last;
    while writer > 0 {
        closing.push(writer);
        if !unfinished(writer) {
            break;
        }
        writer -= 1;
    }
    closing
}

/// Bring the log in `directory` up to the last commit shipped to
/// `objects`, and give that commit's number.
///
/// The log there is the one fetched with the publication. The shipped
/// frames that follow it are appended, in order and without a gap. Doing
/// it again, after a crash part way, carries on from what is there.
fn replay_wal_chunks(
    local: &dyn FileSystem,
    objects: &dyn ObjectStore,
    directory: &Path,
    database: &str,
    committed_lsn: u64,
    starts: &[LogStart],
) -> io::Result<u64> {
    let wal_path = directory.join(database);
    // The log fetched with the publication is kept: it holds the commits
    // made since the publication's checkpoint. To this file system
    // `create` means a new, empty file, so it is asked for only when
    // there is no log.
    let mut wal = local.open_with_options(
        &wal_path,
        &FileOptions {
            read: true,
            write: true,
            create: !local.exists(&wal_path),
            append: false,
            truncate: false,
        },
    )?;
    let existing = super::store::scan_wal_frames_in_file(wal.as_mut(), &wal_path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let mut local_last_lsn = existing
        .last()
        .map(|(lsn, _, _)| *lsn)
        .unwrap_or(0)
        .max(committed_lsn);
    let local_end = existing.last().map(|(_, _, end)| *end).unwrap_or(0);
    wal.set_len(local_end)?;
    wal.seek(SeekFrom::Start(local_end))?;

    let frames = shipped_frames(objects, database, starts, local_last_lsn, None)?;
    while let Some((_, bytes)) = frames.get(&(local_last_lsn + 1)) {
        let mut written = 0;
        while written < bytes.len() {
            let count = wal.write(&bytes[written..])?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "replayed WAL chunk could not be written",
                ));
            }
            written += count;
        }
        local_last_lsn += 1;
    }
    wal.flush()?;
    wal.sync()?;
    Ok(local_last_lsn)
}

/// The object a part put by writer `writer` is kept as.
fn part_object(name: &str, writer: u64) -> String {
    format!("{name}~{writer}")
}

/// A part being written on the local disk, put in the object store when
/// it is made durable.
struct PartUpload {
    file: Box<dyn FileHandle>,
    path: PathBuf,
    name: String,
    local: Arc<dyn FileSystem>,
    objects: Arc<dyn ObjectStore>,
    fence: Option<Arc<Fence>>,
    parts: Parts,
    retired: RetiredObjects,
    published: Arc<AtomicU64>,
}

impl FileHandle for PartUpload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.file.read_at(buf, offset)
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        self.file.write_at(buf, offset)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }

    /// Durable means on the local disk and in the object store. A part is
    /// synced once, when it is finished, and a root is only written after.
    fn sync(&self) -> io::Result<()> {
        self.file.sync()?;
        // The handle that wrote the part may not be one that reads.
        let written = open_to_read(self.local.as_ref(), &self.path)?;
        let len = written.size()?;
        let mut source = FromStart {
            file: written.as_ref(),
            at: 0,
        };
        let Some(fence) = &self.fence else {
            self.objects.put(&self.name, &mut source, len)?;
            // The object is the part again, and no longer waits to go.
            self.retired.lock().unwrap().retain(|retired| retired.object != self.name);
            return Ok(());
        };
        fence.held()?;
        let key = part_object(&self.name, fence.writer);
        let before = self.parts.lock().unwrap().get(&self.name).cloned();
        // The object is this writer's own name for the part, so nothing
        // is there unless this writer put it: as the part, or as a part
        // since removed and waiting to go. Either way it is as this
        // writer left it.
        let waiting = {
            let retired = self.retired.lock().unwrap();
            retired.iter().find(|retired| retired.object == key).and_then(|retired| retired.mark.clone())
        };
        let expected = match &before {
            Some((object, mark)) if *object == key => mark.clone(),
            _ => waiting,
        };
        let Some(mark) = self.objects.put_if(&key, &mut source, len, expected.as_deref())? else {
            return Err(fence.taken());
        };
        self.retired.lock().unwrap().retain(|retired| retired.object != key);
        self.parts.lock().unwrap().insert(self.name.clone(), (key.clone(), Some(mark)));
        // The same part under an earlier writer's name is no longer the
        // part. A publication may list it, so it waits like any other.
        if let Some((object, mark)) = before {
            if object != key {
                let when = self.published.load(Ordering::Acquire);
                match (when, &mark) {
                    (0, Some(mark)) => {
                        let _ = self.objects.delete_if(&object, mark);
                    }
                    (0, None) => {}
                    _ => self.retired.lock().unwrap().push(Retired { object, mark, when }),
                }
            }
        }
        Ok(())
    }

    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }

    fn position(&self) -> u64 {
        self.file.position()
    }

    fn size(&self) -> io::Result<u64> {
        self.file.size()
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
}

/// A file system whose checkpoint parts are also kept in an object store.
///
/// It is for one database: the one whose files are in `directory`. Give
/// it to the store as its file system.
///
/// There are three ways to have one:
///
/// - [`ObjectFileSystem::writer`] claims the database, so that only one
///   process writes its objects. This is the one to write with.
/// - [`ObjectFileSystem::reader`] reads the last publication and changes
///   nothing.
/// - [`ObjectFileSystem::new`] writes without a claim. Nothing stops a
///   second writer, so it is for a database only one process can reach.
pub struct ObjectFileSystem {
    local: Arc<dyn FileSystem>,
    objects: Arc<dyn ObjectStore>,
    directory: PathBuf,
    cache: Arc<BlockCache>,
    /// A reader's: nothing is put in the object store or deleted from it.
    reads_only: bool,
    /// A writer's claim, when it has made one.
    fence: Option<Arc<Fence>>,
    /// The object each part is kept as. Without a claim or a publication
    /// that says otherwise, a part is kept under its own name.
    parts: Parts,
    /// The number of the newest publication this writer knows of.
    published: Arc<AtomicU64>,
    /// Objects of parts removed since a publication that may list them.
    /// They are deleted once no kept publication can.
    retired: RetiredObjects,
}

/// Remove every local file of the database called `database`.
fn remove_local(local: &dyn FileSystem, directory: &Path, database: &str) -> io::Result<()> {
    for path in local.list_dir(directory)? {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if belongs_to(database, name) {
            match local.remove(&path) {
                Ok(()) => {}
                // A directory beside the database, such as the copies a
                // reader kept here before it took over, is not its file.
                Err(_) if local.list_dir(&path).is_ok() => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// The file in which a directory remembers who it is as a writer: a name
/// of its own, made once and at random, and the number of the first
/// writer in its line.
///
/// The name is what a claim is recognised by. The pointer says which
/// name holds the database, and a directory may write only if that is
/// its own. A number would not do: a writer that died between choosing
/// the next number and claiming it would later find that number in the
/// pointer, claimed by whoever took over, and take it for its own.
fn record_path(directory: &Path, database: &str) -> PathBuf {
    directory.join(format!("{database}.writer"))
}

fn read_record(
    local: &dyn FileSystem,
    directory: &Path,
    database: &str,
) -> io::Result<Option<(Option<String>, u64)>> {
    let path = record_path(directory, database);
    if !local.exists(&path) {
        return Ok(None);
    }
    let file = open_to_read(local, &path)?;
    let mut text = vec![0u8; file.size()? as usize];
    let read = file.read_at(&mut text, 0)?;
    let text = String::from_utf8_lossy(&text[..read]).into_owned();
    let mut words = text.split_whitespace();
    match (words.next(), words.next().map(str::parse::<u64>)) {
        (Some(name), Some(Ok(first))) => {
            // A record from before directories had names begins with a
            // writer's number. It names no one.
            let named = name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
            Ok(Some((named.then(|| name.to_string()), first)))
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} cannot be read", path.display()))),
    }
}

/// What the record is called while it is being written. It takes its
/// name only once whole, so that a crash leaves the old record or the new.
fn record_being_written(directory: &Path, database: &str) -> PathBuf {
    directory.join(format!("{database}.writer.new"))
}

fn write_record(local: &dyn FileSystem, directory: &Path, database: &str, name: &str, first: u64) -> io::Result<()> {
    let staged = record_being_written(directory, database);
    let mut file = local.create(&staged)?;
    let text = format!("{name} {first}\n");
    let mut done = 0;
    while done < text.len() {
        done += match file.write(&text.as_bytes()[done..])? {
            0 => return Err(io::Error::new(io::ErrorKind::WriteZero, "the writer's record could not be written")),
            written => written,
        };
    }
    file.flush()?;
    file.sync()?;
    drop(file);
    local.rename(&staged, &record_path(directory, database))?;
    local.sync_all()
}

impl ObjectFileSystem {
    fn build(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: PathBuf,
        cache_bytes: u64,
    ) -> io::Result<Self> {
        let cache = PartCache::new(local.clone(), directory.clone(), cache_bytes)?;
        Self::build_with(local, objects, directory, cache)
    }

    fn build_with(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: PathBuf,
        cache: PartCache,
    ) -> io::Result<Self> {
        local.create_dir_all(&directory)?;
        Ok(Self {
            cache: cache.0,
            local,
            objects,
            directory,
            reads_only: false,
            fence: None,
            parts: Arc::new(Mutex::new(HashMap::new())),
            published: Arc::new(AtomicU64::new(0)),
            retired: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Keep the parts of the database in `directory` in `objects` as well
    /// as on `local`, and read a part that `local` lacks from `objects`
    /// through a cache in `directory` of at most `cache_bytes`.
    ///
    /// This makes no claim. Use [`ObjectFileSystem::writer`] where a
    /// second process could reach the same object store.
    pub fn new(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: impl Into<PathBuf>,
        cache_bytes: u64,
    ) -> io::Result<Arc<Self>> {
        let filesystem = Self::build(local, objects, directory.into(), cache_bytes)?;
        let newest = newest_publication(filesystem.objects.as_ref())?;
        filesystem.published.store(newest, Ordering::Release);
        Ok(Arc::new(filesystem))
    }

    /// Claim the database called `database` and give the file system to
    /// write it with.
    ///
    /// The claim is refused if another writer has claimed the database
    /// since this directory last did: what is here is then behind, and
    /// writing from it would undo the other's work. To carry on from what
    /// that writer last published, use [`ObjectFileSystem::take_over`].
    pub fn writer(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: impl Into<PathBuf>,
        database: &str,
        cache_bytes: u64,
    ) -> io::Result<Arc<Self>> {
        Self::claim(local, objects, directory.into(), database, cache_bytes, false)
    }

    /// Say in the pointer that this writer is alive, where clients reach
    /// it, and how long it goes on answering after saying so. A standby
    /// that sees the pointer unchanged for longer than that takes over.
    ///
    /// An error of kind `PermissionDenied` is another writer having taken
    /// the database: this one has stopped writing to the object store.
    /// Any other error is the object store not answering, and the lease
    /// is not renewed.
    pub fn renew_lease(&self, address: &str, lease: std::time::Duration) -> io::Result<()> {
        let Some(fence) = self.fence.as_deref() else {
            return Err(io::Error::other("only a writer keeps a lease"));
        };
        fence.held()?;
        // Held across the read and the write, so that a publication does
        // not move the pointer between them.
        let mut mark = fence.pointer.lock().unwrap();
        let Some((mut pointer, found)) = Published::with_mark(self.objects.as_ref(), &fence.database)? else {
            return Err(fence.taken());
        };
        if pointer.writer != fence.writer || pointer.holder != fence.holder {
            return Err(fence.taken());
        }
        let said = {
            let mut said = fence.lease.lock().unwrap();
            said.beat = pointer.beat.max(said.beat) + 1;
            said.address = address.to_string();
            said.lease_ms = lease.as_millis().min(u128::from(u64::MAX)) as u64;
            said.clone()
        };
        pointer.beat = said.beat;
        pointer.address = said.address;
        pointer.lease_ms = said.lease_ms;
        let encoded = serde_json::to_vec(&pointer).map_err(io::Error::other)?;
        let key = Published::pointer(&fence.database);
        match self.objects.put_if(&key, &mut &encoded[..], encoded.len() as u64, Some(found.as_str()))? {
            Some(moved) => {
                *mark = moved;
                Ok(())
            }
            // Changed between the read and the write, and not by this
            // writer, which holds the lock: a claim.
            None => Err(fence.taken()),
        }
    }

    /// Become the database's writer on this machine, starting from what
    /// was last published: fetch that publication into `directory`, in
    /// place of any files of the database there, and claim the database.
    ///
    /// Whatever the writer before had committed and not published is not
    /// carried over. If that writer is still running it is stopped from
    /// writing to the object store the next time it tries.
    pub fn take_over(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: impl Into<PathBuf>,
        database: &str,
        cache_bytes: u64,
    ) -> io::Result<Arc<Self>> {
        Self::claim(local, objects, directory.into(), database, cache_bytes, true)
    }

    fn claim(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: PathBuf,
        database: &str,
        cache_bytes: u64,
        take_over: bool,
    ) -> io::Result<Arc<Self>> {
        local.create_dir_all(&directory)?;
        let pointer = Published::pointer(database);
        let mut attempts = 0;
        // The writers this one replaces, whose logs it closes.
        let mut closing: Vec<u64>;
        let (writer, first, mut claimed, mut mark, name) = loop {
            let current = Published::with_mark(objects.as_ref(), database)?;
            let last = current.as_ref().map_or(0, |(published, _)| published.writer);
            let holder = current.as_ref().map(|(published, _)| published.holder.clone()).unwrap_or_default();
            let (name, first) = if take_over {
                let Some((published, _)) = current.as_ref().filter(|(published, _)| published.number > 0) else {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("'{database}' has not been published, so there is nothing to take over from"),
                    ));
                };
                // The record goes first, and is gone for good before
                // anything else is touched. An earlier attempt may have
                // claimed and left its record; with that record beside
                // files half removed or half fetched, this directory
                // would pass for the writer it is not. Until this
                // take-over has claimed, the directory is no one.
                for record in [record_path(&directory, database), record_being_written(&directory, database)] {
                    if local.exists(&record) {
                        local.remove(&record)?;
                    }
                }
                local.sync_all()?;
                remove_local(local.as_ref(), &directory, database)?;
                match published.fetch(local.as_ref(), objects.as_ref(), &directory) {
                    Ok(()) => {}
                    // Replaced while it was being fetched. Look again.
                    Err(error) if error.kind() == io::ErrorKind::NotFound && attempts < 5 => {
                        attempts += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                // A new name, for a new line of writers. Parts put by
                // writers before this one are this line's only where the
                // publication lists them.
                (format!("{:032x}", rand::random::<u128>()), last + 1)
            } else {
                let record = read_record(local.as_ref(), &directory, database)?;
                let named = record.as_ref().and_then(|(name, _)| name.clone());
                // A pointer that names no holder was claimed before
                // directories had names, or never claimed.
                let ours = holder.is_empty() || named.as_deref() == Some(holder.as_str());
                if last != 0 && !ours {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "'{database}' has been claimed by another writer (number {last}) since this \
                             directory last wrote it. What is here is behind. Take over to carry on from \
                             the last publication."
                        ),
                    ));
                }
                (
                    named.unwrap_or_else(|| format!("{:032x}", rand::random::<u128>())),
                    record.map_or(1, |(_, first)| first),
                )
            };
            let writer = last + 1;
            // Before the claim. If this dies between the two, the pointer
            // names someone else and this directory is refused, which is
            // right: it has claimed nothing.
            write_record(local.as_ref(), &directory, database, &name, first)?;
            let mut claimed = current.as_ref().map(|(published, _)| published.clone()).unwrap_or_default();
            // A take-over that never said where it begins shipped no log.
            // If it was another directory's, it is forgotten. If it was
            // this directory's, opened again after it stopped part way,
            // it is finished now, under this writer's number.
            let unfinished = claimed.log_starts.iter().any(|start| start.after.is_none());
            closing = writers_to_close(last, &claimed.log_starts);
            claimed.log_starts.retain(|start| start.after.is_some());
            if take_over || unfinished {
                claimed.log_starts.push(LogStart { writer, after: None });
            }
            claimed.writer = writer;
            claimed.holder = name.clone();
            // Where the writer before was reached, and how long it said
            // it would be believed, are not this writer's.
            claimed.address.clear();
            claimed.lease_ms = 0;
            claimed.beat += 1;
            let encoded = serde_json::to_vec(&claimed).map_err(io::Error::other)?;
            let expected = current.as_ref().map(|(_, mark)| mark.as_str());
            match objects.put_if(&pointer, &mut &encoded[..], encoded.len() as u64, expected)? {
                Some(mark) => break (writer, first, claimed, mark, name),
                // Another claim or a publication came between. Look again.
                None if attempts < 5 => attempts += 1,
                None => {
                    return Err(io::Error::other(format!("'{database}' could not be claimed: it keeps changing")));
                }
            }
        };
        local.sync_all()?;
        if claimed.log_starts.last().is_some_and(|start| start.after.is_none()) {
            // The claim has stopped the writer before: a chunk it puts
            // from here on it does not acknowledge. So every commit it
            // did acknowledge is in a chunk that is there now.
            let starts: Vec<LogStart> =
                claimed.log_starts.iter().filter(|start| start.after.is_some()).cloned().collect();
            // Each writer being replaced ships a piece of its log with one
            // request, and is not asked to look at the pointer after. So
            // its log is closed: the name of its next piece is taken. If
            // it shipped that piece first, the piece is replayed and the
            // log closed after it, and so on until it is closed.
            let last = loop {
                let last = replay_wal_chunks(
                    local.as_ref(),
                    objects.as_ref(),
                    &directory,
                    database,
                    claimed.committed_lsn,
                    &starts,
                )?;
                let mut closed = true;
                for replaced in &closing {
                    closed &= close_log(objects.as_ref(), database, *replaced, last)?;
                }
                if closed {
                    break last;
                }
            };
            local.sync_all()?;
            // And only now where this writer begins, once what came
            // before it is on its own disk. Dying before this leaves the
            // take-over unfinished, to be done again from the start.
            if let Some(start) = claimed.log_starts.last_mut() {
                start.after = Some(last);
            }
            let encoded = serde_json::to_vec(&claimed).map_err(io::Error::other)?;
            mark = objects
                .put_if(&pointer, &mut &encoded[..], encoded.len() as u64, Some(mark.as_str()))?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("'{database}' was taken over by another writer while this one was taking it over"),
                    )
                })?;
        }

        // The parts that are this line's: those the publication lists,
        // and those put by this line's writers, the newest of each name.
        let mut parts: HashMap<String, (String, Option<String>)> = HashMap::new();
        for (name, object) in &claimed.parts {
            if let Some(mark) = objects.version(object)? {
                parts.insert(name.clone(), (object.clone(), Some(mark)));
            }
        }
        let mut newest: HashMap<String, (u64, String)> = HashMap::new();
        for object in objects.list(database)? {
            let (name, by) = match object.rsplit_once('~') {
                Some((name, by)) => (name, by.parse::<u64>().ok()),
                // A part put without a claim is kept under its own name.
                None => (object.as_str(), Some(0)),
            };
            let Some(by) = by else { continue };
            if part_key(&directory, &directory.join(name)).is_none() || (by != 0 && by < first) {
                continue;
            }
            if newest.get(name).is_none_or(|(other, _)| by > *other) {
                newest.insert(name.to_string(), (by, object.clone()));
            }
        }
        for (name, (by, object)) in newest {
            if by == 0 && parts.contains_key(&name) {
                continue;
            }
            if let Some(mark) = objects.version(&object)? {
                parts.insert(name, (object, Some(mark)));
            }
        }

        let mut filesystem = Self::build(local, objects, directory, cache_bytes)?;
        filesystem.published.store(claimed.number, Ordering::Release);
        filesystem.parts = Arc::new(Mutex::new(parts));
        filesystem.fence = Some(Arc::new(Fence {
            database: database.to_string(),
            writer,
            first,
            claimed_at: claimed.number,
            holder: name,
            pointer: Mutex::new(mark),
            log_starts: claimed.log_starts.clone(),
            lost: AtomicBool::new(false),
            // A new writer has said nothing of itself yet. What the one
            // before said is not carried on: its address is not this one's.
            lease: Mutex::new(Lease { beat: claimed.beat, ..Lease::default() }),
            shipped: Mutex::new(BTreeMap::new()),
            begun: AtomicBool::new(false),
        }));
        Ok(Arc::new(filesystem))
    }

    /// Make ready to read the database called `database` as it was last
    /// published to `objects`: fetch its files into `directory` on
    /// `local`, in place of any files of that database already there, and
    /// give the file system to open it with. The database is then opened
    /// at `directory/database`.
    ///
    /// What is opened is the reader's own. It may write to its directory,
    /// as any open database does, and nothing it does reaches the object
    /// store. To see a later publication, call this again.
    pub fn reader(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: impl Into<PathBuf>,
        database: &str,
        cache_bytes: u64,
    ) -> io::Result<(Arc<Self>, Published)> {
        let directory = directory.into();
        let cache = PartCache::new(local.clone(), directory.clone(), cache_bytes)?;
        Self::reader_sharing(local, objects, directory, database, &cache)
    }

    /// As [`ObjectFileSystem::reader`], reading parts through `cache`,
    /// which other copies of the database may share. A reader that opens
    /// one publication after another gives each the same cache, kept
    /// somewhere other than `directory`.
    pub fn reader_sharing(
        local: Arc<dyn FileSystem>,
        objects: Arc<dyn ObjectStore>,
        directory: impl Into<PathBuf>,
        database: &str,
        cache: &PartCache,
    ) -> io::Result<(Arc<Self>, Published)> {
        let directory = directory.into();
        local.create_dir_all(&directory)?;
        // A publication can be replaced while it is being fetched. Its
        // files are then gone, and the newer one is fetched instead.
        let mut attempts = 0;
        let published = loop {
            let published = Published::newest(objects.as_ref(), database)?.ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, format!("'{database}' has not been published"))
            })?;
            remove_local(local.as_ref(), &directory, database)?;
            match published.fetch(local.as_ref(), objects.as_ref(), &directory) {
                Ok(()) => break published,
                Err(error) if error.kind() == io::ErrorKind::NotFound && attempts < 3 => attempts += 1,
                Err(error) => return Err(error),
            }
        };
        local.sync_all()?;
        let mut filesystem = Self::build_with(local, objects, directory, cache.clone())?;
        filesystem.reads_only = true;
        filesystem.parts = Arc::new(Mutex::new(
            published.parts.iter().map(|(name, object)| (name.clone(), (object.clone(), None))).collect(),
        ));
        Ok((Arc::new(filesystem), published))
    }

    /// Bring a read-only copy up to the last commit shipped to `objects`,
    /// without opening it again from a publication, and give the commit
    /// it is then at.
    ///
    /// Only frames that count are applied: see [`LogStart`]. While a
    /// writer is taking the database over, and has not yet said where it
    /// begins, nothing is applied, since which of the chunks there count
    /// is not yet settled. The same when the pointer moved while the
    /// chunks were being read. The next call tries again.
    pub fn catch_up_reader(
        objects: &dyn ObjectStore,
        database: &str,
        store: &super::store::RustStore,
    ) -> OQLResult<u64> {
        Follower::default().catch_up(objects, database, store)
    }

    /// Remove the local copy of every part that is in the object store,
    /// leaving it to be read from there. Gives how many were removed.
    pub fn drop_local_parts(&self) -> io::Result<usize> {
        let mut dropped = 0;
        for path in self.local.list_dir(&self.directory)? {
            let Some(name) = part_key(&self.directory, &path) else { continue };
            if self.objects.len(&self.object_of(&name))?.is_some() {
                self.local.remove(&path)?;
                dropped += 1;
            }
        }
        Ok(dropped)
    }

    /// How many bytes of parts the local cache holds.
    pub fn cached_bytes(&self) -> u64 {
        self.cache.bytes()
    }

    /// The object the part of this name is kept as.
    fn object_of(&self, name: &str) -> String {
        match self.parts.lock().unwrap().get(name) {
            Some((object, _)) => object.clone(),
            None => name.to_string(),
        }
    }

    /// The part a path names, when the local disk does not have it and
    /// the object store does: its object and its length.
    fn remote(&self, path: &Path) -> io::Result<Option<(String, u64)>> {
        let Some(name) = part_key(&self.directory, path) else {
            return Ok(None);
        };
        if self.local.exists(path) {
            return Ok(None);
        }
        // Without a claim a part is its own object, and one that waits to
        // be deleted is, to the store, gone.
        if self.fence.is_none() && self.retired.lock().unwrap().iter().any(|retired| retired.object == name) {
            return Ok(None);
        }
        // A writer with a claim sees only its own line's parts.
        if self.fence.is_some() && !self.parts.lock().unwrap().contains_key(&name) {
            return Ok(None);
        }
        let object = self.object_of(&name);
        Ok(self.objects.len(&object)?.map(|len| (object, len)))
    }

    fn open_remote(&self, key: String, len: u64) -> Box<dyn FileHandle> {
        Box::new(RemotePart {
            key,
            len,
            objects: self.objects.clone(),
            cache: self.cache.clone(),
            position: 0,
            next: AtomicU64::new(u64::MAX),
        })
    }

    /// Delete the object a part is kept as. With a claim, only if it is
    /// as this writer left it.
    fn delete_object(&self, name: &str) -> io::Result<()> {
        let Some(fence) = &self.fence else {
            return self.objects.delete(name);
        };
        fence.held()?;
        let Some((object, mark)) = self.parts.lock().unwrap().get(name).cloned() else {
            return Ok(());
        };
        if let Some(mark) = mark {
            if !self.objects.delete_if(&object, &mark)? && self.objects.version(&object)?.is_some() {
                return Err(fence.taken());
            }
        }
        self.parts.lock().unwrap().remove(name);
        Ok(())
    }
}

impl FileSystem for ObjectFileSystem {
    fn create(&self, path: &Path) -> io::Result<Box<dyn FileHandle>> {
        let file = self.local.create(path)?;
        let Some(name) = part_key(&self.directory, path) else {
            return Ok(file);
        };
        if self.reads_only {
            // A reader's own part stays in its directory.
            return Ok(file);
        }
        // A part of this name made before, and never listed by a root,
        // may have left blocks behind.
        self.cache.forget(&self.object_of(&name));
        Ok(Box::new(PartUpload {
            file,
            path: path.to_path_buf(),
            name,
            local: self.local.clone(),
            objects: self.objects.clone(),
            fence: self.fence.clone(),
            parts: self.parts.clone(),
            retired: self.retired.clone(),
            published: self.published.clone(),
        }))
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn FileHandle>> {
        match self.remote(path)? {
            Some((key, len)) => Ok(self.open_remote(key, len)),
            None => self.local.open(path),
        }
    }

    fn open_with_options(&self, path: &Path, options: &FileOptions) -> io::Result<Box<dyn FileHandle>> {
        let reads_only = !(options.write || options.create || options.truncate || options.append);
        if reads_only {
            if let Some((key, len)) = self.remote(path)? {
                return Ok(self.open_remote(key, len));
            }
        }
        self.local.open_with_options(path, options)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let Some(name) = part_key(&self.directory, path) else {
            return self.local.remove(path);
        };
        if self.reads_only {
            // A reader removes what is its own and leaves the rest.
            return match self.local.exists(path) {
                true => self.local.remove(path),
                false => Ok(()),
            };
        }
        let published = self.published.load(Ordering::Acquire);
        if published == 0 {
            // The object goes first. If that fails the part is still
            // whole in both places, and the removal can be tried again.
            self.cache.forget(&self.object_of(&name));
            self.delete_object(&name)?;
        } else {
            // A publication may still list it. Its object waits, and
            // the name is free for a part to be made under again.
            self.cache.forget(&self.object_of(&name));
            let waiting = match &self.fence {
                Some(fence) => {
                    fence.held()?;
                    self.parts.lock().unwrap().remove(&name)
                }
                None => Some((name.clone(), None)),
            };
            if let Some((object, mark)) = waiting {
                let mut retired = self.retired.lock().unwrap();
                if !retired.iter().any(|retired| retired.object == object) {
                    retired.push(Retired {
                        object,
                        mark,
                        when: published,
                    });
                }
            }
        }
        if self.local.exists(path) {
            self.local.remove(path)?;
        }
        Ok(())
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.local.create_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.local.rename(from, to)
    }

    fn exists(&self, path: &Path) -> bool {
        self.local.exists(path) || matches!(self.remote(path), Ok(Some(_)))
    }

    fn file_size(&self, path: &Path) -> io::Result<u64> {
        match self.remote(path)? {
            Some((_, len)) => Ok(len),
            None => self.local.file_size(path),
        }
    }

    fn sync_all(&self) -> io::Result<()> {
        self.local.sync_all()
    }

    fn mmap(&self, path: &Path, size: usize) -> io::Result<Box<dyn MemoryMap>> {
        self.local.mmap(path, size)
    }

    /// The directory as the store should see it: the local files, without
    /// the cache's own, and the parts that are only in the object store.
    fn list_dir(&self, directory: &Path) -> io::Result<Vec<PathBuf>> {
        let mut listed = self.local.list_dir(directory)?;
        if directory != self.directory {
            return Ok(listed);
        }
        listed.retain(|path| {
            !path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.contains(CACHED))
        });
        if self.reads_only {
            return Ok(listed);
        }
        // With a claim, the parts are this line's. Without one, they are
        // whatever parts the object store holds.
        let names: Vec<String> = match &self.fence {
            Some(_) => self.parts.lock().unwrap().keys().cloned().collect(),
            None => self.objects.list("")?,
        };
        let retired = self.retired.lock().unwrap();
        for name in names {
            // A part waiting to be deleted is, to the store, gone.
            if self.fence.is_none() && retired.iter().any(|retired| retired.object == name) {
                continue;
            }
            let path = directory.join(&name);
            if part_key(directory, &path).is_some() && !listed.contains(&path) {
                listed.push(path);
            }
        }
        listed.sort();
        Ok(listed)
    }
}

/// The number of the newest publication in an object store, or zero when
/// nothing has been published there. A writer that starts again learns
/// from it that readers may be about, and that removed parts must wait.
fn newest_publication(objects: &dyn ObjectStore) -> io::Result<u64> {
    let mut newest = 0;
    for key in objects.list("")? {
        if let Some(database) = key.strip_suffix(".published") {
            if let Some(published) = Published::newest(objects, database)? {
                newest = newest.max(published.number);
            }
        }
    }
    Ok(newest)
}

/// Whether a file of this name is one of the database called `database`:
/// the file itself, or anything named `<database>.<something>`.
fn belongs_to(database: &str, name: &str) -> bool {
    name == database || name.strip_prefix(database).is_some_and(|rest| rest.starts_with('.'))
}

impl super::store::WalSink for ObjectFileSystem {
    fn ship_wal(&self, first_lsn: u64, last_lsn: u64, bytes: &[u8]) -> OQLResult<()> {
        if self.reads_only {
            return Err(OQLError::storage_error(
                "wal replication: a reader does not write",
                None,
            ));
        }
        if bytes.is_empty() || last_lsn < first_lsn {
            return Ok(());
        }
        let fence = self.fence.as_deref().ok_or_else(|| {
            OQLError::storage_error("wal replication requires a fenced writer", None)
        })?;
        fence
            .held()
            .map_err(|error| OQLError::storage_error(&error.to_string(), None))?;
        let failed = |what: &str, error: io::Error| {
            OQLError::storage_error(&format!("wal replication {what} failed: {error}"), None)
        };
        // Only if nothing is under the piece's name. A writer taking
        // over puts an empty object under the name of this writer's next
        // piece, so the one request both ships the piece and finds out
        // whether this writer has been replaced.
        let mut first_lsn = first_lsn;
        let mut bytes = bytes;
        loop {
            let key = wal_chunk_key(&fence.database, fence.writer, first_lsn);
            let put = self
                .objects
                .put_if(&key, &mut &bytes[..], bytes.len() as u64, None)
                .map_err(|error| failed("put", error))?;
            if put.is_some() {
                break;
            }
            let there = read_whole_object(self.objects.as_ref(), &key).map_err(|error| failed("put", error))?;
            if there.is_empty() {
                return Err(OQLError::storage_error(&fence.taken().to_string(), None));
            }
            // This writer's own piece, from a put whose answer never
            // came. What it holds is shipped, and the rest goes after it.
            if !bytes.starts_with(&there) {
                return Err(OQLError::storage_error(
                    &format!("wal replication: '{key}' holds a piece of log this writer did not ship"),
                    None,
                ));
            }
            if there.len() == bytes.len() {
                break;
            }
            let held = super::store::scan_wal_frames_in_bytes(&there, Path::new(&key))?;
            let Some((through, _, _)) = held.last() else {
                return Err(OQLError::storage_error(
                    &format!("wal replication: '{key}' holds no whole commit"),
                    None,
                ));
            };
            fence.shipped.lock().unwrap().insert(first_lsn, *through);
            first_lsn = through + 1;
            bytes = &bytes[there.len()..];
        }
        fence.shipped.lock().unwrap().insert(first_lsn, last_lsn);
        // The first piece a writer ships is its log as it found it, which
        // may begin anywhere, so a writer taking over cannot know its
        // name. That one is checked the long way: once it is there, the
        // pointer must still be this writer's. A take-over that claimed
        // before this is seen; one that claims after reads the piece.
        if !fence.begun.load(Ordering::Acquire) {
            let newest = Published::with_mark(self.objects.as_ref(), &fence.database)
                .map_err(|error| failed("fence check", error))?;
            if newest.is_none_or(|(published, _)| published.writer != fence.writer || published.holder != fence.holder) {
                return Err(OQLError::storage_error(&fence.taken().to_string(), None));
            }
            fence.begun.store(true, Ordering::Release);
        }
        Ok(())
    }
}

/// One file of a publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedFile {
    pub name: String,
    pub bytes: u64,
    pub crc32: u32,
}

/// A database as it stood at one commit, in the object store for readers.
///
/// The object that holds the newest of these is the pointer. It is also
/// where a writer's claim is kept, so that a claim and a publication
/// cannot pass each other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    /// Which publication this is. Each is one more than the last, and
    /// zero is a database that has been claimed and never published.
    pub number: u64,
    /// The last commit it contains.
    pub committed_lsn: u64,
    /// Its files, other than parts.
    pub files: Vec<PublishedFile>,
    /// The number of the writer that holds the database, or zero when no
    /// writer has claimed it.
    #[serde(default)]
    pub writer: u64,
    /// The name of the directory that holds the database: see
    /// `record_path`. Empty when no writer has claimed it, or one did
    /// before directories had names.
    #[serde(default)]
    pub holder: String,
    /// The number of the writer that made this publication, which its
    /// files' objects are named with.
    #[serde(default)]
    pub by: u64,
    /// The object each part it lists is kept as, by the part's file name.
    /// A part not named here is kept under its own name.
    #[serde(default)]
    pub parts: BTreeMap<String, String>,
    /// Where each writer that took the database over begins in the log
    /// shipped to the object store: see [`LogStart`].
    #[serde(default)]
    pub log_starts: Vec<LogStart>,
    /// A number the writer raises each time it renews its lease. A
    /// pointer that does not change for longer than the lease is a writer
    /// that has stopped.
    #[serde(default)]
    pub beat: u64,
    /// Where clients reach the writer, as it gave it. Empty when it gave
    /// none.
    #[serde(default)]
    pub address: String,
    /// How long the writer goes on answering after a renewal, in
    /// milliseconds. Zero when the writer keeps no lease.
    #[serde(default)]
    pub lease_ms: u64,
}

/// A watch on a database's pointer by a server standing by to take it
/// over. It asks only whether the pointer has moved, and times how long
/// it has not by its own clock: the clocks of two machines are never
/// compared.
#[derive(Default)]
pub struct PointerWatch {
    known: Option<(Published, String)>,
    moved: Option<std::time::Instant>,
}

impl PointerWatch {
    /// Look at the pointer at `now`, and say how long it has been as it
    /// is: nothing the first time, and after any change.
    pub fn look(
        &mut self,
        objects: &dyn ObjectStore,
        database: &str,
        now: std::time::Instant,
    ) -> io::Result<std::time::Duration> {
        let before = self.known.as_ref().map(|(_, mark)| mark.clone());
        self.known = Published::with_mark_unless(objects, database, self.known.as_ref())?;
        let after = self.known.as_ref().map(|(_, mark)| mark.clone());
        if self.moved.is_none() || before != after {
            self.moved = Some(now);
        }
        Ok(now.saturating_duration_since(self.moved.unwrap_or(now)))
    }

    /// The pointer as it was last seen.
    pub fn pointer(&self) -> Option<&Published> {
        self.known.as_ref().map(|(published, _)| published)
    }
}

/// Where a writer that took the database over begins in the shipped log.
///
/// A writer that has been replaced may still put a chunk of its log in
/// the object store: it finds out that it was replaced only afterwards,
/// and acknowledges nothing in that chunk. The chunk is there all the
/// same, and carries commit numbers the new writer goes on to use for
/// commits of its own. So the new writer says, in the pointer, the last
/// commit it took from the writers before it. Of their chunks, only
/// commits up to that one count from then on, for the next writer to take
/// over and for a reader catching up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogStart {
    /// The writer that took over.
    pub writer: u64,
    /// The last commit it took from the writers before it. `None` while
    /// it is still taking over: it has claimed the database, and has not
    /// yet said where it begins. It ships no log until it has.
    pub after: Option<u64>,
}

/// The last commit of `writer`'s chunks that counts, or `None` when all
/// of them do: the start of the first writer after it that took over.
fn log_bound(starts: &[LogStart], writer: u64) -> Option<u64> {
    starts
        .iter()
        .filter(|start| start.writer > writer)
        .filter_map(|start| start.after)
        .min()
}

impl Published {
    /// The object that says which publication is the newest.
    fn pointer(database: &str) -> String {
        format!("{database}.published")
    }

    /// The object a file of publication `number`, made by writer `by`,
    /// is kept as.
    fn key(name: &str, number: u64, by: u64) -> String {
        match by {
            0 => format!("{name}@{number}"),
            by => format!("{name}@{number}.{by}"),
        }
    }

    /// The publication a key is a file of, when it is one of `database`'s.
    fn number_of(database: &str, key: &str) -> Option<u64> {
        let (name, number) = key.rsplit_once('@')?;
        let number = number.split('.').next()?;
        belongs_to(database, name).then(|| number.parse().ok())?
    }

    /// The pointer as it is now, with its mark.
    fn with_mark(objects: &dyn ObjectStore, database: &str) -> io::Result<Option<(Self, String)>> {
        Self::with_mark_unless(objects, database, None)
    }

    /// The pointer as it is now, with its mark. Given the pointer as the
    /// caller last read it, that one is given back when it has not moved,
    /// and the store is only asked whether it has.
    fn with_mark_unless(
        objects: &dyn ObjectStore,
        database: &str,
        known: Option<&(Self, String)>,
    ) -> io::Result<Option<(Self, String)>> {
        let key = Self::pointer(database);
        match objects.whole(&key, known.map(|(_, mark)| mark.as_str()))? {
            Whole::Gone => Ok(None),
            Whole::Same => Ok(known.cloned()),
            Whole::Is(encoded, mark) => {
                let published = serde_json::from_slice(&encoded).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("'{key}' cannot be read: {error}"))
                })?;
                Ok(Some((published, mark)))
            }
        }
    }

    /// The pointer of `database` as it is now: its newest publication and
    /// its writer's claim. `None` when it has never been claimed.
    pub fn pointer_of(objects: &dyn ObjectStore, database: &str) -> io::Result<Option<Self>> {
        Ok(Self::with_mark(objects, database)?.map(|(published, _)| published))
    }

    /// The newest publication of `database`, if it has been published.
    pub fn newest(objects: &dyn ObjectStore, database: &str) -> io::Result<Option<Self>> {
        Ok(Self::with_mark(objects, database)?
            .map(|(published, _)| published)
            .filter(|published| published.number > 0))
    }

    /// Bring the publication's files to `directory`, each checked against
    /// its size and checksum.
    fn fetch(&self, local: &dyn FileSystem, objects: &dyn ObjectStore, directory: &Path) -> io::Result<()> {
        let mut buffer = vec![0u8; BLOCK as usize];
        for file in &self.files {
            let key = Self::key(&file.name, self.number, self.by);
            let mut target = local.create(&directory.join(&file.name))?;
            let mut checksum = crc32fast::Hasher::new();
            let mut at = 0u64;
            while at < file.bytes {
                let wanted = (file.bytes - at).min(BLOCK) as usize;
                let count = objects.read_at(&key, at, &mut buffer[..wanted])?;
                if count == 0 {
                    break;
                }
                checksum.update(&buffer[..count]);
                let mut done = 0;
                while done < count {
                    done += match target.write(&buffer[done..count])? {
                        0 => return Err(io::Error::new(io::ErrorKind::WriteZero, "a fetched file could not be written")),
                        written => written,
                    };
                }
                at += count as u64;
            }
            if at != file.bytes || checksum.finalize() != file.crc32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("'{key}' is not the file that was published"),
                ));
            }
            target.flush()?;
            target.sync()?;
        }
        Ok(())
    }
}

/// A reader over a file that keeps the checksum of what it has given.
struct Summed<'a> {
    file: &'a dyn FileHandle,
    at: u64,
    checksum: crc32fast::Hasher,
}

impl Read for Summed<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read_at(buffer, self.at)?;
        self.checksum.update(&buffer[..count]);
        self.at += count as u64;
        Ok(count)
    }
}

impl super::store::StoreCore {
    /// Publish the database, as of its last commit, for readers.
    ///
    /// `filesystem` is the one this store was opened with. Every file of
    /// the database other than its parts is put in the object store under
    /// a name of this publication, and then the pointer readers follow is
    /// moved to it. Commits wait while the files are put; reads carry on.
    ///
    /// The publication before this one is kept, with the parts it lists.
    /// Older ones, and parts only they listed, are deleted.
    ///
    /// A writer that has been replaced cannot publish: the pointer is no
    /// longer as it left it.
    pub fn publish(&self, filesystem: &ObjectFileSystem) -> OQLResult<Published> {
        let failed = |what: &str, error: io::Error| {
            OQLError::storage_error(&format!("publish: cannot {what}: {error}"), None)
        };
        if filesystem.reads_only {
            return Err(OQLError::storage_error("publish: a reader does not publish", None));
        }
        let (local, objects) = (filesystem.local.as_ref(), filesystem.objects.as_ref());
        let fence = filesystem.fence.as_deref();
        if let Some(fence) = fence {
            fence.held().map_err(|error| failed("publish", error))?;
        }
        let by = fence.map_or(0, |fence| fence.writer);
        let published = self.with_files_frozen(|database, committed_lsn| {
            let name = database
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| OQLError::storage_error("publish: the database has no name", None))?;
            let number = match fence {
                Some(_) => filesystem.published.load(Ordering::Acquire) + 1,
                None => {
                    Published::newest(objects, name)
                        .map_err(|error| failed("read the last publication", error))?
                        .map_or(0, |newest| newest.number)
                        .max(filesystem.published.load(Ordering::Acquire))
                        + 1
                }
            };
            let record = record_path(&filesystem.directory, name);
            let mut files = Vec::new();
            let listed = local
                .list_dir(&filesystem.directory)
                .map_err(|error| failed("list the database's files", error))?;
            for path in listed {
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !belongs_to(name, file_name)
                    || file_name.contains(CACHED)
                    || path == record
                    || path == record_being_written(&filesystem.directory, name)
                    || part_key(&filesystem.directory, &path).is_some()
                {
                    continue;
                }
                let file = open_to_read(local, &path).map_err(|error| failed(&format!("read {file_name}"), error))?;
                let bytes = file.size().map_err(|error| failed(&format!("measure {file_name}"), error))?;
                let mut source = Summed {
                    file: file.as_ref(),
                    at: 0,
                    checksum: crc32fast::Hasher::new(),
                };
                objects
                    .put(&Published::key(file_name, number, by), &mut source, bytes)
                    .map_err(|error| failed(&format!("put {file_name}"), error))?;
                files.push(PublishedFile {
                    name: file_name.to_string(),
                    bytes,
                    crc32: source.checksum.finalize(),
                });
            }
            let parts = {
                let parts = filesystem.parts.lock().unwrap();
                parts.iter().map(|(part, (object, _))| (part.clone(), object.clone())).collect()
            };
            let lease = fence.map(|fence| fence.lease.lock().unwrap().clone()).unwrap_or_default();
            let published = Published {
                number,
                committed_lsn,
                files,
                writer: by,
                holder: fence.map(|fence| fence.holder.clone()).unwrap_or_default(),
                by,
                parts,
                log_starts: fence.map(|fence| fence.log_starts.clone()).unwrap_or_default(),
                beat: lease.beat,
                address: lease.address,
                lease_ms: lease.lease_ms,
            };
            // The pointer goes last. Until it moves, readers see the
            // publication before, whole.
            let encoded = serde_json::to_vec(&published)
                .map_err(|error| OQLError::storage_error(&format!("publish: cannot encode: {error}"), None))?;
            let key = Published::pointer(name);
            match fence {
                None => objects
                    .put(&key, &mut &encoded[..], encoded.len() as u64)
                    .map_err(|error| failed("move the pointer", error))?,
                Some(fence) => {
                    // Only if it is as this writer left it: a writer that
                    // has been replaced stops here.
                    let mut mark = fence.pointer.lock().unwrap();
                    let moved = objects
                        .put_if(&key, &mut &encoded[..], encoded.len() as u64, Some(mark.as_str()))
                        .map_err(|error| failed("move the pointer", error))?;
                    match moved {
                        Some(moved) => *mark = moved,
                        None => return Err(failed("move the pointer", fence.taken())),
                    }
                }
            }
            filesystem.published.store(number, Ordering::Release);
            Ok((name.to_string(), published))
        });
        let (name, published) = published?;

        // What no kept publication can need is deleted. A failure here
        // leaves objects behind and loses nothing; the next publication
        // tries again.
        let keep_from = published.number.saturating_sub(1);
        if let Ok(keys) = objects.list(&name) {
            // The pieces of log the publication covers. Of a writer's
            // last piece the name does not say where it ends: this
            // writer knows that of its own, and another writer's last is
            // where its log was closed, which stays for as long as that
            // writer might still try to ship.
            let mut covered = pieces_ended_by(&name, &keys, published.committed_lsn);
            if let Some(fence) = fence {
                let mut shipped = fence.shipped.lock().unwrap();
                shipped.retain(|first, last| {
                    let keep = *last > published.committed_lsn;
                    if !keep {
                        covered.insert(wal_chunk_key(&name, fence.writer, *first));
                    }
                    keep
                });
            }
            for key in keys {
                if Published::number_of(&name, &key).is_some_and(|number| number < keep_from) || covered.contains(&key) {
                    let _ = objects.delete(&key);
                }
            }
        }
        // Parts another line of writers left behind: put by a writer that
        // was replaced and went on a while, or listed only by publications
        // from before this line began. Once the two kept publications are
        // both this writer's, no reader can be reading one, and a writer
        // that was replaced can publish none.
        if let Some(fence) = fence.filter(|fence| published.number >= fence.claimed_at + 2) {
            let ours: std::collections::HashSet<String> = {
                let parts = filesystem.parts.lock().unwrap();
                let retired = filesystem.retired.lock().unwrap();
                parts
                    .values()
                    .map(|(object, _)| object.clone())
                    .chain(retired.iter().map(|retired| retired.object.clone()))
                    .collect()
            };
            if let Ok(keys) = objects.list(&name) {
                for key in keys {
                    let Some((part, by)) = key.rsplit_once('~') else { continue };
                    let other_line = by.parse::<u64>().is_ok_and(|by| by < fence.first);
                    let is_part = part_key(&filesystem.directory, &filesystem.directory.join(part)).is_some();
                    if other_line && is_part && !ours.contains(&key) {
                        let _ = objects.delete(&key);
                    }
                }
            }
        }

        // Removed after publication `when`, so `when` may list it and no
        // later one does.
        let mut retired = filesystem.retired.lock().unwrap();
        retired.retain(|retired| {
            if retired.when >= keep_from {
                return true;
            }
            let gone = match &retired.mark {
                // With a claim, only if it is as this writer left it.
                Some(mark) => {
                    objects.delete_if(&retired.object, mark).unwrap_or(false)
                        || matches!(objects.version(&retired.object), Ok(None))
                }
                None => objects.delete(&retired.object).is_ok(),
            };
            !gone
        });
        Ok(published)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, Fields, Value};
    use crate::simulation::filesystem::SimulatedFileSystem;
    use crate::storage::DocumentStore;
    use crate::storage_engine::RustStore;

    fn event(number: i64) -> Document {
        let mut event = Document::with_id(format!("event-{number:05}"), "events".to_string(), Fields::default());
        event.fields.insert("code".into(), Value::Integer(number));
        event.fields.insert("note".into(), Value::String(format!("note {number} {}", "x".repeat(200)).into()));
        event
    }

    fn layered(
        local: &Arc<SimulatedFileSystem>,
        objects: &Arc<MemoryObjectStore>,
        cache_bytes: u64,
    ) -> Arc<ObjectFileSystem> {
        ObjectFileSystem::new(local.clone(), objects.clone(), "", cache_bytes).unwrap()
    }

    fn codes(store: &RustStore) -> Vec<i64> {
        let mut codes: Vec<i64> = store
            .scan_documents("events")
            .unwrap()
            .iter()
            .map(|document| match document.fields.get("code") {
                Some(Value::Integer(code)) => *code,
                other => panic!("an event without a code: {other:?}"),
            })
            .collect();
        codes.sort();
        codes
    }

    #[test]
    fn a_directory_keeps_objects_whole() {
        let directory = tempfile::TempDir::new().unwrap();
        let store = DirectoryObjectStore::new(directory.path().join("bucket")).unwrap();
        assert_eq!(store.len("a.part.1").unwrap(), None);
        store.put("a.part.1", &mut &b"hello, owl"[..], 10).unwrap();
        store.put("a.part.2", &mut &b"second"[..], 6).unwrap();
        assert_eq!(store.len("a.part.1").unwrap(), Some(10));
        let mut buffer = [0u8; 8];
        assert_eq!(store.read_at("a.part.1", 7, &mut buffer).unwrap(), 3);
        assert_eq!(&buffer[..3], b"owl");
        assert_eq!(store.list("a.part.").unwrap(), ["a.part.1", "a.part.2"]);

        // A put given too little leaves what was there.
        assert!(store.put("a.part.1", &mut &b"short"[..], 9).is_err());
        assert_eq!(store.len("a.part.1").unwrap(), Some(10));
        assert_eq!(store.list("").unwrap().len(), 2);

        store.delete("a.part.1").unwrap();
        store.delete("a.part.1").unwrap();
        assert_eq!(store.read_at("a.part.1", 0, &mut buffer).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(store.put("../escape", &mut &b"x"[..], 1).is_err());
    }

    #[test]
    fn a_checkpoint_puts_its_part_in_the_object_store() {
        let local = Arc::new(SimulatedFileSystem::new(801));
        let objects = Arc::new(MemoryObjectStore::new());
        let path = Path::new("shop.owl");
        let store = RustStore::new_with_fs(path, 64 << 20, layered(&local, &objects, 8 << 20)).unwrap();
        for number in 0..300 {
            store.put_document(&event(number)).unwrap();
        }
        assert_eq!(objects.puts(), 0, "nothing is put before a checkpoint");
        store.checkpoint().unwrap();

        let keys = objects.list("").unwrap();
        assert!(!keys.is_empty(), "a checkpoint makes a part");
        for key in &keys {
            assert!(key.contains(".part."), "only parts are objects, and '{key}' is not one");
            assert_eq!(
                objects.len(key).unwrap(),
                Some(local.file_size(Path::new(key)).unwrap()),
                "'{key}' is whole in the object store"
            );
        }
    }

    #[test]
    fn a_database_whose_parts_are_only_in_the_object_store_answers_the_same() {
        let local = Arc::new(SimulatedFileSystem::new(802));
        let objects = Arc::new(MemoryObjectStore::new());
        let path = Path::new("shop.owl");
        {
            let store = RustStore::new_with_fs(path, 64 << 20, layered(&local, &objects, 8 << 20)).unwrap();
            for number in 0..300 {
                store.put_document(&event(number)).unwrap();
            }
            store.checkpoint().unwrap();
            // Written after the checkpoint, and so only in the log.
            store.put_document(&event(300)).unwrap();
        }

        let filesystem = layered(&local, &objects, 8 << 20);
        assert!(filesystem.drop_local_parts().unwrap() > 0);
        let before = objects.reads();
        let reopened = RustStore::new_with_fs(path, 64 << 20, filesystem.clone()).unwrap();
        assert_eq!(codes(&reopened), (0..=300).collect::<Vec<_>>());
        assert!(objects.reads() > before, "the rows came from the object store");
        assert!(filesystem.cached_bytes() > 0);

        // What was fetched is kept: reading again asks for nothing more.
        let fetched = objects.reads();
        assert_eq!(codes(&reopened), (0..=300).collect::<Vec<_>>());
        assert_eq!(objects.reads(), fetched);
    }

    #[test]
    fn the_local_cache_holds_no_more_than_its_budget() {
        let local = Arc::new(SimulatedFileSystem::new(803));
        let objects = Arc::new(MemoryObjectStore::new());
        // Four blocks, each of its own byte.
        let part: Vec<u8> = (0..4 * BLOCK).map(|at| (at / BLOCK) as u8 + 1).collect();
        objects.put("shop.part.7", &mut &part[..], part.len() as u64).unwrap();

        let filesystem = layered(&local, &objects, 2 * BLOCK);
        let file = filesystem.open(Path::new("shop.part.7")).unwrap();
        assert_eq!(file.size().unwrap(), 4 * BLOCK);
        let mut byte = [0u8; 1];
        for block in 0..4 {
            assert_eq!(file.read_at(&mut byte, block * BLOCK + 5).unwrap(), 1);
            assert_eq!(byte[0], block as u8 + 1);
            assert!(filesystem.cached_bytes() <= 2 * BLOCK);
        }
        assert_eq!(filesystem.cached_bytes(), 2 * BLOCK);
        let cached = local.list_dir(Path::new("")).unwrap().len();
        assert_eq!(cached, 2, "a dropped block's file is removed");

        // The two read last are kept. The first is fetched again.
        let fetched = objects.reads();
        file.read_at(&mut byte, 3 * BLOCK).unwrap();
        file.read_at(&mut byte, 2 * BLOCK).unwrap();
        assert_eq!(objects.reads(), fetched);
        file.read_at(&mut byte, 0).unwrap();
        assert_eq!(objects.reads(), fetched + 1);

        // A read across the edge of two blocks gives the bytes of both.
        let mut across = [0u8; 4];
        assert_eq!(file.read_at(&mut across, 2 * BLOCK - 2).unwrap(), 4);
        assert_eq!(across, [2, 2, 3, 3]);
    }

    #[test]
    fn a_part_that_cannot_be_put_fails_the_checkpoint_and_loses_nothing() {
        let local = Arc::new(SimulatedFileSystem::new(804));
        let objects = Arc::new(MemoryObjectStore::new());
        let path = Path::new("shop.owl");
        let store = RustStore::new_with_fs(path, 64 << 20, layered(&local, &objects, 8 << 20)).unwrap();
        for number in 0..50 {
            store.put_document(&event(number)).unwrap();
        }
        objects.fail(true);
        assert!(store.checkpoint().is_err(), "a part that is not in the object store is not durable");
        objects.fail(false);
        drop(store);

        let reopened = RustStore::new_with_fs(path, 64 << 20, layered(&local, &objects, 8 << 20)).unwrap();
        assert_eq!(codes(&reopened), (0..50).collect::<Vec<_>>());
        reopened.checkpoint().unwrap();
        assert!(objects.puts() > 0);
    }

    #[test]
    fn what_a_read_saw_is_not_given_out_if_its_commit_could_not_be_made_safe() {
        let objects = Arc::new(MemoryObjectStore::new());
        let filesystem =
            ObjectFileSystem::writer(Arc::new(SimulatedFileSystem::new(806)), objects.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        store.replicate_wal(filesystem.clone()).unwrap();
        for number in 0..3 {
            store.put_document(&event(number)).unwrap();
        }
        store.wait_until_durable().expect("every commit so far was acknowledged");

        // The log cannot be shipped, so this commit is refused. It is
        // already where a read finds it.
        objects.fail(true);
        assert!(store.put_document(&event(3)).is_err());
        assert_eq!(codes(&store), [0, 1, 2, 3]);

        // Whoever read it asks before answering, and is told no. That
        // stays so once the object store is back: the store has stopped.
        assert!(store.wait_until_durable().is_err());
        objects.fail(false);
        assert!(store.wait_until_durable().is_err());
    }

    #[test]
    fn a_writer_that_stops_renewing_is_seen_to_and_is_fenced_once_another_takes_over() {
        use std::time::{Duration, Instant};
        let objects = Arc::new(MemoryObjectStore::new());
        let filesystem =
            ObjectFileSystem::writer(Arc::new(SimulatedFileSystem::new(811)), objects.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        store.replicate_wal(filesystem.clone()).unwrap();
        store.publish_after_checkpoints(filesystem.clone()).unwrap();
        for number in 0..3 {
            store.put_document(&event(number)).unwrap();
        }
        store.checkpoint().unwrap();
        store.put_document(&event(3)).unwrap();

        // The writer says it is alive, and where it is. A standby that
        // looks after each renewal sees the pointer move every time, and
        // by its own clock it has never been still.
        let lease = Duration::from_secs(9);
        let began = Instant::now();
        let mut watch = PointerWatch::default();
        assert_eq!(watch.look(objects.as_ref(), "shop.owl", began).unwrap(), Duration::ZERO);
        for second in 1..=5u64 {
            filesystem.renew_lease("http://one:7878", lease).unwrap();
            let still = watch.look(objects.as_ref(), "shop.owl", began + Duration::from_secs(3 * second)).unwrap();
            assert_eq!(still, Duration::ZERO);
        }
        let pointer = watch.pointer().unwrap().clone();
        assert_eq!((pointer.address.as_str(), pointer.lease_ms), ("http://one:7878", 9_000));
        assert!(pointer.beat >= 5);

        // A publication carries on what the writer said of itself.
        store.checkpoint().unwrap();
        let pointer = Published::pointer_of(objects.as_ref(), "shop.owl").unwrap().unwrap();
        assert_eq!((pointer.address.as_str(), pointer.lease_ms), ("http://one:7878", 9_000));
        // A commit after it is shipped and acknowledged: a renewal moves
        // the pointer, and the writer still knows it for its own.
        filesystem.renew_lease("http://one:7878", lease).unwrap();
        store.put_document(&event(4)).unwrap();
        store.wait_until_durable().unwrap();

        // The writer stops. The pointer is still, and the standby's clock
        // says for how long. An idle look fetches nothing.
        let stopped = began + Duration::from_secs(20);
        assert_eq!(watch.look(objects.as_ref(), "shop.owl", stopped).unwrap(), Duration::ZERO);
        let reads = objects.reads();
        let still = watch.look(objects.as_ref(), "shop.owl", stopped + Duration::from_secs(19)).unwrap();
        assert_eq!(still, Duration::from_secs(19));
        assert!(objects.reads() - reads <= 1);

        // Twice the lease has passed: the standby takes over, with every
        // commit the writer acknowledged.
        assert!(still.as_millis() as u64 >= 2 * watch.pointer().unwrap().lease_ms);
        let taken =
            ObjectFileSystem::take_over(Arc::new(SimulatedFileSystem::new(812)), objects.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let next = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, taken.clone()).unwrap();
        assert_eq!(codes(&next), [0, 1, 2, 3, 4]);
        // What the old writer said of itself is gone from the pointer
        // until the new one speaks.
        let pointer = Published::pointer_of(objects.as_ref(), "shop.owl").unwrap().unwrap();
        assert_eq!((pointer.address.as_str(), pointer.lease_ms), ("", 0));
        taken.renew_lease("http://two:7878", lease).unwrap();
        let pointer = Published::pointer_of(objects.as_ref(), "shop.owl").unwrap().unwrap();
        assert_eq!(pointer.address, "http://two:7878");

        // The old writer wakes. Its renewal is refused, and it is told
        // why; so is every renewal after.
        let refused = filesystem.renew_lease("http://one:7878", lease).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(filesystem.renew_lease("http://one:7878", lease).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let pointer = Published::pointer_of(objects.as_ref(), "shop.owl").unwrap().unwrap();
        assert_eq!(pointer.address, "http://two:7878");

        // With the object store away a renewal fails and nothing is lost:
        // the next one, with it back, is taken.
        objects.fail(true);
        assert_ne!(taken.renew_lease("http://two:7878", lease).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        objects.fail(false);
        taken.renew_lease("http://two:7878", lease).unwrap();
    }

    #[test]
    fn a_part_no_root_lists_is_removed_from_the_object_store() {
        let local = Arc::new(SimulatedFileSystem::new(805));
        let objects = Arc::new(MemoryObjectStore::new());
        objects.put("shop.owl.part.900", &mut &b"left behind"[..], 11).unwrap();
        let filesystem = layered(&local, &objects, 8 << 20);

        let listed = filesystem.list_dir(Path::new("")).unwrap();
        assert_eq!(listed, [PathBuf::from("shop.owl.part.900")]);
        assert!(filesystem.exists(Path::new("shop.owl.part.900")));
        assert_eq!(filesystem.file_size(Path::new("shop.owl.part.900")).unwrap(), 11);
        filesystem.remove(Path::new("shop.owl.part.900")).unwrap();
        assert!(objects.list("").unwrap().is_empty());
        assert!(!filesystem.exists(Path::new("shop.owl.part.900")));
    }

    /// A writer's database with rows 0..300 checkpointed and 300 in the
    /// log, and the file system it was opened with.
    fn written(seed: u64, objects: &Arc<MemoryObjectStore>) -> (RustStore, Arc<ObjectFileSystem>) {
        let local = Arc::new(SimulatedFileSystem::new(seed));
        let filesystem = layered(&local, objects, 8 << 20);
        let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        for number in 0..300 {
            store.put_document(&event(number)).unwrap();
        }
        store.checkpoint().unwrap();
        store.put_document(&event(300)).unwrap();
        (store, filesystem)
    }

    /// Open the database as last published, on a machine of its own.
    fn read(seed: u64, objects: &Arc<MemoryObjectStore>) -> (RustStore, Arc<SimulatedFileSystem>) {
        let machine = Arc::new(SimulatedFileSystem::new(seed));
        let (filesystem, _) =
            ObjectFileSystem::reader(machine.clone(), objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem).unwrap();
        (store, machine)
    }

    #[test]
    fn a_reader_opens_from_the_object_store_alone() {
        let objects = Arc::new(MemoryObjectStore::new());
        let (writer, filesystem) = written(810, &objects);
        let published = writer.publish(&filesystem).unwrap();
        assert_eq!(published.number, 1);
        assert_eq!(published.committed_lsn, writer.committed_lsn());

        let before = objects.list("").unwrap();
        let (reader, machine) = read(811, &objects);
        // Checkpointed rows and the one that was only in the log.
        assert_eq!(codes(&reader), (0..=300).collect::<Vec<_>>());
        let fetched_parts = machine
            .list_dir(Path::new(""))
            .unwrap()
            .iter()
            .filter(|path| part_key(Path::new(""), path).is_some())
            .count();
        assert_eq!(fetched_parts, 0, "a reader fetches blocks of a part, not the part");

        // Whatever the reader does stays with the reader.
        reader.put_document(&event(999)).unwrap();
        reader.checkpoint().unwrap();
        drop(reader);
        assert_eq!(objects.list("").unwrap(), before);
        assert_eq!(codes(&writer), (0..=300).collect::<Vec<_>>());
    }

    #[test]
    fn a_reader_sees_what_was_published_and_no_later() {
        let objects = Arc::new(MemoryObjectStore::new());
        let (writer, filesystem) = written(812, &objects);
        writer.publish(&filesystem).unwrap();
        let (first, _) = read(813, &objects);

        for number in 301..400 {
            writer.put_document(&event(number)).unwrap();
        }
        writer.checkpoint().unwrap();
        assert_eq!(codes(&first), (0..=300).collect::<Vec<_>>(), "unpublished writes are not seen");

        assert_eq!(writer.publish(&filesystem).unwrap().number, 2);
        let (second, _) = read(814, &objects);
        assert_eq!(codes(&second), (0..400).collect::<Vec<_>>());
        // The reader of the publication before goes on working.
        assert_eq!(codes(&first), (0..=300).collect::<Vec<_>>());
    }

    #[test]
    fn publications_before_the_last_two_are_deleted_with_their_parts() {
        let objects = Arc::new(MemoryObjectStore::new());
        let (writer, filesystem) = written(815, &objects);
        writer.publish(&filesystem).unwrap();
        let first_parts: Vec<String> =
            objects.list("").unwrap().into_iter().filter(|key| !key.contains('@') && key.contains(".part.")).collect();
        assert!(!first_parts.is_empty());

        // Rewrite every row twice over, so that the first part is listed
        // by no root, and publish each time.
        for round in 0..3 {
            for number in 0..=300 {
                let mut changed = event(number);
                changed.fields.insert("round".into(), Value::Integer(round));
                writer.put_document(&changed).unwrap();
            }
            writer.checkpoint().unwrap();
            writer.wait_for_maintenance().unwrap();
            writer.reclaim_obsolete_files().unwrap();
            writer.publish(&filesystem).unwrap();
        }

        let keys = objects.list("").unwrap();
        let numbers: std::collections::BTreeSet<u64> =
            keys.iter().filter_map(|key| Published::number_of("shop.owl", key)).collect();
        assert_eq!(numbers.into_iter().collect::<Vec<_>>(), [3, 4], "the last two publications are kept");
        for part in &first_parts {
            assert!(!keys.contains(part), "'{part}' is listed by no kept publication and is still there");
        }
        // And a reader of the newest has every part it needs.
        let (reader, _) = read(816, &objects);
        assert_eq!(codes(&reader), (0..=300).collect::<Vec<_>>());
    }

    #[test]
    fn a_database_that_was_never_published_cannot_be_read() {
        let objects = Arc::new(MemoryObjectStore::new());
        let (_writer, _filesystem) = written(817, &objects);
        let machine = Arc::new(SimulatedFileSystem::new(818));
        let error = ObjectFileSystem::reader(machine, objects.clone(), "", "shop.owl", 8 << 20).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_writer_that_starts_again_keeps_parts_a_reader_may_need() {
        let objects = Arc::new(MemoryObjectStore::new());
        let local = Arc::new(SimulatedFileSystem::new(819));
        {
            let filesystem = layered(&local, &objects, 8 << 20);
            let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
            for number in 0..300 {
                store.put_document(&event(number)).unwrap();
            }
            store.checkpoint().unwrap();
            store.publish(&filesystem).unwrap();
        }
        let (reader, _) = read(820, &objects);

        // A new process: it has published nothing itself.
        let filesystem = layered(&local, &objects, 8 << 20);
        let part = objects.list("").unwrap().into_iter().find(|key| key.ends_with(".part.1") || key.contains(".part.")).unwrap();
        let part = part.split('@').next().unwrap().to_string();
        filesystem.remove(Path::new(&part)).unwrap();
        assert!(objects.len(&part).unwrap().is_some(), "the published part waits for a later publication");
        assert!(!filesystem.exists(Path::new(&part)), "to the writer it is gone");
        assert_eq!(codes(&reader), (0..300).collect::<Vec<_>>());
    }

    fn conditional_changes_are_one_step(store: &dyn ObjectStore) {
        assert_eq!(store.version("a").unwrap(), None);
        // Only if nothing is there.
        let first = store.put_if("a", &mut &b"one"[..], 3, None).unwrap().expect("nothing was there");
        assert_eq!(store.put_if("a", &mut &b"two"[..], 3, None).unwrap(), None);
        assert_eq!(store.version("a").unwrap().as_deref(), Some(first.as_str()));

        // Only if it is the object last seen.
        let second = store.put_if("a", &mut &b"two"[..], 3, Some(&first)).unwrap().expect("it was as seen");
        assert_ne!(first, second);
        assert_eq!(store.put_if("a", &mut &b"six"[..], 3, Some(&first)).unwrap(), None);
        let mut held = [0u8; 3];
        store.read_at("a", 0, &mut held).unwrap();
        assert_eq!(&held, b"two");

        assert!(!store.delete_if("a", &first).unwrap());
        assert!(store.delete_if("a", &second).unwrap());
        assert_eq!(store.version("a").unwrap(), None);
        assert!(!store.delete_if("a", &second).unwrap());
    }

    #[test]
    fn both_stores_change_an_object_only_if_it_is_as_last_seen() {
        conditional_changes_are_one_step(&MemoryObjectStore::new());
        let directory = tempfile::TempDir::new().unwrap();
        let store = DirectoryObjectStore::new(directory.path()).unwrap();
        conditional_changes_are_one_step(&store);
        assert!(store.list("").unwrap().is_empty(), "the lock is not an object");
    }

    /// Open the database as its writer on the machine `local`.
    fn write(local: &Arc<SimulatedFileSystem>, objects: &Arc<MemoryObjectStore>) -> (RustStore, Arc<ObjectFileSystem>) {
        let filesystem = ObjectFileSystem::writer(local.clone(), objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let store = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        (store, filesystem)
    }

    #[test]
    fn a_database_has_one_writer() {
        let objects = Arc::new(MemoryObjectStore::new());
        let first = Arc::new(SimulatedFileSystem::new(830));
        let (store, filesystem) = write(&first, &objects);
        for number in 0..100 {
            store.put_document(&event(number)).unwrap();
        }
        store.checkpoint().unwrap();
        store.publish(&filesystem).unwrap();
        drop(store);

        // Another machine cannot simply start writing it.
        let second = Arc::new(SimulatedFileSystem::new(831));
        let refused = ObjectFileSystem::writer(second, objects.clone(), "", "shop.owl", 8 << 20).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);

        // The machine that wrote it carries on, under a new number, and
        // finds the parts it put under the old one.
        let (store, filesystem) = write(&first, &objects);
        assert_eq!(codes(&store), (0..100).collect::<Vec<_>>());
        assert!(filesystem.drop_local_parts().unwrap() > 0);
        drop(store);
        let (store, _) = write(&first, &objects);
        assert_eq!(codes(&store), (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn a_writer_that_was_replaced_cannot_harm_the_one_that_replaced_it() {
        let objects = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(832));
        let (old, old_filesystem) = write(&old_machine, &objects);
        for number in 0..100 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();
        // Committed and never published: it does not cross.
        old.put_document(&event(100)).unwrap();

        // A second machine takes the database over from the publication.
        let new_machine = Arc::new(SimulatedFileSystem::new(833));
        let new_filesystem =
            ObjectFileSystem::take_over(new_machine.clone(), objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem.clone()).unwrap();
        assert_eq!(codes(&new), (0..100).collect::<Vec<_>>());
        for number in 200..300 {
            new.put_document(&event(number)).unwrap();
        }
        new.checkpoint().unwrap();
        new.publish(&new_filesystem).unwrap();
        let expected: Vec<i64> = (0..100).chain(200..300).collect();

        // The old writer does not know. It rewrites everything, makes
        // checkpoints, clears out what it thinks is unused, and tries to
        // publish. None of it may reach what the new writer relies on.
        for round in 0..3 {
            for number in 0..=100 {
                let mut changed = event(number);
                changed.fields.insert("round".into(), Value::Integer(round));
                old.put_document(&changed).unwrap();
            }
            let _ = old.checkpoint();
            let _ = old.wait_for_maintenance();
            let _ = old.reclaim_obsolete_files();
            let refused = old.publish(&old_filesystem).err().expect("a replaced writer cannot publish");
            assert!(refused.to_string().contains("taken over"), "{refused}");
        }
        // Once told, it writes nothing more to the object store.
        let before = objects.list("").unwrap();
        old.put_document(&event(101)).unwrap();
        assert!(old.checkpoint().is_err());
        assert_eq!(objects.list("").unwrap(), before);

        // The new writer's database is whole: to itself, to a reader,
        // and after it starts again with its parts only in the store.
        assert_eq!(codes(&new), expected);
        let (reader, _) = read(834, &objects);
        assert_eq!(codes(&reader), expected);
        new.checkpoint().unwrap();
        new.publish(&new_filesystem).unwrap();
        drop(new);
        let (new, new_filesystem) = write(&new_machine, &objects);
        // Whatever parts it holds locally, if any, go.
        new_filesystem.drop_local_parts().unwrap();
        drop(new);
        let (new, _) = write(&new_machine, &objects);
        assert_eq!(codes(&new), expected);

        // And the old machine cannot come back as the writer.
        drop(old);
        let refused =
            ObjectFileSystem::writer(old_machine, objects.clone(), "", "shop.owl", 8 << 20).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn there_is_nothing_to_take_over_before_a_publication() {
        let objects = Arc::new(MemoryObjectStore::new());
        let first = Arc::new(SimulatedFileSystem::new(835));
        let (store, _) = write(&first, &objects);
        store.put_document(&event(1)).unwrap();
        store.checkpoint().unwrap();

        let second = Arc::new(SimulatedFileSystem::new(836));
        let refused =
            ObjectFileSystem::take_over(second.clone(), objects.clone(), "", "shop.owl", 8 << 20).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound);
        // And a claim that was never published is not something to read.
        let unread = ObjectFileSystem::reader(second, objects.clone(), "", "shop.owl", 8 << 20).err().unwrap();
        assert_eq!(unread.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_store_asked_to_publishes_after_each_checkpoint() {
        let objects = Arc::new(MemoryObjectStore::new());
        let machine = Arc::new(SimulatedFileSystem::new(840));
        let (store, filesystem) = write(&machine, &objects);
        store.publish_after_checkpoints(filesystem).unwrap();
        // Nothing is published for being asked.
        assert!(Published::newest(objects.as_ref(), "shop.owl").unwrap().is_none());

        for number in 0..100 {
            store.put_document(&event(number)).unwrap();
        }
        store.checkpoint().unwrap();
        assert_eq!(Published::newest(objects.as_ref(), "shop.owl").unwrap().unwrap().number, 1);
        let (reader, _) = read(841, &objects);
        assert_eq!(codes(&reader), (0..100).collect::<Vec<_>>());

        // Writes alone publish nothing; the next checkpoint does.
        for number in 100..150 {
            store.put_document(&event(number)).unwrap();
        }
        store.wait_for_maintenance().unwrap();
        assert_eq!(Published::newest(objects.as_ref(), "shop.owl").unwrap().unwrap().number, 1);
        store.compact().unwrap();
        assert_eq!(Published::newest(objects.as_ref(), "shop.owl").unwrap().unwrap().number, 2);
        let (reader, _) = read(842, &objects);
        assert_eq!(codes(&reader), (0..150).collect::<Vec<_>>());
    }

    #[test]
    fn a_publication_that_fails_does_not_fail_its_checkpoint() {
        let objects = Arc::new(MemoryObjectStore::new());
        let machine = Arc::new(SimulatedFileSystem::new(843));
        let (store, filesystem) = write(&machine, &objects);
        for number in 0..100 {
            store.put_document(&event(number)).unwrap();
        }
        store.checkpoint().unwrap();
        store.publish(&filesystem).unwrap();

        // Another machine takes the database over. This store can no
        // longer publish, and its checkpoints are still its own to make.
        let other = Arc::new(SimulatedFileSystem::new(844));
        ObjectFileSystem::take_over(other, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        store.publish_after_checkpoints(filesystem).unwrap();
        store.put_document(&event(100)).unwrap();
        store.checkpoint().expect("an incremental checkpoint puts no part and is made");
        let status = store.maintenance_status().unwrap();
        assert!(
            status.last_error.as_deref().is_some_and(|error| error.contains("taken over")),
            "the failed publication is on record: {:?}",
            status.last_error
        );
    }

    #[test]
    fn what_a_replaced_writer_left_behind_is_cleared_away() {
        let objects = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(850));
        let (old, old_filesystem) = write(&old_machine, &objects);
        for number in 0..200 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();

        let new_machine = Arc::new(SimulatedFileSystem::new(851));
        let new_filesystem =
            ObjectFileSystem::take_over(new_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem.clone()).unwrap();

        // The old writer goes on: it rewrites everything into a new part,
        // which nothing will ever list.
        for number in 0..200 {
            let mut changed = event(number);
            changed.fields.insert("round".into(), Value::Integer(1));
            old.put_document(&changed).unwrap();
        }
        let _ = old.compact();
        drop(old);
        let parts = |objects: &MemoryObjectStore| -> Vec<String> {
            objects.list("").unwrap().into_iter().filter(|key| key.contains(".part.") && key.contains('~')).collect()
        };
        let left = parts(&objects);
        assert!(left.iter().any(|key| key.ends_with("~1")), "the old writer put parts: {left:?}");

        // The new writer rewrites everything too, so that the part it
        // began from is listed by nothing, and publishes. After its
        // second publication both kept publications are its own.
        for round in 2..=3 {
            for number in 0..200 {
                let mut changed = event(number);
                changed.fields.insert("round".into(), Value::Integer(round));
                new.put_document(&changed).unwrap();
            }
            new.compact_and_reclaim().unwrap();
            new.wait_for_maintenance().unwrap();
            new.publish(&new_filesystem).unwrap();
        }
        // One more, for the part it began from to stop waiting.
        new.put_document(&event(999)).unwrap();
        new.checkpoint().unwrap();
        new.publish(&new_filesystem).unwrap();

        let left = parts(&objects);
        assert!(left.iter().all(|key| !key.ends_with("~1")), "nothing of the old writer's is left: {left:?}");
        // And what the new writer needs is all there.
        let (reader, _) = read(852, &objects);
        assert_eq!(codes(&reader), (0..200).chain(999..1000).collect::<Vec<_>>());
        assert_eq!(codes(&new), (0..200).chain(999..1000).collect::<Vec<_>>());
    }

    #[test]
    fn a_reader_that_keeps_its_cache_does_not_fetch_a_part_twice() {
        let objects = Arc::new(MemoryObjectStore::new());
        let (writer, filesystem) = written(860, &objects);
        writer.publish(&filesystem).unwrap();

        let machine = Arc::new(SimulatedFileSystem::new(861));
        let cache = PartCache::new(machine.clone(), "cache", 8 << 20).unwrap();
        let open = |copy: &str| {
            let (filesystem, _) =
                ObjectFileSystem::reader_sharing(machine.clone(), objects.clone(), copy, "shop.owl", &cache).unwrap();
            RustStore::new_with_fs(Path::new(copy).join("shop.owl"), 64 << 20, filesystem).unwrap()
        };
        let first = open("copy-0");
        assert_eq!(codes(&first), (0..=300).collect::<Vec<_>>());
        let held = cache.bytes();
        assert!(held > 0);

        // A later publication lists the same part. A second copy, opened
        // beside the first, reads it from what the first one fetched.
        writer.put_document(&event(301)).unwrap();
        writer.publish(&filesystem).unwrap();
        let before = objects.bytes_read();
        let second = open("copy-1");
        assert_eq!(codes(&second), (0..=301).collect::<Vec<_>>());
        let with_cache = objects.bytes_read() - before;
        assert_eq!(cache.bytes(), held, "nothing more was fetched into the cache");

        // The same copy opened with a cache of its own fetches the part.
        let before = objects.bytes_read();
        let alone = Arc::new(SimulatedFileSystem::new(862));
        let (filesystem, _) = ObjectFileSystem::reader(alone, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let third = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem).unwrap();
        assert_eq!(codes(&third), (0..=301).collect::<Vec<_>>());
        let without_cache = objects.bytes_read() - before;
        assert!(
            with_cache + held <= without_cache,
            "sharing read {with_cache} bytes and not sharing read {without_cache}, with {held} cached"
        );
        // The first copy is untouched by the second.
        assert_eq!(codes(&first), (0..=300).collect::<Vec<_>>());
    }

    /// A part of `blocks` megabytes in the store, each byte told from its
    /// place, and a way to read it through a cache on `machine`.
    fn remote_part(blocks: u64) -> (Arc<MemoryObjectStore>, Vec<u8>) {
        let objects = Arc::new(MemoryObjectStore::new());
        let bytes: Vec<u8> = (0..blocks * BLOCK + 777).map(|at| (at % 251) as u8 ^ (at / BLOCK) as u8).collect();
        objects.put("shop.owl.part.7~3", &mut &bytes[..], bytes.len() as u64).unwrap();
        (objects, bytes)
    }

    fn through(objects: &Arc<dyn ObjectStore>, cache: &PartCache, key: &str, len: u64) -> RemotePart {
        RemotePart {
            key: key.to_string(),
            len,
            objects: objects.clone(),
            cache: cache.0.clone(),
            position: 0,
            next: AtomicU64::new(u64::MAX),
        }
    }

    fn read_whole(part: &RemotePart, step: usize) -> Vec<u8> {
        let mut out = vec![0u8; part.len as usize];
        let mut at = 0;
        while at < out.len() {
            let room = step.min(out.len() - at);
            let count = part.read_at(&mut out[at..at + room], at as u64).unwrap();
            assert!(count > 0);
            at += count;
        }
        out
    }

    #[test]
    fn a_cache_made_again_still_has_its_blocks() {
        let (memory, bytes) = remote_part(6);
        let objects: Arc<dyn ObjectStore> = memory.clone();
        let machine = Arc::new(SimulatedFileSystem::new(880));
        let cache = PartCache::new(machine.clone(), "cache", 32 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        assert_eq!(read_whole(&part, 300_000), bytes);
        let (held, fetched) = (cache.bytes(), memory.reads());
        assert_eq!(held, bytes.len() as u64);
        drop((part, cache));

        // The node starts again. Its cache has what it had, and the part is
        // read without one request to the store.
        let cache = PartCache::new(machine.clone(), "cache", 32 << 20).unwrap();
        assert_eq!(cache.bytes(), held);
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        assert_eq!(read_whole(&part, 300_000), bytes);
        assert_eq!(memory.reads(), fetched, "nothing was fetched again");

        // Made again with room for less, it keeps what fits and no more.
        drop((part, cache));
        let cache = PartCache::new(machine, "cache", 2 << 20).unwrap();
        assert!(cache.bytes() <= 2 << 20 && cache.bytes() > 0, "{}", cache.bytes());
    }

    #[test]
    fn a_block_a_crash_left_short_is_fetched_again_and_one_without_a_claim_is_dropped() {
        let (memory, bytes) = remote_part(3);
        memory.put("shop.owl.part.9", &mut &bytes[..], bytes.len() as u64).unwrap();
        let objects: Arc<dyn ObjectStore> = memory.clone();
        let machine = Arc::new(SimulatedFileSystem::new(881));
        let cache = PartCache::new(machine.clone(), "cache", 32 << 20).unwrap();
        for key in ["shop.owl.part.7~3", "shop.owl.part.9"] {
            assert_eq!(read_whole(&through(&objects, &cache, key, bytes.len() as u64), 1 << 20), bytes);
        }
        drop(cache);

        // Power is lost, and a block's file is there with half its bytes.
        let torn = Path::new("cache").join(format!("shop.owl.part.7~3{CACHED}1"));
        let options = FileOptions { read: true, write: true, create: false, truncate: false, append: false };
        machine.open_with_options(&torn, &options).unwrap().set_len(BLOCK / 2).unwrap();
        // And another has every byte but one as it was.
        let wrong = Path::new("cache").join(format!("shop.owl.part.7~3{CACHED}2"));
        machine.open_with_options(&wrong, &options).unwrap().write_at(&[0xff], 12).unwrap();

        let cache = PartCache::new(machine.clone(), "cache", 32 << 20).unwrap();
        // The part put without a claim can be put again under its name, so
        // nothing of it is believed.
        assert!(!cache.0.has("shop.owl.part.9", 0));
        assert!(cache.0.has("shop.owl.part.7~3", 0));
        let before = memory.reads();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        assert_eq!(read_whole(&part, 100_000), bytes, "what is read is what is in the store");
        assert_eq!(memory.reads(), before + 2, "the two blocks that were not sound, and no other");
        // What was fetched again is sound, and is kept.
        assert_eq!(read_whole(&part, 100_000), bytes);
        assert_eq!(memory.reads(), before + 2);
    }

    #[test]
    fn making_room_drops_a_block_not_read_lately() {
        let (memory, bytes) = remote_part(5);
        let objects: Arc<dyn ObjectStore> = memory.clone();
        let cache = PartCache::new(Arc::new(SimulatedFileSystem::new(882)), "cache", 3 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        let mut one = [0u8; 1];
        for block in [0, 1, 2] {
            part.read_block(block, 0, &mut one).unwrap();
        }
        // The first is read again, and then there is one more than fits.
        part.read_block(0, 5, &mut one).unwrap();
        part.read_block(3, 0, &mut one).unwrap();
        let kept: Vec<u64> = (0..5).filter(|block| cache.0.has("shop.owl.part.7~3", *block)).collect();
        assert_eq!(kept, [0, 2, 3], "the one read again was passed over, and the next was dropped");
        assert!(cache.bytes() <= 3 << 20);
    }

    #[test]
    fn a_part_read_in_order_is_fetched_several_blocks_to_a_request() {
        let (memory, bytes) = remote_part(20);
        let objects: Arc<dyn ObjectStore> = memory.clone();
        let cache = PartCache::new(Arc::new(SimulatedFileSystem::new(883)), "cache", 64 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        let before = memory.reads();
        assert_eq!(read_whole(&part, 64 * 1024), bytes);
        let requests = memory.reads() - before;
        assert!(requests <= 8, "{requests} requests for 21 blocks read in order");

        // A read of many blocks at once asks for them eight to a request.
        let cache = PartCache::new(Arc::new(SimulatedFileSystem::new(884)), "cache", 64 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        let before = memory.reads();
        assert_eq!(read_whole(&part, 16 << 20), bytes);
        let requests = memory.reads() - before;
        assert!(requests <= 4, "{requests} requests for 21 blocks read sixteen at a time");

        // With a cache that holds one block, it is one block to a request,
        // as it has to be.
        let cache = PartCache::new(Arc::new(SimulatedFileSystem::new(885)), "cache", 1 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        assert_eq!(read_whole(&part, 64 * 1024), bytes);
    }

    /// A store where a read takes a while and several may be made at once.
    struct Far {
        near: Arc<MemoryObjectStore>,
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
    }

    impl ObjectStore for Far {
        fn put(&self, key: &str, source: &mut dyn Read, len: u64) -> io::Result<()> {
            self.near.put(key, source, len)
        }
        fn read_at(&self, key: &str, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
            let read = self.near.read_at(key, offset, buffer);
            self.now.fetch_sub(1, Ordering::SeqCst);
            read
        }
        fn len(&self, key: &str) -> io::Result<Option<u64>> {
            self.near.len(key)
        }
        fn delete(&self, key: &str) -> io::Result<()> {
            self.near.delete(key)
        }
        fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
            self.near.list(prefix)
        }
        fn version(&self, key: &str) -> io::Result<Option<String>> {
            self.near.version(key)
        }
        fn put_if(&self, key: &str, source: &mut dyn Read, len: u64, expected: Option<&str>) -> io::Result<Option<String>> {
            self.near.put_if(key, source, len, expected)
        }
        fn delete_if(&self, key: &str, expected: &str) -> io::Result<bool> {
            self.near.delete_if(key, expected)
        }
        fn at_once(&self) -> usize {
            4
        }
    }

    #[test]
    fn a_store_that_is_far_away_is_asked_for_several_runs_at_once() {
        let (memory, bytes) = remote_part(40);
        let far = Arc::new(Far { near: memory.clone(), now: Default::default(), most: Default::default() });
        let objects: Arc<dyn ObjectStore> = far.clone();
        let cache = PartCache::new(Arc::new(SimulatedFileSystem::new(886)), "cache", 128 << 20).unwrap();
        let part = through(&objects, &cache, "shop.owl.part.7~3", bytes.len() as u64);
        let before = memory.reads();
        assert_eq!(read_whole(&part, 64 << 20), bytes);
        let requests = memory.reads() - before;
        // Counted, not timed: how long it takes depends on what else the
        // machine is doing.
        assert_eq!(far.most.load(Ordering::SeqCst), 4, "as many at once as the store takes, and no more");
        assert!(requests <= 7, "{requests} requests for 41 blocks, where one each would be 41");
    }

    #[test]
    fn wal_replication_preserves_unpublished_commits_across_total_disk_loss_and_take_over() {
        let objects = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(870));
        let (old, old_filesystem) = write(&old_machine, &objects);
        old.replicate_wal(old_filesystem.clone()).unwrap();
        for number in 0..50 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();

        // Commit more rows after the last publication, then lose the old
        // machine completely without publishing again.
        for number in 50..100 {
            old.put_document(&event(number)).unwrap();
        }
        let chunk_count_before = objects
            .list(&wal_chunk_prefix("shop.owl"))
            .unwrap()
            .len();
        assert!(chunk_count_before > 0, "committed frames must be shipped to object store");
        drop(old);
        drop(old_filesystem);
        drop(old_machine);

        let new_machine = Arc::new(SimulatedFileSystem::new(871));
        let new_filesystem =
            ObjectFileSystem::take_over(new_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem.clone()).unwrap();
        assert_eq!(codes(&new), (0..100).collect::<Vec<_>>());

        // Publishing from the new writer cleans up WAL chunks already covered
        // by the published checkpoint.
        new.checkpoint().unwrap();
        new.publish(&new_filesystem).unwrap();
        // What stays is where the new writer closed the old one's log:
        // an empty object under the name of the old writer's next piece,
        // kept so that the old writer, should it still be running, can
        // never ship that piece.
        let chunks_after_publish = objects.list(&wal_chunk_prefix("shop.owl")).unwrap();
        assert_eq!(chunks_after_publish, [wal_chunk_key("shop.owl", 1, 101)], "{chunks_after_publish:?}");
        assert!(read_whole_object(objects.as_ref(), &chunks_after_publish[0]).unwrap().is_empty());
    }

    #[test]
    fn fenced_writer_cannot_ack_replicated_wal_commits_after_take_over() {
        let objects = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(872));
        let (old, old_filesystem) = write(&old_machine, &objects);
        old.replicate_wal(old_filesystem.clone()).unwrap();
        for number in 0..20 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();

        for number in 20..30 {
            old.put_document(&event(number)).unwrap();
        }

        let new_machine = Arc::new(SimulatedFileSystem::new(873));
        let new_filesystem =
            ObjectFileSystem::take_over(new_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem).unwrap();
        assert_eq!(codes(&new), (0..30).collect::<Vec<_>>());

        // The fenced old writer must fail to acknowledge any new commit.
        let refused = old.put_document(&event(30)).err().expect("fenced writer must not ack commits");
        assert!(refused.to_string().contains("taken over") || refused.to_string().contains("durable"), "{refused}");
        assert_eq!(codes(&new), (0..30).collect::<Vec<_>>());
    }

    /// An object store that does something of the test's just before the
    /// first time a log is closed: what another machine might do in the
    /// moment between a take-over reading the log and closing it.
    struct JustBeforeClosing {
        inner: Arc<MemoryObjectStore>,
        first: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl ObjectStore for JustBeforeClosing {
        fn put(&self, key: &str, source: &mut dyn Read, len: u64) -> io::Result<()> {
            self.inner.put(key, source, len)
        }
        fn read_at(&self, key: &str, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
            self.inner.read_at(key, offset, buffer)
        }
        fn len(&self, key: &str) -> io::Result<Option<u64>> {
            self.inner.len(key)
        }
        fn delete(&self, key: &str) -> io::Result<()> {
            self.inner.delete(key)
        }
        fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
            self.inner.list(prefix)
        }
        fn version(&self, key: &str) -> io::Result<Option<String>> {
            self.inner.version(key)
        }
        fn put_if(
            &self,
            key: &str,
            source: &mut dyn Read,
            len: u64,
            expected: Option<&str>,
        ) -> io::Result<Option<String>> {
            if len == 0 && key.contains(".walchunk.") {
                if let Some(first) = self.first.lock().unwrap().take() {
                    first();
                }
            }
            self.inner.put_if(key, source, len, expected)
        }
        fn delete_if(&self, key: &str, expected: &str) -> io::Result<bool> {
            self.inner.delete_if(key, expected)
        }
    }

    #[test]
    fn a_commit_is_one_request_and_a_take_over_closes_the_log_however_the_two_race() {
        use super::super::s3::{S3Config, S3ObjectStore, SimulatedS3};

        // Counted on a store that counts: after a writer's first piece,
        // each commit is one request to the object store.
        let s3 = Arc::new(SimulatedS3::new("owl-test", false, 895));
        let config = S3Config::aws("owl-test", "us-east-1", "key", "secret");
        let counted: Arc<dyn ObjectStore> =
            Arc::new(S3ObjectStore::new(config, s3.clone(), Arc::new(|| 1_700_000_000), 895));
        let filesystem =
            ObjectFileSystem::writer(Arc::new(SimulatedFileSystem::new(896)), counted.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let writer = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        writer.replicate_wal(filesystem.clone()).unwrap();
        writer.put_document(&event(0)).unwrap();
        let before = s3.requests().0;
        for number in 1..11 {
            writer.put_document(&event(number)).unwrap();
        }
        assert_eq!(s3.requests().0 - before, 10, "ten commits, ten requests");

        // Now the race. The old writer has shipped commits 1 to 30. A
        // take-over reads them, and just before it closes the log the
        // old writer ships two more, and is told both are safe.
        let memory = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(897));
        let (old, old_filesystem) = write(&old_machine, &memory);
        old.replicate_wal(old_filesystem.clone()).unwrap();
        for number in 0..20 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();
        for number in 20..30 {
            old.put_document(&event(number)).unwrap();
        }
        let old = Arc::new(old);
        let late = old.clone();
        let racing: Arc<dyn ObjectStore> = Arc::new(JustBeforeClosing {
            inner: memory.clone(),
            first: Mutex::new(Some(Box::new(move || {
                late.put_document(&event(30)).expect("shipped before the log was closed");
                late.put_document(&event(31)).expect("shipped before the log was closed");
                late.wait_until_durable().expect("and acknowledged");
            }))),
        });
        let new_filesystem =
            ObjectFileSystem::take_over(Arc::new(SimulatedFileSystem::new(898)), racing, "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem.clone()).unwrap();
        // Both were acknowledged, so the new writer has both: it found
        // the name of the next piece taken, read the piece, and closed
        // the log after it.
        assert_eq!(codes(&new), (0..32).collect::<Vec<_>>());

        // The log is closed now. The old writer's next commit is refused
        // by the one request that would have shipped it, and it stays so.
        let refused = old.put_document(&event(32)).expect_err("the log is closed");
        assert!(refused.to_string().contains("taken over") || refused.to_string().contains("durable"), "{refused}");
        assert!(old.wait_until_durable().is_err());
        new.replicate_wal(new_filesystem.clone()).unwrap();
        new.put_document(&event(40)).unwrap();
        assert_eq!(codes(&new).len(), 33);

        // A third machine takes over from the second and finds what the
        // second shipped, and nothing of what the first was refused.
        let third =
            ObjectFileSystem::take_over(Arc::new(SimulatedFileSystem::new(899)), memory.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let third = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, third).unwrap();
        let mut expected: Vec<i64> = (0..32).collect();
        expected.push(40);
        assert_eq!(codes(&third), expected);
        assert!(new.put_document(&event(41)).is_err(), "the second is closed in its turn");
    }

    #[test]
    fn a_chunk_put_by_a_replaced_writer_is_not_taken_for_the_new_writers() {
        let objects = Arc::new(MemoryObjectStore::new());
        let old_machine = Arc::new(SimulatedFileSystem::new(877));
        let (old, old_filesystem) = write(&old_machine, &objects);
        old.replicate_wal(old_filesystem.clone()).unwrap();
        for number in 0..20 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();
        for number in 20..30 {
            old.put_document(&event(number)).unwrap();
        }

        let second_machine = Arc::new(SimulatedFileSystem::new(878));
        let second_filesystem =
            ObjectFileSystem::take_over(second_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let second = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, second_filesystem.clone()).unwrap();
        second.replicate_wal(second_filesystem.clone()).unwrap();

        // The old writer, not yet knowing, puts the chunk of a commit and
        // is then refused. The chunk stays, under the number of the commit
        // the new writer makes next.
        assert!(old.put_document(&event(900)).is_err());
        second.put_document(&event(30)).unwrap();
        drop(second);
        drop(second_filesystem);

        // A third writer takes what the second acknowledged, and nothing
        // of what the first put after it was replaced.
        let third_machine = Arc::new(SimulatedFileSystem::new(879));
        let third_filesystem =
            ObjectFileSystem::take_over(third_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let third = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, third_filesystem).unwrap();
        assert_eq!(codes(&third), (0..31).collect::<Vec<_>>());
    }

    #[test]
    fn a_reader_that_follows_asks_the_bucket_little_when_nothing_is_new() {
        use super::super::s3::{S3Config, S3ObjectStore, SimulatedS3};

        let s3 = Arc::new(SimulatedS3::new("owl-test", false, 890));
        let config = S3Config::aws("owl-test", "us-east-1", "key", "secret");
        let objects: Arc<dyn ObjectStore> =
            Arc::new(S3ObjectStore::new(config, s3.clone(), Arc::new(|| 1_700_000_000), 890));
        let filesystem =
            ObjectFileSystem::writer(Arc::new(SimulatedFileSystem::new(891)), objects.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let writer = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, filesystem.clone()).unwrap();
        writer.replicate_wal(filesystem.clone()).unwrap();
        for number in 0..20 {
            writer.put_document(&event(number)).unwrap();
        }
        writer.checkpoint().unwrap();
        writer.publish(&filesystem).unwrap();

        let (reading, _) =
            ObjectFileSystem::reader(Arc::new(SimulatedFileSystem::new(892)), objects.clone(), "", "shop.owl", 8 << 20)
                .unwrap();
        let reader = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, reading).unwrap();
        reader.set_read_only(true);
        let mut follower = Follower::default();
        let requests = |work: &mut dyn FnMut()| {
            let before = s3.requests().0;
            work();
            s3.requests().0 - before
        };

        // The first look reads the pointer. After it, a look that finds
        // nothing new is two requests: has the pointer moved, and the
        // names of the pieces of log.
        follower.catch_up(objects.as_ref(), "shop.owl", &reader).unwrap();
        let idle = requests(&mut || {
            follower.catch_up(objects.as_ref(), "shop.owl", &reader).unwrap();
        });
        assert_eq!(idle, 2);

        // Three commits are three pieces: one request each, and the
        // pointer asked about once more before they are applied.
        for number in 20..23 {
            writer.put_document(&event(number)).unwrap();
        }
        let busy = requests(&mut || {
            follower.catch_up(objects.as_ref(), "shop.owl", &reader).unwrap();
        });
        assert_eq!(busy, 2 + 3 + 1);
        assert_eq!(codes(&reader), (0..23).collect::<Vec<_>>());

        // One that remembers nothing reads the pointer whole each time,
        // and the writer's last piece, whose name does not say where it
        // ends. It is still far from the six requests an idle look once
        // took.
        let forgetful = requests(&mut || {
            ObjectFileSystem::catch_up_reader(objects.as_ref(), "shop.owl", &reader).unwrap();
        });
        assert_eq!(forgetful, 3);

        // A publication moves the pointer, and the next look sees it.
        writer.checkpoint().unwrap();
        writer.publish(&filesystem).unwrap();
        assert_eq!(follower.newest(objects.as_ref(), "shop.owl").unwrap().map(|published| published.number), Some(2));
        let unmoved = requests(&mut || {
            follower.newest(objects.as_ref(), "shop.owl").unwrap();
        });
        assert_eq!(unmoved, 1);

        // A server looks for a publication and then catches up. The two
        // together ask about the pointer once.
        let both = requests(&mut || {
            follower.newest(objects.as_ref(), "shop.owl").unwrap();
            follower.catch_up(objects.as_ref(), "shop.owl", &reader).unwrap();
        });
        assert_eq!(both, 2);
    }

    #[test]
    fn wal_replication_survives_simulated_s3_faults_and_take_over() {
        use super::super::s3::{S3Config, S3Faults, S3ObjectStore, SimulatedS3};

        let s3 = Arc::new(SimulatedS3::new("owl-test", false, 874));
        s3.set_faults(S3Faults {
            lost_request: 0.15,
            lost_answer: 0.15,
            ..S3Faults::default()
        });
        let config = S3Config::aws("owl-test", "us-east-1", "key", "secret");
        let objects: Arc<dyn ObjectStore> = Arc::new(S3ObjectStore::new(
            config.clone(),
            s3.clone(),
            Arc::new(|| 1_700_000_000),
            874,
        ));

        let old_machine = Arc::new(SimulatedFileSystem::new(875));
        let old_filesystem =
            ObjectFileSystem::writer(old_machine, objects.clone(), "", "shop.owl", 8 << 20).unwrap();
        let old = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, old_filesystem.clone()).unwrap();
        old.replicate_wal(old_filesystem.clone()).unwrap();
        for number in 0..30 {
            old.put_document(&event(number)).unwrap();
        }
        old.checkpoint().unwrap();
        old.publish(&old_filesystem).unwrap();
        for number in 30..60 {
            old.put_document(&event(number)).unwrap();
        }
        drop(old);
        drop(old_filesystem);

        let objects2: Arc<dyn ObjectStore> = Arc::new(S3ObjectStore::new(
            config,
            s3,
            Arc::new(|| 1_700_000_000),
            875,
        ));
        let new_machine = Arc::new(SimulatedFileSystem::new(876));
        let new_filesystem =
            ObjectFileSystem::take_over(new_machine, objects2, "", "shop.owl", 8 << 20).unwrap();
        let new = RustStore::new_with_fs(Path::new("shop.owl"), 64 << 20, new_filesystem).unwrap();
        assert_eq!(codes(&new), (0..60).collect::<Vec<_>>());
    }

    #[test]
    fn a_read_only_replica_catches_up_live_from_replicated_wal_chunks() {
        let objects = Arc::new(MemoryObjectStore::new());
        let writer_machine = Arc::new(SimulatedFileSystem::new(880));
        let (writer, writer_fs) = write(&writer_machine, &objects);
        writer.replicate_wal(writer_fs.clone()).unwrap();

        for number in 0..25 {
            writer.put_document(&event(number)).unwrap();
        }
        writer.checkpoint().unwrap();
        writer.publish(&writer_fs).unwrap();

        let (reader, _reader_fs) = read(881, &objects);
        reader.set_read_only(true);
        assert_eq!(codes(&reader), (0..25).collect::<Vec<_>>());

        // Writer commits more rows without checkpointing or publishing.
        for number in 25..60 {
            writer.put_document(&event(number)).unwrap();
        }
        writer.put_schema(&crate::schema::Schema::new("late".into(), Default::default())).unwrap();
        assert_eq!(codes(&reader), (0..25).collect::<Vec<_>>());
        assert!(reader.get_schema("late").unwrap().is_none());

        // Reader catches up directly from WAL chunks in the object store
        // without reopening.
        let caught_up_lsn =
            ObjectFileSystem::catch_up_reader(objects.as_ref(), "shop.owl", &reader).unwrap();
        assert!(caught_up_lsn >= 60);
        assert_eq!(codes(&reader), (0..60).collect::<Vec<_>>());

        assert!(reader.get_schema("late").unwrap().is_some(), "the schema it knew is an old one");

        // A second catch-up with nothing new is a no-op.
        let same_lsn =
            ObjectFileSystem::catch_up_reader(objects.as_ref(), "shop.owl", &reader).unwrap();
        assert_eq!(same_lsn, caught_up_lsn);
        assert_eq!(codes(&reader), (0..60).collect::<Vec<_>>());
    }
}
