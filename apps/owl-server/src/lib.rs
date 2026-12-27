//! Owl as a network service.
//!
//! One process owns the database file and answers JSON over HTTP:
//!
//! | Request | Does |
//! |---|---|
//! | `GET /v1/health` | Says the server is up. Needs no token. |
//! | `POST /v1/query` | Runs one OQL statement, with `$name` parameters. |
//! | `POST /v1/insert` | Inserts documents given as JSON, in one commit. |
//! | `POST /v1/script` | Runs an OQL script: schemas, functions, statements. |
//! | `POST /v1/transactions` | Opens a transaction and returns its id. |
//! | `POST /v1/transactions/{id}/commit` | Commits it, or answers 409. |
//! | `POST /v1/transactions/{id}/rollback` | Abandons it. |
//! | `POST /v1/backups` | Takes a backup into the server's backup directory. |
//! | `GET /v1/catalogue` | Says what is in the database: collections, fields, relationships, indexes, functions. |
//! | `POST /v1/check` | Says whether a statement would be accepted, without running it. |
//! | `POST /mcp` | The same four things as tools for a language model: see [`mcp`]. |
//!
//! What each answers with, on success. These shapes are kept: a field may
//! be added to one, and none is renamed or removed.
//!
//! | Request | Answer |
//! |---|---|
//! | `health` | `{"status": "ok", "version": ".."}` |
//! | `query` | `{"rows": [..]}` |
//! | `insert` | `{"inserted": n, "ids": [..]}` |
//! | `script` | `{"rows": [..], "statements": n, "schemas": n, "queries": n, "functions": n}`: the last statement's rows, and how many of each kind ran |
//! | `transactions` | `{"transaction": id}`; commit answers `{"committed": true}` and rollback `{"rolled_back": true}` |
//! | `backups` | `{"name": "..", "bytes": n, "files": n, "committed_lsn": n}` |
//! | `check` | `{"ok": true, "collection": "..", "writes": bool, "parameters": [..]}`, or `{"ok": false, "problem": {..}}` |
//! | `catalogue` | `{"collections": [..], "functions": [{"name", "signature"}], "builtin": [..], "text": ".."}`, where a collection is `{"name", "rows", "fields": [{"name", "type", "refers_to"?}], "relationships": [{"name", "from", "by"}], "indexes": [{"fields", "kind"}]}` |
//!
//! `query` and `insert` take an optional `"transaction": id` and are then
//! part of that transaction. A statement outside a transaction is its own
//! commit and is atomic by itself. A commit answered with 409 and the code
//! `conflict` applied nothing: another commit changed a document the
//! transaction wrote, and the client runs the transaction again.
//!
//! A row is a JSON object with its fields in the order the statement asked
//! for them. A whole row, where none was asked for, is its id and then the
//! rest by name.
//!
//! Every failure is `{"error": {"code": .., "message": ..}}`. One of a
//! statement also carries `"problem"`: the same failure as data a program
//! can act on, with where it is and which names do exist.
//!
//! `query` takes `"read_only": true`, which refuses a statement that would
//! write, and `"max_ms"` and `"max_rows"`, which stop one that costs more.
//!
//! A write sent with an `Idempotency-Key` header is made once however many
//! times it is sent: its answer is kept in the same commit as the write,
//! and the same key again is given that answer. A client that heard no
//! answer can so send the write again. See `Server::once`.

use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use owl_db::error::OQLError;
use owl_db::storage::RustStore;
use owl_db::assist::{self, Problem};
use owl_db::{
    bind_parameters, execute_oql_file_quietly, parse_oql, parse_oql_cached, parse_oql_file, Budget, DocumentStore, PlanCache, QueryExecutor, Value,
};
use serde::Deserialize;
use serde_json::{json, Map, Value as Json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Where a database's parts are kept besides the server's own disk.
#[derive(Clone, Debug)]
pub enum Objects {
    /// A directory: one file for each object. For a bucket that is
    /// mounted, and for trying things out.
    Directory(std::path::PathBuf),
    /// An S3 bucket, or one on a server that speaks S3. `secure` is
    /// whether to use TLS.
    S3 { config: owl_db::storage_engine::S3Config, secure: bool },
}

/// What this server is to a database kept in an object store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Its one writer. It claims the database, and publishes after every
    /// checkpoint so that readers can follow. Refused if another writer
    /// has claimed the database since this directory last wrote it.
    Writer,
    /// Its writer from now on, starting from what was last published,
    /// in place of whichever server was writing it.
    TakeOver,
    /// A reader. It fetches the last publication and serves it. It takes
    /// no writes, and shows what was published when it started.
    Reader,
}

/// A database kept in an object store, and how to open it.
#[derive(Clone, Debug)]
pub struct ObjectOptions {
    pub objects: Objects,
    pub role: Role,
    /// The most the local cache of parts read from the object store may
    /// hold, in bytes.
    pub cache_bytes: u64,
}

fn object_store(objects: &Objects) -> Result<Arc<dyn owl_db::storage_engine::ObjectStore>, String> {
    use owl_db::storage_engine::{DirectoryObjectStore, HttpTransport, S3ObjectStore};
    Ok(match objects {
        Objects::Directory(path) => Arc::new(
            DirectoryObjectStore::new(path).map_err(|error| format!("open {}: {error}", path.display()))?,
        ),
        Objects::S3 { config, secure } => {
            let transport = Arc::new(HttpTransport::new(*secure, Duration::from_secs(60)));
            Arc::new(S3ObjectStore::over(config.clone(), transport))
        }
    })
}

/// The directory a database path is in and the name of its file, with the
/// directory named the way the store will name it.
fn directory_and_name(data: &std::path::Path) -> Result<(std::path::PathBuf, String), String> {
    let data = std::path::absolute(data).map_err(|error| format!("{}: {error}", data.display()))?;
    let directory = data.parent().ok_or("the database path has no directory")?.to_path_buf();
    let name = data
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the database path has no file name")?
        .to_string();
    Ok((directory, name))
}

/// Open the database at `data` with its parts in an object store.
///
/// `data` is where the database's own files are kept on this machine: a
/// writer's log and roots, and the cache of parts it reads. A reader
/// keeps its copies of publications in a directory beside it; see
/// [`Reader`], which this makes and drops for a reader that will not be
/// refreshed.
pub fn open_in_objects(
    data: &std::path::Path,
    max_size_bytes: usize,
    options: &ObjectOptions,
) -> Result<Arc<RustStore>, String> {
    open_in_objects_with_wal_replication(data, max_size_bytes, options, false)
}

/// As [`open_in_objects`], optionally replicating committed WAL frames to
/// the object store before acknowledging durability.
pub fn open_in_objects_with_wal_replication(
    data: &std::path::Path,
    max_size_bytes: usize,
    options: &ObjectOptions,
    replicate_wal: bool,
) -> Result<Arc<RustStore>, String> {
    if options.role == Role::Reader {
        return Ok(Reader::open(data, max_size_bytes, options)?.1);
    }
    Ok(open_writer(data, max_size_bytes, options, replicate_wal)?.0)
}

/// Open the database at `data` as its writer, claiming it or taking it
/// over as `options.role` says, and give with it what renews the
/// writer's lease: see [`WriterLease`].
pub fn open_writer(
    data: &std::path::Path,
    max_size_bytes: usize,
    options: &ObjectOptions,
    replicate_wal: bool,
) -> Result<(Arc<RustStore>, Arc<owl_db::storage_engine::ObjectFileSystem>), String> {
    use owl_db::simulation::filesystem::RealFileSystem;
    use owl_db::storage_engine::ObjectFileSystem;
    if options.role == Role::Reader {
        return Err("a reader is not a writer".to_string());
    }
    let (directory, name) = directory_and_name(data)?;
    let objects = object_store(&options.objects)?;
    let local = Arc::new(RealFileSystem::new());
    let failed = |what: &str, error: std::io::Error| format!("{what} '{name}': {error}");
    let filesystem = match options.role {
        Role::TakeOver => ObjectFileSystem::take_over(local, objects.clone(), &directory, &name, options.cache_bytes)
            .map_err(|error| failed("take over", error))?,
        _ => ObjectFileSystem::writer(local, objects.clone(), &directory, &name, options.cache_bytes)
            .map_err(|error| failed("claim", error))?,
    };
    let store = RustStore::new_with_fs(directory.join(&name), max_size_bytes, filesystem.clone())
        .map_err(|error| format!("open {}: {error}", data.display()))?;
    if replicate_wal {
        store.replicate_wal(filesystem.clone()).map_err(|error| error.to_string())?;
    }
    store.publish_after_checkpoints(filesystem.clone()).map_err(|error| error.to_string())?;
    // A database that has never been published is published now, empty
    // or not: a reader or a standby started beside its first writer then
    // has something to open, and does not have to wait for a checkpoint.
    let published = owl_db::storage_engine::Published::pointer_of(objects.as_ref(), &name)
        .map_err(|error| failed("read the pointer of", error))?
        .is_some_and(|pointer| pointer.number > 0);
    if !published {
        store.checkpoint().map_err(|error| format!("publish {}: {error}", data.display()))?;
    }
    Ok((Arc::new(store), filesystem))
}

/// Whether this server may answer, by its writer's lease.
///
/// A writer that keeps a lease says so in the database's pointer, and a
/// standby that sees the pointer still for twice the lease takes the
/// database over. So a writer that has not renewed within its lease must
/// take itself for replaced: from then it answers nothing, until a
/// renewal is taken again. A server with no lease, and a reader, always
/// may.
#[derive(Clone, Default)]
pub struct LeaseGate(Arc<Mutex<Held>>);

#[derive(Default)]
enum Held {
    /// No lease is kept.
    #[default]
    Free,
    /// The lease holds until then.
    Until(Instant),
    /// Another writer has taken the database.
    Lost(String),
}

impl std::fmt::Debug for LeaseGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LeaseGate")
    }
}

impl LeaseGate {
    /// Why this server may not answer now, if it may not.
    pub fn refusal(&self) -> Option<String> {
        match &*self.0.lock().expect("lease gate") {
            Held::Free => None,
            Held::Until(until) if Instant::now() < *until => None,
            Held::Until(_) => Some(
                "this server's lease on the database has run out and could not be renewed, so another \
                 server may have taken it over; nothing is answered until the lease is renewed"
                    .to_string(),
            ),
            Held::Lost(why) => Some(why.clone()),
        }
    }

    /// Whether another writer has taken the database from this one.
    pub fn lost(&self) -> bool {
        matches!(&*self.0.lock().expect("lease gate"), Held::Lost(_))
    }
}

/// A writer's lease on a database kept in an object store, and how it is
/// renewed. Call [`WriterLease::renew`] a few times within each lease.
#[derive(Clone)]
pub struct WriterLease {
    filesystem: Arc<owl_db::storage_engine::ObjectFileSystem>,
    address: String,
    lease: Duration,
    gate: LeaseGate,
}

impl WriterLease {
    /// A lease of `lease` on the database `filesystem` writes, for a
    /// server clients reach at `address`. `gate` is the one given to the
    /// server's [`Options`].
    pub fn new(
        filesystem: Arc<owl_db::storage_engine::ObjectFileSystem>,
        address: &str,
        lease: Duration,
        gate: LeaseGate,
    ) -> Self {
        Self { filesystem, address: address.to_string(), lease, gate }
    }

    /// How long the lease is.
    pub fn length(&self) -> Duration {
        self.lease
    }

    /// Say in the pointer that this writer is alive. Taken, the server
    /// may answer for one lease more, counted from before it asked. Not
    /// taken because the object store did not answer, the lease runs on
    /// to its end as it was. Refused because another writer has the
    /// database, this server answers nothing again.
    pub fn renew(&self) -> Result<(), String> {
        let asked = Instant::now();
        match self.filesystem.renew_lease(&self.address, self.lease) {
            Ok(()) => {
                let mut held = self.gate.0.lock().expect("lease gate");
                if !matches!(*held, Held::Lost(_)) {
                    *held = Held::Until(asked + self.lease);
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                *self.gate.0.lock().expect("lease gate") = Held::Lost(error.to_string());
                Err(error.to_string())
            }
            Err(error) => {
                let mut held = self.gate.0.lock().expect("lease gate");
                // A writer that has never held its lease does not answer
                // on the strength of one it could not take.
                if matches!(*held, Held::Free) {
                    *held = Held::Until(asked);
                }
                Err(format!("renew the lease: {error}"))
            }
        }
    }
}

/// A server standing by to take a database over: it watches the pointer,
/// and says when the writer has been silent long enough to be replaced.
pub struct Standby {
    objects: Arc<dyn owl_db::storage_engine::ObjectStore>,
    name: String,
    watch: owl_db::storage_engine::PointerWatch,
    /// The least time the pointer must be still, whatever the writer
    /// said its lease was.
    patience: Duration,
}

impl Standby {
    /// Watch the database at `data` in `options`' object store. The
    /// writer is taken to have stopped once the pointer has been still
    /// for twice the lease the writer gave, and never less than
    /// `patience`.
    pub fn new(data: &std::path::Path, options: &ObjectOptions, patience: Duration) -> Result<Self, String> {
        let (_, name) = directory_and_name(data)?;
        Ok(Self { objects: object_store(&options.objects)?, name, watch: Default::default(), patience })
    }

    /// Look at the pointer at `now`, and say whether the writer has
    /// stopped. The time is this server's own: no other clock is read.
    /// A database never published has nothing to take over from.
    pub fn writer_stopped(&mut self, now: Instant) -> Result<bool, String> {
        let still = self
            .watch
            .look(self.objects.as_ref(), &self.name, now)
            .map_err(|error| format!("look at the pointer of '{}': {error}", self.name))?;
        let Some(pointer) = self.watch.pointer().filter(|pointer| pointer.number > 0) else {
            return Ok(false);
        };
        let lease = Duration::from_millis(pointer.lease_ms);
        Ok(still >= self.patience.max(lease.saturating_mul(2)))
    }
}

/// Where the database's pointer is, for a server to say who its writer
/// is: see `GET /v1/writer`.
#[derive(Clone)]
pub struct PointerSource {
    objects: Arc<dyn owl_db::storage_engine::ObjectStore>,
    name: String,
}

impl std::fmt::Debug for PointerSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "PointerSource({})", self.name)
    }
}

impl PointerSource {
    /// The pointer of the database at `data` in `options`' object store.
    pub fn new(data: &std::path::Path, options: &ObjectOptions) -> Result<Self, String> {
        let (_, name) = directory_and_name(data)?;
        Ok(Self { objects: object_store(&options.objects)?, name })
    }
}

/// A reader of a database in an object store, which can look for a newer
/// publication and open it.
///
/// Each publication it opens is fetched into a directory of its own,
/// under `<data>.copies`, so that the one being served is not touched
/// while the next is fetched. A copy is removed once the one after it has
/// been replaced in turn, by which time no request is still reading it.
pub struct Reader {
    objects: Arc<dyn owl_db::storage_engine::ObjectStore>,
    copies: std::path::PathBuf,
    name: String,
    max_size_bytes: usize,
    /// The parts read so far, kept across copies: a newer publication
    /// mostly lists parts an older one already fetched.
    cache: owl_db::storage_engine::PartCache,
    /// The number of the publication being served.
    published: u64,
    /// How many copies have been made.
    made: u64,
    /// The pointer as it was last read, so that looking for something new
    /// asks the store only whether it has moved.
    follower: owl_db::storage_engine::Follower,
    /// Whether the last look found no publication at all.
    gone: bool,
}

impl Reader {
    /// Fetch the last publication and open it.
    pub fn open(
        data: &std::path::Path,
        max_size_bytes: usize,
        options: &ObjectOptions,
    ) -> Result<(Self, Arc<RustStore>), String> {
        let (directory, name) = directory_and_name(data)?;
        let copies = directory.join(format!("{name}.copies"));
        // Copies an earlier run left are of no use to this one. The parts
        // it fetched are: they are kept, in the cache beside the copies,
        // so that a reader started again does not fetch them again.
        if copies.exists() {
            let left = std::fs::read_dir(&copies).map_err(|error| format!("read {}: {error}", copies.display()))?;
            for entry in left.flatten() {
                if entry.file_name() == "cache" {
                    continue;
                }
                let path = entry.path();
                let removed = match path.is_dir() {
                    true => std::fs::remove_dir_all(&path),
                    false => std::fs::remove_file(&path),
                };
                removed.map_err(|error| format!("clear {}: {error}", path.display()))?;
            }
        }
        let cache = owl_db::storage_engine::PartCache::new(
            Arc::new(owl_db::simulation::filesystem::RealFileSystem::new()),
            copies.join("cache"),
            options.cache_bytes,
        )
        .map_err(|error| format!("make {}: {error}", copies.display()))?;
        let mut reader = Self {
            objects: object_store(&options.objects)?,
            copies,
            name,
            max_size_bytes,
            cache,
            published: 0,
            made: 0,
            follower: Default::default(),
            gone: false,
        };
        let store = reader.fetch()?;
        Ok((reader, store))
    }

    fn fetch(&mut self) -> Result<Arc<RustStore>, String> {
        use owl_db::simulation::filesystem::RealFileSystem;
        use owl_db::storage_engine::ObjectFileSystem;
        let directory = self.copies.join(self.made.to_string());
        let (filesystem, published) = ObjectFileSystem::reader_sharing(
            Arc::new(RealFileSystem::new()),
            self.objects.clone(),
            &directory,
            &self.name,
            &self.cache,
        )
        .map_err(|error| format!("fetch the publication of '{}': {error}", self.name))?;
        let store = RustStore::new_with_fs(directory.join(&self.name), self.max_size_bytes, filesystem)
            .map_err(|error| format!("open the publication of '{}': {error}", self.name))?;
        store.set_read_only(true);
        // The copy before the one this replaces has had a whole turn for
        // its requests to finish.
        if self.made >= 2 {
            let _ = std::fs::remove_dir_all(self.copies.join((self.made - 2).to_string()));
        }
        self.made += 1;
        self.published = published.number;
        Ok(Arc::new(store))
    }

    /// The number of the publication being served.
    pub fn published(&self) -> u64 {
        self.published
    }

    /// If a newer publication has been made, fetch and open it.
    pub fn refresh(&mut self) -> Result<Option<Arc<RustStore>>, String> {
        let newest = self
            .follower
            .newest(self.objects.as_ref(), &self.name)
            .map_err(|error| format!("look for a publication of '{}': {error}", self.name))?;
        self.gone = newest.is_none();
        match newest {
            Some(newest) if newest.number != self.published => self.fetch().map(Some),
            _ => Ok(None),
        }
    }

    /// Whether the database was not there when last looked for: it has
    /// been removed from the object store since this reader opened it.
    pub fn gone(&self) -> bool {
        self.gone
    }

    /// Apply any replicated WAL chunks past `store.committed_lsn()` onto
    /// `store` in place without reopening.
    pub fn catch_up(&mut self, store: &RustStore) -> Result<u64, String> {
        self.follower
            .catch_up(self.objects.as_ref(), &self.name, store)
            .map_err(|error| format!("catch up '{}': {error}", self.name))
    }

    /// How many bytes of parts this reader has kept from the object store.
    pub fn cached_bytes(&self) -> u64 {
        self.cache.bytes()
    }

    /// Keep a reader fresh: if a newer publication exists, open it (and apply
    /// any WAL chunks past it); otherwise apply new WAL chunks directly onto
    /// `current` in place.
    pub fn refresh_live(&mut self, current: &RustStore) -> Result<Option<Arc<RustStore>>, String> {
        if let Some(store) = self.refresh()? {
            let _ = self.catch_up(&store);
            return Ok(Some(store));
        }
        if let Err(error) = self.catch_up(current) {
            if let Some(store) = self.refresh()? {
                let _ = self.catch_up(&store);
                return Ok(Some(store));
            }
            return Err(error);
        }
        Ok(None)
    }
}

/// Make a checkpoint if anything has been committed since the last one.
/// Says whether one was made.
///
/// A server that keeps its database in an object store publishes at each
/// checkpoint, so this is what bounds how far behind its readers can be.
pub fn checkpoint_if_written(store: &RustStore) -> Result<bool, String> {
    let status = store.maintenance_status().map_err(|error| error.to_string())?;
    if status.commits_since_checkpoint == 0 {
        return Ok(false);
    }
    store.checkpoint().map_err(|error| error.to_string())?;
    Ok(true)
}

/// How the server is run.
#[derive(Clone, Debug)]
pub struct Options {
    /// When set, every request but the health check must carry it as
    /// `Authorization: Bearer <token>`.
    pub token: Option<String>,
    /// A transaction no statement has touched for this long is rolled back,
    /// so a client that went away does not hold one open for ever.
    pub transaction_idle: Duration,
    /// Where `POST /v1/backups` puts backups, each in a directory of its
    /// own. Without it the server takes none: a client never chooses where
    /// on the server's disk files are written.
    pub backup_directory: Option<std::path::PathBuf>,
    /// The most any statement sent to `/v1/query` may cost. A request may
    /// ask for less, never for more. None by default.
    pub budget: Budget,
    /// The most a statement a language model sends through `/mcp` may
    /// cost. Five seconds and a hundred thousand rows by default: a model
    /// writes a query to see what it gives, and one that pairs every row
    /// with every row should come back as an error, not as a wait.
    pub assistant_budget: Budget,
    /// How long the answer to a write sent with an `Idempotency-Key` is
    /// kept, so that the same key sent again gets that answer and the
    /// write is not made twice. A day by default.
    pub request_memory: Duration,
    /// The writer's lease, when it keeps one: see [`LeaseGate`]. Nothing
    /// is answered while it has run out.
    pub lease: LeaseGate,
    /// Where the database's pointer is, when it is kept in an object
    /// store, for `GET /v1/writer`.
    pub pointer: Option<PointerSource>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            token: None,
            transaction_idle: Duration::from_secs(60),
            backup_directory: None,
            budget: Budget::default(),
            assistant_budget: Budget {
                time: Some(Duration::from_secs(5)),
                rows: Some(100_000),
            },
            request_memory: Duration::from_secs(24 * 60 * 60),
            lease: LeaseGate::default(),
            pointer: None,
        }
    }
}

#[derive(Clone)]
struct Server {
    /// The database being served. A reader's is replaced when a newer
    /// publication is fetched; a request keeps the one it began with.
    store: StoreSlot,
    options: Arc<Options>,
    /// Open transactions and when each was last used.
    transactions: Arc<Mutex<HashMap<u64, Instant>>>,
    /// The keys of the keyed writes being made now. A second request with
    /// one of them waits for the first, and is then given its answer.
    keys_in_hand: Arc<(Mutex<HashSet<String>>, Condvar)>,
    /// Query plans, kept from one request to the next.
    plans: PlanCache,
}

/// Where the server keeps the database it serves, so that it can be
/// changed for another while the server runs.
#[derive(Clone)]
pub struct StoreSlot(Arc<std::sync::RwLock<Arc<RustStore>>>);

impl StoreSlot {
    /// The database being served now.
    pub fn get(&self) -> Arc<RustStore> {
        self.0.read().expect("store slot").clone()
    }

    /// Serve `store` from now on. Requests under way finish against the
    /// one they began with. A transaction open in the old one is lost.
    pub fn replace(&self, store: Arc<RustStore>) {
        *self.0.write().expect("store slot") = store;
    }

    /// Whether `other` is this slot, and not one like it.
    pub fn same(&self, other: &StoreSlot) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// The service. Call [`expire_idle_transactions`] on a timer beside it.
pub fn router(store: Arc<RustStore>, options: Options) -> (Router, Janitor) {
    let server = Server {
        store: StoreSlot(Arc::new(std::sync::RwLock::new(store))),
        options: Arc::new(options),
        transactions: Arc::new(Mutex::new(HashMap::new())),
        keys_in_hand: Arc::new((Mutex::new(HashSet::new()), Condvar::new())),
        plans: PlanCache::default(),
    };
    let janitor = Janitor {
        server: server.clone(),
    };
    let protected = routes().layer(middleware::from_fn_with_state(server.clone(), authorize));
    let router = Router::new()
        .route("/v1/health", get(health))
        .merge(protected)
        .with_state(server);
    (router, janitor)
}

/// The service with more databases beside the one it is started with:
/// each a file in a directory, served under `/v1/db/{name}/` as the first
/// is under `/v1/`. See [`databases::Databases`].
pub fn router_with_databases(
    store: Arc<RustStore>,
    options: Options,
    more: databases::DatabasesOptions,
) -> (Router, Janitor, databases::Databases) {
    let databases = databases::Databases::new(more, &options);
    let (router, janitor) = router(store, options);
    (router.merge(databases.routes()), janitor, databases)
}

/// Everything asked of one database, before anyone is asked who they are.
fn routes() -> Router<Server> {
    Router::new()
        .route("/v1/query", post(query))
        .route("/v1/insert", post(insert))
        .route("/v1/script", post(script))
        .route("/v1/transactions", post(begin))
        .route("/v1/transactions/:id/commit", post(commit))
        .route("/v1/transactions/:id/rollback", post(rollback))
        .route("/v1/backups", post(backup))
        .route("/v1/catalogue", get(catalogue))
        .route("/v1/writer", get(writer))
        .route("/v1/check", post(check))
        .route("/mcp", post(mcp::answer).get(mcp::no_stream))
}

/// Rolls back transactions their clients have left idle.
pub struct Janitor {
    server: Server,
}

impl Janitor {
    /// Roll back every transaction idle for longer than the configured
    /// time, and return how many there were.
    pub fn expire_idle_transactions(&self) -> usize {
        let limit = self.server.options.transaction_idle;
        let idle: Vec<u64> = {
            let mut open = self.server.transactions.lock().expect("transaction table");
            let idle: Vec<u64> = open
                .iter()
                .filter(|(_, used)| used.elapsed() >= limit)
                .map(|(id, _)| *id)
                .collect();
            for id in &idle {
                open.remove(id);
            }
            idle
        };
        for id in &idle {
            let _ = self.server.store.get().rollback_transaction(*id);
        }
        idle.len()
    }

    /// Forget the answers to keyed writes kept for longer than the
    /// configured time, and return how many there were.
    ///
    /// It looks at every answer kept, so it is run now and then, not on
    /// every tick. It holds none of them while it looks: the answers are
    /// read a chunk at a time, and of each only when it was kept, so what
    /// it takes in memory is the ids of the old ones. Those are then
    /// deleted a few thousand to a commit, so that no one commit is large
    /// and a write is not kept waiting behind all of them.
    pub fn forget_old_requests(&self) -> usize {
        const TO_A_COMMIT: usize = 4096;
        let store = self.server.store.get();
        let oldest = now_seconds() - self.server.options.request_memory.as_secs() as i64;
        let is_old = |record: &owl_db::Document| {
            !matches!(record.fields.get("at"), Some(Value::Integer(at)) if *at > oldest)
        };
        let mut old: Vec<String> = Vec::new();
        let fields = ["at".to_string()];
        let shown = store.scan_documents_in_chunks(REQUESTS, Some(&fields), &mut |chunk| {
            old.extend(chunk.iter().filter(|record| is_old(record)).map(|record| record.id.clone()));
            Ok(true)
        });
        // Cut short by a write to the collection, the ones seen so far are
        // old all the same, and the rest are found the next time. A store
        // that showed none this way is read whole.
        if !matches!(shown, Ok(Some(true))) && old.is_empty() {
            let Ok(kept) = store.scan_documents(REQUESTS) else {
                return 0;
            };
            old = kept.into_iter().filter(|record| is_old(record)).map(|record| record.id).collect();
        }
        let mut forgotten = 0;
        for ids in old.chunks(TO_A_COMMIT) {
            let deletes = ids
                .iter()
                .map(|id| owl_db::storage_engine::WriteOperation::DeleteDocument {
                    schema: REQUESTS.to_string(),
                    id: id.clone(),
                })
                .collect();
            // One that fails is left for the next time.
            if store.write_batch(deletes).is_ok() {
                forgotten += ids.len();
            }
        }
        forgotten
    }

    /// How the server is run.
    pub fn options(&self) -> &Options {
        &self.server.options
    }

    /// The slot the served database is kept in.
    pub fn store(&self) -> StoreSlot {
        self.server.store.clone()
    }

    /// Spawn the binary wire-protocol TCP listener on `addr`.
    pub fn spawn_binary_listener(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<std::net::SocketAddr> {
        binary::spawn_listener(addr, self.server.clone())
    }

    /// Check for idle transactions until the process ends.
    pub async fn run(self) {
        let every = (self.server.options.transaction_idle / 4).max(Duration::from_millis(50));
        let mut tick = tokio::time::interval(every);
        // Old answers are forgotten twenty-four times in the time one is
        // kept: hourly, where they are kept a day.
        let forget_every = (self.server.options.request_memory / 24).max(Duration::from_secs(1));
        let mut forgot = Instant::now();
        loop {
            tick.tick().await;
            self.expire_idle_transactions();
            if forgot.elapsed() >= forget_every {
                forgot = Instant::now();
                let janitor = Janitor { server: self.server.clone() };
                let _ = tokio::task::spawn_blocking(move || janitor.forget_old_requests()).await;
            }
        }
    }
}

/// A failure, as the client sees it.
struct Failure {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// The same failure as data, when it is a statement's.
    problem: Option<Problem>,
}

impl Failure {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            problem: None,
        }
    }

    /// The failure of a statement that is not OQL.
    fn parse(text: &str, message: String) -> Self {
        let mut failure = Self::new(StatusCode::BAD_REQUEST, "parse_error", message.clone());
        failure.problem = Some(Problem::of_parse(text, message));
        failure
    }

    /// The failure of a statement the engine refused or stopped, with what
    /// the database knows about the names in it.
    fn of_statement(error: OQLError, executor: &QueryExecutor<RustStore>) -> Self {
        let known = assist::catalogue(executor).unwrap_or_default();
        let problem = Problem::of_error(&error, &known);
        let mut failure = Self::from(error);
        // A name the database does not have is the caller's mistake however
        // the engine came to report it, and is refused as one.
        let mistaken = matches!(
            problem.code,
            "unknown_function" | "unknown_name" | "unknown_collection" | "type_mismatch"
        );
        if failure.status == StatusCode::INTERNAL_SERVER_ERROR && mistaken {
            failure.status = StatusCode::UNPROCESSABLE_ENTITY;
            failure.code = "rejected";
        }
        failure.message = problem.message.clone();
        failure.problem = Some(problem);
        failure
    }

    /// A statement that would write, sent where only reads are taken.
    fn would_write() -> Self {
        let message = "this request takes only reads, and the statement would write";
        let mut failure = Self::new(StatusCode::FORBIDDEN, "read_only", message);
        failure.problem = Some(Problem::new("read_only", message));
        failure
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
}

impl From<OQLError> for Failure {
    fn from(error: OQLError) -> Self {
        let (status, code) = match &error {
            OQLError::TransactionConflict { .. } => (StatusCode::CONFLICT, "conflict"),
            OQLError::TransactionError { .. } => (StatusCode::NOT_FOUND, "no_such_transaction"),
            OQLError::DocumentNotFound { .. } => (StatusCode::NOT_FOUND, "not_found"),
            OQLError::SchemaValidation { .. }
            | OQLError::TypeError { .. }
            | OQLError::ReferenceError { .. }
            | OQLError::ParseError { .. }
            | OQLError::FunctionError { .. }
            | OQLError::QueryExecution { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "rejected"),
            OQLError::BudgetExceeded { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "over_budget"),
            // A reader's copy takes no writes. That is the caller's to
            // know, not a fault of the server.
            _ if error.to_string().contains("read-only copy") => (StatusCode::FORBIDDEN, "read_only"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        // The sentence alone: the kind of failure is the code, and is not
        // also written in front of the message.
        Self::new(status, code, Problem::plain_message(&error))
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(problem) = &self.problem {
            error["problem"] = serde_json::to_value(problem).unwrap_or(Json::Null);
        }
        (self.status, axum::Json(json!({ "error": error }))).into_response()
    }
}

type Answer = Result<Json, Failure>;

/// Whether a request carries `expected` as its bearer token.
fn carries(request: &Request, expected: &str) -> bool {
    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    // Compare without stopping at the first difference.
    given.is_some_and(|given| {
        given.len() == expected.len()
            && given
                .bytes()
                .zip(expected.bytes())
                .fold(0u8, |difference, (a, b)| difference | (a ^ b))
                == 0
    })
}

async fn authorize(State(server): State<Server>, request: Request, next: Next) -> Response {
    if let Some(expected) = &server.options.token {
        if !carries(&request, expected) {
            return Failure::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "a valid bearer token is required",
            )
            .into_response();
        }
    }
    // A writer whose lease has run out does nothing for anyone, so that
    // nothing is written here that the database's next writer never had.
    // It still says who the writer is, which is what a client then asks.
    if request.uri().path() != "/v1/writer" {
        if let Some(why) = server.options.lease.refusal() {
            return Failure::new(StatusCode::SERVICE_UNAVAILABLE, "lease_lapsed", why).into_response();
        }
    }
    next.run(request).await
}

async fn health() -> axum::Json<Json> {
    axum::Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

/// The collection the answers to keyed writes are kept in. Its name begins
/// with an underscore, so it is not in the catalogue.
const REQUESTS: &str = "_owl_requests";

/// The header a client names a write with, so that it can send it again.
const KEY_HEADER: &str = "idempotency-key";

/// The header on an answer that was kept from the first time.
const REPLAYED_HEADER: &str = "idempotent-replayed";

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// The key a request was sent with, if it was sent with one.
fn key_of(headers: &header::HeaderMap) -> Result<Option<String>, Failure> {
    let Some(value) = headers.get(KEY_HEADER) else {
        return Ok(None);
    };
    let key = value.to_str().unwrap_or("");
    let fits = (1..=128).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_graphic());
    if !fits {
        return Err(Failure::invalid(
            "an Idempotency-Key is 1 to 128 visible ASCII characters without spaces",
        ));
    }
    Ok(Some(key.to_string()))
}

/// A request that takes no key was sent with one. It is refused, not run
/// as though the key had been heeded.
fn takes_no_key(headers: &header::HeaderMap, why: &str) -> Result<(), Failure> {
    match headers.contains_key(KEY_HEADER) {
        true => Err(Failure::invalid(why)),
        false => Ok(()),
    }
}

/// What a keyed request asked, in few enough bytes to keep beside its
/// answer: the same key sent with a different request is a mistake.
fn asked(what: &Json) -> String {
    Sha256::digest(what.to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A key held while its write is made. Dropping it lets the next request
/// with the same key go on.
struct KeyInHand {
    keys: Arc<(Mutex<HashSet<String>>, Condvar)>,
    key: String,
}

impl Drop for KeyInHand {
    fn drop(&mut self) {
        let (held, freed) = &*self.keys;
        held.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.key);
        freed.notify_all();
    }
}

/// An answer, and whether it was kept from the first time the request was
/// made.
type Kept<B = Json> = Result<(B, bool), Failure>;

/// The body of an answer: a tree still to be written, or a query's rows
/// already written out, which spares building the tree.
enum Body {
    Tree(Json),
    Written(Vec<u8>),
}

impl From<Json> for Body {
    fn from(tree: Json) -> Self {
        Body::Tree(tree)
    }
}

impl IntoResponse for Body {
    fn into_response(self) -> Response {
        match self {
            Body::Tree(tree) => axum::Json(tree).into_response(),
            Body::Written(text) => ([(header::CONTENT_TYPE, "application/json")], text).into_response(),
        }
    }
}

/// `{"rows": [...]}` written out.
fn written_text(executor: &QueryExecutor<RustStore>, rows: &[owl_db::Document]) -> Result<Vec<u8>, Failure> {
    let mut text = b"{\"rows\":".to_vec();
    reply::write_rows(executor, rows, &mut text)?;
    text.push(b'}');
    Ok(text)
}

/// Run database work off the async threads and shape its outcome, saying
/// when the answer is one kept from before.
async fn blocking_keyed<B: Into<Body> + Send + 'static>(
    work: impl FnOnce() -> Kept<B> + Send + 'static,
) -> Response {
    match serve::run(work).await {
        Ok(Ok((body, false))) => body.into().into_response(),
        Ok(Ok((body, true))) => ([(REPLAYED_HEADER, "true")], body.into()).into_response(),
        Ok(Err(failure)) => failure.into_response(),
        Err(error) => Failure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("the request did not finish: {error}"),
        )
        .into_response(),
    }
}

/// Run database work off the async threads and shape its outcome.
async fn blocking(work: impl FnOnce() -> Answer + Send + 'static) -> Response {
    match serve::run(work).await {
        Ok(Ok(body)) => axum::Json(body).into_response(),
        Ok(Err(failure)) => failure.into_response(),
        Err(error) => Failure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("the request did not finish: {error}"),
        )
        .into_response(),
    }
}

impl Server {
    /// Run `work` inside the client's transaction when it named one.
    fn within<T>(
        &self,
        transaction: Option<u64>,
        work: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let Some(id) = transaction else {
            return work();
        };
        // Only transactions this server opened and still holds.
        match self.transactions.lock().expect("transaction table").get_mut(&id) {
            Some(used) => *used = Instant::now(),
            None => {
                return Err(Failure::new(
                    StatusCode::NOT_FOUND,
                    "no_such_transaction",
                    format!("transaction {id} is not open"),
                ))
            }
        }
        let store = self.store.get();
        let _bound = store.bind_transaction(id)?;
        work()
    }

    fn executor(&self) -> QueryExecutor<RustStore> {
        QueryExecutor::new_with_real_clock(self.store.get()).with_plan_cache(self.plans.clone())
    }

    /// Hold `key` until the guard is dropped, waiting for a request that
    /// holds it now.
    fn hold(&self, key: &str) -> KeyInHand {
        let (held, freed) = &*self.keys_in_hand;
        let mut keys = held.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while keys.contains(key) {
            keys = freed.wait(keys).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        keys.insert(key.to_string());
        KeyInHand {
            keys: self.keys_in_hand.clone(),
            key: key.to_string(),
        }
    }

    /// The answer kept for `key`, if a write was made with it. The same
    /// key with a different request is refused.
    fn kept(&self, key: &str, asked: &str) -> Result<Option<Json>, Failure> {
        let Some(record) = self.store.get().get_document(REQUESTS, &key.to_string())? else {
            return Ok(None);
        };
        if !matches!(record.fields.get("asked"), Some(Value::String(was)) if was == asked) {
            return Err(Failure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "key_reused",
                "this Idempotency-Key was used for a different request; a key names one write",
            ));
        }
        let answer = match record.fields.get("answer") {
            Some(Value::String(answer)) => serde_json::from_str(answer).unwrap_or(Json::Null),
            _ => Json::Null,
        };
        Ok(Some(answer))
    }

    /// Keep `answer` for `key`. Called with a transaction bound, so that
    /// it is kept if and only if the write it answers is.
    fn keep(&self, key: &str, asked: &str, answer: &Json) -> Result<(), Failure> {
        let mut fields = owl_db::Fields::default();
        fields.insert("asked".to_string(), Value::String(asked.to_string().into()));
        fields.insert("answer".to_string(), Value::String(answer.to_string().into()));
        fields.insert("at".to_string(), Value::Integer(now_seconds()));
        let mut record = owl_db::Document::new(REQUESTS.to_string(), fields);
        record.id = key.to_string();
        Ok(self.store.get().put_document(&record)?)
    }

    /// Put the database's commit number on an answer given outside a
    /// transaction, as `"lsn"`: the number of the last commit made when
    /// the answer was given. A write's own commit is that one or an
    /// earlier one, so a server that has reached this number holds the
    /// write: it is what a client sends as `min_lsn` to read what it
    /// wrote from another server. An answer kept from before carries the
    /// number as it is now, which is no less than it was. Inside a
    /// transaction nothing is committed yet, and the commit's answer
    /// carries the number.
    fn numbered(&self, alone: bool, answered: Kept) -> Kept {
        let (mut body, kept) = answered?;
        self.settled()?;
        if alone {
            body["lsn"] = json!(self.store.get().committed_lsn());
        }
        Ok((body, kept))
    }

    /// [`Self::numbered`] for a query's answer, which may be written out.
    fn numbered_body(&self, alone: bool, answered: Kept<Body>) -> Kept<Body> {
        let (body, kept) = answered?;
        let body = match body {
            Body::Tree(tree) => return self.numbered(alone, Ok((tree, kept))).map(|(tree, kept)| (tree.into(), kept)),
            Body::Written(mut text) => {
                self.settled()?;
                if alone {
                    // In place of the closing brace.
                    text.pop();
                    text.extend_from_slice(format!(",\"lsn\":{}}}", self.store.get().committed_lsn()).as_bytes());
                }
                Body::Written(text)
            }
        };
        Ok((body, kept))
    }

    /// Make a write once however many times it is asked for.
    ///
    /// Without a key, `work` is simply run. With one, `work` and the
    /// keeping of its answer are one transaction: both commit or neither
    /// does, so a server that stops between the two has done neither. The
    /// same key again is given the kept answer and `work` is not run. A
    /// failure keeps nothing, since a write that failed changed nothing
    /// and can be made again.
    fn once(&self, key: Option<String>, what: &Json, work: impl Fn() -> Answer) -> Kept {
        let Some(key) = key else {
            return Ok((work()?, false));
        };
        let asked = asked(what);
        let _held = self.hold(&key);
        if let Some(answer) = self.kept(&key, &asked)? {
            return Ok((answer, true));
        }
        let store = self.store.get();
        // The transaction is the server's own, so a commit that loses to
        // another is the server's to run again, as often as it loses: a
        // statement sent alone is never answered with a conflict, with a
        // key or without. Each loss is another commit made, so of any
        // number of writers to one document one gets through each time.
        loop {
            let id = store.begin_transaction()?;
            let outcome = store.bind_transaction(id).map_err(Failure::from).and_then(|_bound| {
                let answer = work()?;
                self.keep(&key, &asked, &answer)?;
                Ok(answer)
            });
            let answer = match outcome {
                Ok(answer) => answer,
                Err(failure) => {
                    let _ = store.rollback_transaction(id);
                    return Err(failure);
                }
            };
            match store.commit_transaction(id) {
                Ok(()) => return Ok((answer, false)),
                Err(error) if error.is_transaction_conflict() => continue,
                // What is refused only at the commit, such as a value
                // that must be unique, is the statement's failure all
                // the same, and is told as one.
                Err(error) => return Err(Failure::of_statement(error, &self.executor())),
            }
        }
    }

    /// Run a statement that must not change the database, within `budget`.
    ///
    /// One that would write is refused before it runs. It is then run in
    /// a transaction that is rolled back, so that a write no check
    /// foresaw, in a function it calls, is undone all the same.
    fn read(
        &self,
        executor: &QueryExecutor<RustStore>,
        query: &owl_db::OQLQuery,
        budget: Budget,
    ) -> Result<Vec<owl_db::Document>, Failure> {
        if QueryExecutor::<RustStore>::writes(query) {
            return Err(Failure::would_write());
        }
        let store = self.store.get();
        let id = store.begin_transaction()?;
        let outcome = store
            .bind_transaction(id)
            .and_then(|_bound| owl_db::with_budget(budget, || executor.execute_query(query)));
        let _ = store.rollback_transaction(id);
        let rows = outcome.map_err(|error| Failure::of_statement(error, executor))?;
        self.settled()?;
        Ok(rows)
    }

    /// [`Self::read`], for an answer made by `render` from the rows, which
    /// waits only for what the statement and the rendering read: a commit
    /// that wrote none of it, still being synced, does not hold it back.
    fn read_rendered<T>(
        &self,
        executor: &QueryExecutor<RustStore>,
        query: &owl_db::OQLQuery,
        budget: Budget,
        render: impl FnOnce(Vec<owl_db::Document>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        if QueryExecutor::<RustStore>::writes(query) {
            return Err(Failure::would_write());
        }
        let store = self.store.get();
        let id = store.begin_transaction()?;
        let (made, floor) = store.track_reads(|| {
            let outcome = store
                .bind_transaction(id)
                .and_then(|_bound| owl_db::with_budget(budget, || executor.execute_query(query)));
            let _ = store.rollback_transaction(id);
            render(outcome.map_err(|error| Failure::of_statement(error, executor))?)
        });
        let made = made?;
        self.waited_for(&store, floor)?;
        Ok(made)
    }

    /// Hold an answer until what its tracked reads depend on is safe.
    fn waited_for(&self, store: &RustStore, floor: owl_db::storage_engine::ReadFloor) -> Result<(), Failure> {
        self.lease_held()?;
        Ok(store.wait_for_reads(floor)?)
    }

    /// Hold an answer until what it was read from is safe.
    ///
    /// A commit can be read a moment before it is on disk. An answer made
    /// from it is not given out until it is, and is refused if it never
    /// will be: a client is never told of a row that a restart would not
    /// have. That covers a read, a statement in a transaction that has
    /// not committed, and an answer kept from a write whose sync is still
    /// under way. With nothing waiting to be synced this costs nothing.
    ///
    /// A writer that keeps a lease answers only while it holds: past it,
    /// another server may have taken the database over, and what this
    /// one has would not be what a client finds there.
    fn settled(&self) -> Result<(), Failure> {
        self.lease_held()?;
        Ok(self.store.get().wait_until_durable()?)
    }

    fn lease_held(&self) -> Result<(), Failure> {
        match self.options.lease.refusal() {
            Some(why) => Err(Failure::new(StatusCode::SERVICE_UNAVAILABLE, "lease_lapsed", why)),
            None => Ok(()),
        }
    }

    /// A read's answer with the number [`Self::numbered`] puts on one. A
    /// read that did not wait for every commit gives the last one on disk,
    /// which no write yet acknowledged is past.
    fn numbered_read(&self, mut text: Vec<u8>) -> Body {
        // In place of the closing brace.
        text.pop();
        text.extend_from_slice(format!(",\"lsn\":{}}}", self.store.get().durable_lsn()).as_bytes());
        Body::Written(text)
    }

    fn forget(&self, id: u64) -> bool {
        self.transactions
            .lock()
            .expect("transaction table")
            .remove(&id)
            .is_some()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryRequest {
    query: String,
    #[serde(default)]
    params: Map<String, Json>,
    #[serde(default)]
    transaction: Option<u64>,
    /// Refuse the statement if it would write.
    #[serde(default)]
    read_only: bool,
    /// Stop the statement once it has run this many milliseconds.
    #[serde(default)]
    max_ms: Option<u64>,
    /// Stop the statement once it holds more rows than this at one time.
    #[serde(default)]
    max_rows: Option<usize>,
    /// Require the serving node to have reached at least this commit LSN.
    #[serde(default)]
    min_lsn: Option<u64>,
}

/// The lesser of two limits, where either may be absent.
fn lesser<T: Ord>(ours: Option<T>, theirs: Option<T>) -> Option<T> {
    match (ours, theirs) {
        (Some(ours), Some(theirs)) => Some(ours.min(theirs)),
        (ours, theirs) => ours.or(theirs),
    }
}

/// A statement's text with its parameters given values.
fn bound_statement(text: &str, params: &Map<String, Json>) -> Result<owl_db::OQLQuery, Failure> {
    let parsed = parse_oql_cached(text).map_err(|error| Failure::parse(text, error.to_string()))?;
    let params = params
        .iter()
        .map(|(name, value)| Ok((name.clone(), from_json(value)?)))
        .collect::<Result<HashMap<_, _>, Failure>>()?;
    bind_parameters(&parsed, &params).map_err(Failure::invalid)
}

async fn query(
    State(server): State<Server>,
    headers: header::HeaderMap,
    axum::Json(request): axum::Json<QueryRequest>,
) -> Response {
    blocking_keyed(move || {
        let alone = request.transaction.is_none();
        let mut read_alone = false;
        let answered: Kept<Body> = (|| {
        if let Some(min_lsn) = request.min_lsn {
            let current_lsn = server.store.get().committed_lsn();
            if current_lsn < min_lsn {
                return Err(Failure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "stale_replica",
                    format!("replica is at LSN {current_lsn}, below requested min_lsn {min_lsn}"),
                ));
            }
        }
        let key = key_of(&headers)?;
        if key.is_some() && request.transaction.is_some() {
            return Err(Failure::invalid(
                "a statement in a transaction takes no Idempotency-Key; send the key with the commit",
            ));
        }
        let bound = bound_statement(&request.query, &request.params)?;
        let budget = Budget {
            time: lesser(server.options.budget.time, request.max_ms.map(Duration::from_millis)),
            rows: lesser(server.options.budget.rows, request.max_rows),
        };
        let executor = server.executor();
        // On its own, a read-only statement is rolled back whatever it
        // did. In the client's transaction it is refused if it would
        // write, and the transaction stays the client's to end.
        if request.read_only && request.transaction.is_none() {
            let text = server.read_rendered(&executor, &bound, budget, |rows| written_text(&executor, &rows))?;
            read_alone = true;
            return Ok((server.numbered_read(text), false));
        }
        if request.read_only && QueryExecutor::<RustStore>::writes(&bound) {
            return Err(Failure::would_write());
        }
        let rows = || {
            owl_db::with_budget(budget, || executor.execute_query(&bound))
                .map_err(|error| Failure::of_statement(error, &executor))
        };
        let run = || Ok(Body::Written(written_text(&executor, &rows()?)?));
        // The same for a read sent with no word of being one.
        if !QueryExecutor::<RustStore>::writes(&bound) && request.transaction.is_none() {
            let store = server.store.get();
            let (text, floor) = store.track_reads(|| written_text(&executor, &rows()?));
            let text = text?;
            server.waited_for(&store, floor)?;
            read_alone = true;
            return Ok((server.numbered_read(text), false));
        }
        // A read may be asked again as it is, so only a write is kept. A
        // client can then send a key with every statement without knowing
        // which of them write.
        if !QueryExecutor::<RustStore>::writes(&bound) || key.is_none() {
            return Ok((server.within(request.transaction, run)?, false));
        }
        let what = json!({ "query": request.query, "params": request.params });
        // A kept answer is stored as it is made, so it is made as a tree.
        let tree = || Ok(json!({ "rows": rows_to_json(&executor, &rows()?)? }));
        let (answer, kept) = server.once(key, &what, || server.within(request.transaction, tree))?;
        Ok((answer.into(), kept))
        })();
        // A read on its own has waited for what it read, and is numbered.
        match answered {
            Ok((body, kept)) if read_alone => Ok((body, kept)),
            answered => server.numbered_body(alone, answered),
        }
    })
    .await
}

async fn catalogue(State(server): State<Server>) -> Response {
    blocking(move || {
        let catalogue = assist::catalogue(&server.executor())?;
        let mut body = serde_json::to_value(&catalogue).map_err(|error| Failure::invalid(error.to_string()))?;
        // The same, as a schema short enough to sit in a prompt.
        body["text"] = json!(catalogue.as_text());
        Ok(body)
    })
    .await
}

/// Who writes the database, as its pointer in the object store says: the
/// writer's number, where it said clients reach it, and its lease. A
/// client that has lost its writer asks any server this, a reader
/// included, and goes where it is told.
async fn writer(State(server): State<Server>) -> Response {
    who_writes(server.options.clone()).await
}

/// The answer to `GET /v1/writer` of a server run as `options` say.
async fn who_writes(options: Arc<Options>) -> Response {
    blocking(move || {
        let Some(source) = &options.pointer else {
            return Err(Failure::new(
                StatusCode::NOT_FOUND,
                "no_object_store",
                "this database is not kept in an object store, so this server is its only writer",
            ));
        };
        let pointer = owl_db::storage_engine::Published::pointer_of(source.objects.as_ref(), &source.name)
            .map_err(|error| Failure::new(StatusCode::BAD_GATEWAY, "object_store", format!("read the pointer: {error}")))?;
        let Some(pointer) = pointer else {
            return Err(Failure::new(StatusCode::NOT_FOUND, "unclaimed", "no writer has claimed this database"));
        };
        Ok(json!({
            "writer": pointer.writer,
            "address": pointer.address,
            "lease_ms": pointer.lease_ms,
            "beat": pointer.beat,
            "publication": pointer.number,
            "commit": pointer.committed_lsn,
        }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRequest {
    query: String,
}

/// `{"ok": true, ..}` with what the statement would do, or `{"ok": false,
/// "problem": ..}`. Both are answers, so both are 200.
async fn check(State(server): State<Server>, axum::Json(request): axum::Json<CheckRequest>) -> Response {
    blocking(move || {
        Ok(match assist::check(&server.executor(), &request.query) {
            Ok(checked) => json!({
                "ok": true,
                "collection": checked.collection,
                "writes": checked.writes,
                "parameters": checked.parameters,
                "takes": checked.takes,
                "gives": checked.gives,
                "one": checked.one,
            }),
            Err(problem) => json!({ "ok": false, "problem": problem }),
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InsertRequest {
    collection: String,
    documents: Vec<Map<String, Json>>,
    #[serde(default)]
    transaction: Option<u64>,
}

async fn insert(
    State(server): State<Server>,
    headers: header::HeaderMap,
    axum::Json(request): axum::Json<InsertRequest>,
) -> Response {
    blocking_keyed(move || {
        let alone = request.transaction.is_none();
        let answered: Kept = (|| {
        let key = key_of(&headers)?;
        if key.is_some() && request.transaction.is_some() {
            return Err(Failure::invalid(
                "an insert in a transaction takes no Idempotency-Key; send the key with the commit",
            ));
        }
        if key.is_none() {
            let documents = request
                .documents
                .into_iter()
                .map(|document| {
                    document
                        .into_iter()
                        .map(|(name, value)| Ok((name, from_json_owned(value)?)))
                        .collect::<Result<owl_db::Fields, Failure>>()
                })
                .collect::<Result<Vec<_>, Failure>>()?;
            let collection = request.collection;
            let executor = server.executor();
            return Ok((
                server.within(request.transaction, move || {
                    let inserted = executor
                        .insert_documents(&collection, documents)
                        .map_err(|error| Failure::of_statement(error, &executor))?;
                    let ids: Vec<&str> = inserted.iter().map(|document| document.id.as_str()).collect();
                    Ok(json!({ "inserted": inserted.len(), "ids": ids }))
                })?,
                false,
            ));
        }
        let what = json!({ "insert": request.collection, "documents": request.documents });
        let documents = request
            .documents
            .into_iter()
            .map(|document| {
                document
                    .into_iter()
                    .map(|(name, value)| Ok((name, from_json_owned(value)?)))
                    .collect::<Result<owl_db::Fields, Failure>>()
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        server.once(key, &what, || {
            server.within(request.transaction, || {
                // Told as a statement's failure is, with its problem: an
                // insert refused here is refused for the same reasons.
                let executor = server.executor();
                let inserted = executor
                    .insert_documents(&request.collection, documents.clone())
                    .map_err(|error| Failure::of_statement(error, &executor))?;
                let ids: Vec<&str> = inserted.iter().map(|document| document.id.as_str()).collect();
                Ok(json!({ "inserted": inserted.len(), "ids": ids }))
            })
        })
        })();
        server.numbered(alone, answered)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptRequest {
    source: String,
}

async fn script(
    State(server): State<Server>,
    headers: header::HeaderMap,
    axum::Json(request): axum::Json<ScriptRequest>,
) -> Response {
    blocking(move || {
        takes_no_key(&headers, "a script takes no Idempotency-Key: it is not one write, and is not kept as one")?;
        let file = parse_oql_file(&request.source)
            .map_err(|error| Failure::new(StatusCode::BAD_REQUEST, "parse_error", error.to_string()))?;
        let report = execute_oql_file_quietly(&file, &server.executor()).map_err(|error| {
            Failure::new(StatusCode::UNPROCESSABLE_ENTITY, "rejected", error.to_string())
        })?;
        if let Some(first) = report.errors.first() {
            return Err(Failure::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "rejected",
                first.clone(),
            ));
        }
        server.settled()?;
        Ok(json!({
            // What the last statement gave, when it was a query or a
            // transaction block that ended in one.
            "rows": rows_to_json(&server.executor(), &report.rows)?,
            "statements": report.results.len(),
            "schemas": report.schema_count,
            "queries": report.query_count,
            "functions": report.function_count,
        }))
    })
    .await
}

/// The body of a request whose handler has no use for one.
///
/// It is read all the same. A client may send the body in a packet of its
/// own, after the headers; a handler that answers without taking it leaves
/// it unread, and the connection is then closed under a client that has
/// already put it by to use again. Its next request on that connection
/// fails, and it cannot tell whether that request was carried out.
type Unused = axum::body::Bytes;

async fn begin(State(server): State<Server>, _body: Unused) -> Response {
    blocking(move || {
        let id = server.store.get().begin_transaction()?;
        server
            .transactions
            .lock()
            .expect("transaction table")
            .insert(id, Instant::now());
        Ok(json!({ "transaction": id }))
    })
    .await
}

/// A commit sent with a key keeps its answer in the transaction it
/// commits. Sent again, it is answered `committed` if that commit was
/// made, and `no_such_transaction` if it was not: then nothing of the
/// transaction was applied, and it is to be run again from the start.
async fn commit(
    State(server): State<Server>,
    Path(id): Path<u64>,
    headers: header::HeaderMap,
    _body: Unused,
) -> Response {
    blocking_keyed(move || {
        let alone = true;
        let answered: Kept = (|| {
        let key = key_of(&headers)?;
        let asked = asked(&json!({ "commit": id }));
        let _held = key.as_deref().map(|key| server.hold(key));
        if let Some(key) = &key {
            if let Some(answer) = server.kept(key, &asked)? {
                return Ok((answer, true));
            }
        }
        if !server.forget(id) {
            return Err(OQLError::TransactionError {
                message: format!("transaction {id} is not open"),
            }
            .into());
        }
        let store = server.store.get();
        let answer = json!({ "committed": true });
        if let Some(key) = &key {
            let kept = store
                .bind_transaction(id)
                .map_err(Failure::from)
                .and_then(|_bound| server.keep(key, &asked, &answer));
            if let Err(failure) = kept {
                let _ = store.rollback_transaction(id);
                return Err(failure);
            }
        }
        store.commit_transaction(id).map_err(|error| match error.is_transaction_conflict() {
            true => Failure::from(error),
            // Refused at the commit, as a value that must be unique is:
            // told with its problem, as a statement's failure is.
            false => Failure::of_statement(error, &server.executor()),
        })?;
        Ok((answer, false))
        })();
        server.numbered(alone, answered)
    })
    .await
}

async fn rollback(State(server): State<Server>, Path(id): Path<u64>, _body: Unused) -> Response {
    blocking(move || {
        if !server.forget(id) {
            return Err(OQLError::TransactionError {
                message: format!("transaction {id} is not open"),
            }
            .into());
        }
        server.store.get().rollback_transaction(id)?;
        Ok(json!({ "rolled_back": true }))
    })
    .await
}

async fn backup(State(server): State<Server>, _body: Unused) -> Response {
    blocking(move || {
        let Some(directory) = &server.options.backup_directory else {
            return Err(Failure::new(
                StatusCode::CONFLICT,
                "backups_disabled",
                "this server was started without a backup directory",
            ));
        };
        // A name of the server's choosing: when it was taken, and a
        // sequence that keeps two taken in the same second apart.
        let taken = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let mut sequence = 0;
        let (name, destination) = loop {
            let name = format!("backup-{taken}-{sequence}");
            let destination = directory.join(&name);
            if !destination.exists() {
                break (name, destination);
            }
            sequence += 1;
        };
        let info = server.store.get().backup(&destination)?;
        Ok(json!({
            "name": name,
            "committed_lsn": info.committed_lsn,
            "files": info.files.len(),
            "bytes": info.bytes(),
        }))
    })
    .await
}

/// A JSON value as an Owl value. A whole number stays an integer; text
/// stays text, and becomes a timestamp or a reference only where the
/// schema says the field is one, exactly as in OQL.
fn from_json(value: &Json) -> Result<Value, Failure> {
    Ok(match value {
        Json::Null => Value::Null,
        Json::Bool(value) => Value::Boolean(*value),
        Json::String(value) => Value::String(value.clone().into()),
        Json::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(integer), _) => Value::Integer(integer),
            (None, Some(float)) => Value::Float(float),
            (None, None) => {
                return Err(Failure::invalid(format!("{number} is not a number Owl can hold")))
            }
        },
        Json::Array(items) => Value::List(items.iter().map(from_json).collect::<Result<_, _>>()?),
        Json::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| Ok((name.clone(), from_json(value)?)))
                .collect::<Result<_, Failure>>()?,
        ),
    })
}

fn from_json_owned(value: Json) -> Result<Value, Failure> {
    Ok(match value {
        Json::Null => Value::Null,
        Json::Bool(value) => Value::Boolean(value),
        Json::String(value) => Value::String(value.into()),
        Json::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(integer), _) => Value::Integer(integer),
            (None, Some(float)) => Value::Float(float),
            (None, None) => {
                return Err(Failure::invalid(format!("{number} is not a number Owl can hold")))
            }
        },
        Json::Array(items) => {
            Value::List(items.into_iter().map(from_json_owned).collect::<Result<_, _>>()?)
        }
        Json::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(name, value)| Ok((name, from_json_owned(value)?)))
                .collect::<Result<_, Failure>>()?,
        ),
    })
}

/// An Owl value as JSON. A timestamp is RFC 3339 text and a reference is
/// the id of the document it points at.
fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Boolean(value) => json!(value),
        Value::Integer(value) => json!(value),
        // JSON has no NaN or infinity.
        Value::Float(value) => serde_json::Number::from_f64(*value).map_or(Json::Null, Json::Number),
        Value::String(value) => json!(value),
        Value::DateTime(instant) => json!(instant.to_rfc3339()),
        Value::List(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), to_json(value)))
                .collect(),
        ),
        // Replaced by ids before this is reached.
        Value::Reference(_) | Value::GlobalReference(_) => Json::Null,
        Value::Vector(numbers) => Json::Array(numbers.iter().map(|number| serde_json::Number::from_f64(owl_db::vector::widened(*number)).map_or(Json::Null, Json::Number)).collect()),
    }
}

fn rows_to_json(
    executor: &QueryExecutor<RustStore>,
    rows: &[owl_db::Document],
) -> Result<Vec<Json>, Failure> {
    rows.iter()
        .map(|row| {
            let mut object = Map::with_capacity(row.fields.len());
            for (name, value) in &row.fields {
                // Names starting with `_` are the executor's own.
                if name.starts_with('_') {
                    continue;
                }
                object.insert(name.clone(), to_json(&executor.with_reference_ids(value)?));
            }
            Ok(Json::Object(object))
        })
        .collect()
}

/// Owl as tools for a language model, over the Model Context Protocol.
///
/// `POST /mcp` takes one JSON-RPC message and answers with one JSON body:
/// the protocol's HTTP transport with no stream. The server keeps nothing
/// between messages. It carries the same bearer token as every other
/// request.
///
/// | Tool | Does |
/// |---|---|
/// | `language` | OQL on one page. Read once, before the first query. |
/// | `describe` | What is in the database, as a schema. |
/// | `check` | Whether a statement would be accepted, without running it. |
/// | `explain` | How a query would run. |
/// | `query` | Runs a query that reads. |
///
/// Nothing sent here can change the database: a statement that would
/// write is refused, and every statement is run in a transaction that is
/// rolled back. Every statement is held to [`Options::assistant_budget`].
pub mod binary;
mod reply;
pub mod serve;
pub mod databases;

pub mod mcp {
    use super::*;

    /// OQL on one page, as the test suite runs it.
    pub const CARD: &str = include_str!("../../../docs/OQL_CARD.md");

    /// The revisions of the protocol this speaks, newest first. They
    /// differ in nothing a server with only tools and no stream uses.
    const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

    /// The most rows `query` returns when not asked for fewer.
    const ROWS_RETURNED: usize = 100;

    const INSTRUCTIONS: &str = "Owl is a database queried in OQL, which is not SQL. \
        Call `language` once to read OQL on one page, and `describe` to see the collections, \
        fields and relationships, before writing a query. `check` says whether a query would be \
        accepted without running it, and what to change when it would not. `query` runs a query \
        that reads; nothing sent here can change the database.";

    fn tools() -> Json {
        let statement = json!({
            "type": "object",
            "properties": { "query": { "type": "string", "description": "One OQL statement." } },
            "required": ["query"],
        });
        let read_only = json!({ "readOnlyHint": true });
        json!([
            {
                "name": "language",
                "title": "OQL on one page",
                "description": "The OQL query language on one page, with examples that are known to run and the mistakes the database refuses. Read it once before writing the first query.",
                "inputSchema": { "type": "object", "properties": {} },
                "annotations": read_only,
            },
            {
                "name": "describe",
                "title": "What is in the database",
                "description": "Every collection as a schema: fields and types, which field refers to which collection, the name each relationship is followed by in either direction, indexes, row counts, and the functions defined here. Names not listed here do not exist.",
                "inputSchema": { "type": "object", "properties": {} },
                "annotations": read_only,
            },
            {
                "name": "check",
                "title": "Check a statement",
                "description": "Says whether a statement would be accepted, without running it. A refusal gives a code, the message, the line and column, the name that was probably meant, and the names that do exist.",
                "inputSchema": statement,
                "annotations": read_only,
            },
            {
                "name": "explain",
                "title": "Explain a query",
                "description": "How a query would run: whether an index serves it and, for a block with captures or a walk, how many rows each step made.",
                "inputSchema": statement,
                "annotations": read_only,
            },
            {
                "name": "query",
                "title": "Run a query that reads",
                "description": "Runs one OQL query and returns its rows as JSON. A statement that would write is refused. A query that runs too long or makes too many rows is stopped with an error that says so.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "One OQL statement." },
                        "params": { "type": "object", "description": "Values for the query's $name parameters." },
                        "limit": { "type": "integer", "description": "The most rows to return. 100 when absent, 1000 at most." },
                    },
                    "required": ["query"],
                },
                "annotations": read_only,
            },
        ])
    }

    /// What a tool gave: text for the model, and whether it is a failure
    /// of the statement, which the model can correct.
    type Outcome = Result<String, String>;

    fn refused(problem: &Problem) -> String {
        serde_json::to_string_pretty(problem).unwrap_or_else(|_| problem.message.clone())
    }

    fn failed(failure: Failure) -> String {
        match &failure.problem {
            Some(problem) => refused(problem),
            None => failure.message,
        }
    }

    fn call(server: &Server, name: &str, arguments: &Json) -> Option<Outcome> {
        let text = arguments.get("query").and_then(Json::as_str);
        let needs_query = || "this tool needs a `query`: one OQL statement".to_string();
        let executor = server.executor();
        let budget = server.options.assistant_budget;
        Some(match name {
            "language" => Ok(CARD.to_string()),
            "describe" => assist::catalogue(&executor)
                .map(|catalogue| catalogue.as_text())
                .map_err(|error| error.to_string()),
            "check" => text.ok_or_else(needs_query).and_then(|text| match assist::check(&executor, text) {
                Ok(checked) => Ok(json!({
                    "ok": true,
                    "writes": checked.writes,
                    "parameters": checked.parameters,
                })
                .to_string()),
                Err(problem) => Err(refused(&problem)),
            }),
            "explain" => text.ok_or_else(needs_query).and_then(|text| {
                assist::check(&executor, text).map_err(|problem| refused(&problem))?;
                let mut query = parse_oql(text).map_err(|error| error.to_string())?;
                if !matches!(query.operations.last(), Some(owl_db::Operation::Explain)) {
                    query.operations.push(owl_db::Operation::Explain);
                }
                let rows = server.read(&executor, &query, budget).map_err(failed)?;
                let rows = rows_to_json(&executor, &rows).map_err(failed)?;
                Ok(match rows.first().and_then(|row| row.get("plan")).and_then(Json::as_str) {
                    Some(plan) => plan.to_string(),
                    None => Json::Array(rows).to_string(),
                })
            }),
            "query" => text.ok_or_else(needs_query).and_then(|text| {
                let none = Map::new();
                let params = arguments.get("params").and_then(Json::as_object).unwrap_or(&none);
                // Checked as written first: a name that is not there is
                // then reported with the names that are.
                assist::check(&executor, text).map_err(|problem| refused(&problem))?;
                let bound = bound_statement(text, params).map_err(failed)?;
                let rows = server.read(&executor, &bound, budget).map_err(failed)?;
                let most = arguments
                    .get("limit")
                    .and_then(Json::as_u64)
                    .map_or(ROWS_RETURNED, |limit| (limit as usize).clamp(1, 1000));
                let shown = rows_to_json(&executor, &rows[..rows.len().min(most)]).map_err(failed)?;
                let mut answer = json!({ "rows": shown, "row_count": rows.len() });
                if rows.len() > most {
                    answer["note"] = json!(format!(
                        "the first {most} of {} rows; add a limit, or aggregate, to see less",
                        rows.len()
                    ));
                }
                Ok(answer.to_string())
            }),
            _ => return None,
        })
    }

    fn result(id: &Json, result: Json) -> Response {
        axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
    }

    fn error(status: StatusCode, id: &Json, code: i64, message: impl Into<String>) -> Response {
        let body = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } });
        (status, axum::Json(body)).into_response()
    }

    /// A page in a browser may only reach this server from the machine it
    /// runs on: a request that names another origin is refused, so a page
    /// elsewhere cannot use the browser to reach a server on loopback.
    fn origin_allowed(headers: &header::HeaderMap) -> bool {
        let Some(origin) = headers.get(header::ORIGIN).and_then(|value| value.to_str().ok()) else {
            return true;
        };
        let host = origin.split("://").nth(1).unwrap_or(origin);
        let host = host.strip_prefix('[').map_or_else(
            || host.split(':').next().unwrap_or(host),
            |rest| rest.split(']').next().unwrap_or(rest),
        );
        matches!(host, "localhost" | "127.0.0.1" | "::1")
    }

    /// `GET /mcp`: there is no stream to listen on.
    pub(super) async fn no_stream() -> Response {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    }

    pub(super) async fn answer(
        State(server): State<Server>,
        headers: header::HeaderMap,
        axum::Json(message): axum::Json<Json>,
    ) -> Response {
        if !origin_allowed(&headers) {
            return error(StatusCode::FORBIDDEN, &Json::Null, -32600, "requests from this origin are not taken");
        }
        if let Some(version) = headers.get("mcp-protocol-version").and_then(|value| value.to_str().ok()) {
            if !VERSIONS.contains(&version) {
                return error(
                    StatusCode::BAD_REQUEST,
                    &Json::Null,
                    -32600,
                    format!("unsupported protocol version {version}; this server speaks {}", VERSIONS.join(", ")),
                );
            }
        }
        let Some(method) = message.get("method").and_then(Json::as_str).map(str::to_string) else {
            // A response to something this server never asks, or a batch,
            // which the protocol no longer has.
            return match message.is_object() {
                true => StatusCode::ACCEPTED.into_response(),
                false => error(StatusCode::BAD_REQUEST, &Json::Null, -32600, "one JSON-RPC message is expected"),
            };
        };
        // A notification has no id and gets no answer.
        let Some(id) = message.get("id").cloned() else {
            return StatusCode::ACCEPTED.into_response();
        };
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        match method.as_str() {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Json::as_str).unwrap_or_default();
                let version = VERSIONS.iter().find(|known| **known == asked).unwrap_or(&VERSIONS[0]);
                result(
                    &id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "owl", "title": "Owl", "version": env!("CARGO_PKG_VERSION") },
                        "instructions": INSTRUCTIONS,
                    }),
                )
            }
            "ping" => result(&id, json!({})),
            "tools/list" => result(&id, json!({ "tools": tools() })),
            "tools/call" => {
                let name = params.get("name").and_then(Json::as_str).unwrap_or_default().to_string();
                let arguments = params.get("arguments").cloned().unwrap_or(Json::Null);
                let called = {
                    let name = name.clone();
                    crate::serve::run(move || call(&server, &name, &arguments)).await
                };
                match called {
                    Ok(Some(outcome)) => {
                        let failed = outcome.is_err();
                        let text = outcome.unwrap_or_else(|text| text);
                        result(&id, json!({ "content": [{ "type": "text", "text": text }], "isError": failed }))
                    }
                    Ok(None) => error(StatusCode::OK, &id, -32602, format!("Unknown tool: {name}")),
                    Err(crashed) => error(StatusCode::OK, &id, -32603, format!("the tool did not finish: {crashed}")),
                }
            }
            other => error(StatusCode::OK, &id, -32601, format!("Method not found: {other}")),
        }
    }
}
