//! More databases than one in a server.
//!
//! Each is a database of its own: a file in one directory, with its own
//! log, its own writer and its own commits, so that one cannot hold up
//! another's writes or see its rows. What they share is the process: its
//! threads, its memory for packed columns, and its listener. A database
//! is opened by the first request for it and closed when none has come
//! for a while, so a server can keep many more than it holds open.
//!
//! `/v1/db/{name}/query` is to the database `name` what `/v1/query` is to
//! the one the server was started with, and so for every other request.
//!
//! When the server's own database is kept in an object store, so are
//! these: each is claimed, published and has its log shipped as that one
//! is, under its own name, and the directory holds only what this
//! machine needs to write it. They have no lease of their own. The
//! server's lease is the one that says which machine writes, and a
//! server that loses it stops.
//!
//! A reader, and a standby while it stands by, serves each for reading
//! from what its writer published: fetched when it is first asked for,
//! and looked at again as often as the server's own database is.

use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

/// How a server keeps its other databases.
#[derive(Clone, Debug)]
pub struct DatabasesOptions {
    /// The directory they are in: `name` is the file `name.owl` there.
    pub directory: PathBuf,
    /// The most each may grow to, in bytes.
    pub max_size_bytes: usize,
    /// A database no request has touched for this long is closed.
    pub idle: Duration,
    /// The most that are open at one time. Past it, opening one closes
    /// the one left quiet longest.
    pub most_open: usize,
    /// The most requests one database is doing at a time. One more is
    /// refused, so that a busy database does not take every thread.
    pub most_requests: Option<usize>,
    /// The most memory each may hold in decoded rows, in bytes.
    pub decoded_bytes: Option<usize>,
    /// A token for one database, by its name. It opens that database and
    /// no other. The server's own token opens them all.
    pub tokens: HashMap<String, String>,
    /// The most memory all of them together may hold in decoded rows, in
    /// bytes. No one database is given more, and when the open ones hold
    /// more between them the quietest are closed until they do not.
    pub shared_decoded_bytes: Option<usize>,
    /// The object store they are kept in, if they are.
    pub objects: Option<InObjects>,
    /// On a reader: how often to look for what the writer of an open
    /// database has published or shipped since. Without it a database
    /// is as it was when opened, until it is closed and opened again.
    pub refresh: Option<Duration>,
}

/// The object store a server's other databases are kept in.
#[derive(Clone, Debug)]
pub struct InObjects {
    /// The store, and what this server is to the databases in it. A
    /// writer claims each database it opens. One that takes over does
    /// that for a database another machine wrote last. A reader serves
    /// what was published of each, and writes none.
    pub options: ObjectOptions,
    /// Whether a commit is shipped before it is acknowledged.
    pub replicate_wal: bool,
    /// The file name of the server's own database, which no other
    /// database may share: objects are named by it.
    pub taken: Option<String>,
}

impl DatabasesOptions {
    /// Databases in `directory`, with nothing else asked for.
    pub fn in_directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            max_size_bytes: 64 << 30,
            idle: Duration::from_secs(300),
            most_open: 64,
            most_requests: None,
            decoded_bytes: None,
            tokens: HashMap::new(),
            shared_decoded_bytes: None,
            objects: None,
            refresh: None,
        }
    }
}

/// A database that is open.
struct Open {
    server: Server,
    router: Router,
    /// The requests it is doing now.
    doing: Arc<AtomicUsize>,
    /// When the last request for it came.
    touched: Arc<Mutex<Instant>>,
    /// Set when it is a publication being read, not the database itself.
    reading: Option<Reading>,
}

/// What keeps a database open for reading up with its writer.
#[derive(Clone)]
struct Reading {
    reader: Arc<Mutex<Reader>>,
    /// When it last looked for more.
    looked: Arc<Mutex<Instant>>,
}

/// A database's place in the server, open or not. The lock is held while
/// it is opened and while it is closed, so a request never finds it half
/// of either, and it is never open twice.
#[derive(Default)]
struct Place {
    open: tokio::sync::Mutex<Option<Open>>,
}

struct Inner {
    options: DatabasesOptions,
    /// What every database is served with, but for its token and where
    /// its backups go.
    serving: Options,
    places: Mutex<HashMap<String, Arc<Place>>>,
    /// How many have been opened and how many closed, since the start.
    opened: AtomicUsize,
    closed: AtomicUsize,
    /// What this server is to databases in an object store, now.
    role: Mutex<Role>,
    /// When the memory the open databases hold was last added up.
    weighed: Mutex<Instant>,
}

/// The other databases of a server.
#[derive(Clone)]
pub struct Databases(Arc<Inner>);

/// One request under way, counted until it is dropped.
struct Doing(Arc<AtomicUsize>);

impl Drop for Doing {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Whether `name` can be a database's: lower-case letters, digits, `-`
/// and `_`, at most 64, beginning with a letter or a digit. Nothing that
/// could name a file elsewhere.
pub fn is_name(name: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    !name.is_empty()
        && name.len() <= 64
        && plain(name.as_bytes()[0])
        && name.bytes().all(|byte| plain(byte) || byte == b'-' || byte == b'_')
}

impl Databases {
    /// The databases of `options.directory`, each served as `serving`
    /// says the server's own is.
    pub fn new(options: DatabasesOptions, serving: &Options) -> Self {
        let role = options.objects.as_ref().map_or(Role::Writer, |objects| objects.options.role);
        Self(Arc::new(Inner {
            options,
            serving: serving.clone(),
            places: Mutex::new(HashMap::new()),
            opened: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            role: Mutex::new(role),
            weighed: Mutex::new(Instant::now()),
        }))
    }

    /// The requests this adds to a server.
    pub fn routes(&self) -> Router {
        Router::new()
            .route("/v1/db", get(list))
            .route("/v1/db/:name", axum::routing::put(create).delete(remove))
            .route("/v1/db/:name/*rest", axum::routing::any(pass))
            .with_state(self.clone())
    }

    /// How many databases are open now.
    pub fn open_now(&self) -> usize {
        self.places().iter().filter(|(_, place)| place.open.try_lock().map_or(true, |open| open.is_some())).count()
    }

    /// How many bytes the open databases hold in decoded rows, between
    /// them. One being opened or closed at this moment is not counted.
    pub fn decoded_bytes(&self) -> usize {
        let mut held_now = 0usize;
        for (_, place) in self.places() {
            let Ok(held) = place.open.try_lock() else { continue };
            if let Some(database) = held.as_ref() {
                held_now = held_now.saturating_add(database.server.store.get().decoded_bytes());
            }
        }
        held_now
    }

    /// How many times a database has been opened, and closed, since the
    /// server started.
    pub fn opened_and_closed(&self) -> (usize, usize) {
        (self.0.opened.load(Ordering::Acquire), self.0.closed.load(Ordering::Acquire))
    }

    fn places(&self) -> Vec<(String, Arc<Place>)> {
        let places = self.0.places.lock().expect("databases");
        places.iter().map(|(name, place)| (name.clone(), place.clone())).collect()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.options.directory.join(format!("{name}.owl"))
    }

    /// This server has taken its own database over, and from now on
    /// takes over each of these as it is asked for.
    pub fn take_over(&self) {
        *self.0.role.lock().expect("role") = Role::TakeOver;
    }

    fn role(&self) -> Role {
        *self.0.role.lock().expect("role")
    }

    /// The object store the databases are in, if they are in one.
    fn objects(&self) -> Result<Option<Arc<dyn owl_db::storage_engine::ObjectStore>>, Failure> {
        match &self.0.options.objects {
            None => Ok(None),
            Some(kept) => object_store(&kept.options.objects).map(Some).map_err(|error| {
                Failure::new(StatusCode::BAD_GATEWAY, "object_store", format!("reach the object store: {error}"))
            }),
        }
    }

    /// Whether there is a database `name`: its file here, or its pointer
    /// in the object store, where another machine may have made it.
    async fn exists(&self, name: &str) -> Result<bool, Failure> {
        // A reader goes by the pointer alone: a file left here from when
        // this machine was the writer says nothing of the database now.
        let reads = self.0.options.objects.is_some() && self.role() == Role::Reader;
        if !reads && self.file(name).exists() {
            return Ok(true);
        }
        let Some(objects) = self.objects()? else { return Ok(false) };
        let key = format!("{name}.owl");
        tokio::task::spawn_blocking(move || {
            owl_db::storage_engine::Published::pointer_of(objects.as_ref(), &key).map(|pointer| pointer.is_some())
        })
        .await
        .map_err(|error| Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error.to_string()))?
        .map_err(|error| Failure::new(StatusCode::BAD_GATEWAY, "object_store", format!("read the pointer: {error}")))
    }

    /// Refuse to make or remove a database on a server that is not the
    /// writer.
    fn may_write(&self) -> Result<(), Failure> {
        if self.0.options.objects.is_some() && self.role() == Role::Reader {
            return Err(Failure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "not_the_writer",
                "this server is not the writer, and only the writer makes and removes databases; \
                 GET /v1/writer says where it is",
            ));
        }
        Ok(())
    }

    /// What every request for one of them is answered with by a writer
    /// whose lease has run out, as a request for its own database is.
    fn lapsed(&self) -> Option<Response> {
        let why = self.0.serving.lease.refusal()?;
        Some(Failure::new(StatusCode::SERVICE_UNAVAILABLE, "lease_lapsed", why).into_response())
    }

    /// Refuse a database in an object store the name of the server's
    /// own.
    fn may_open(&self, name: &str) -> Result<(), Failure> {
        let Some(kept) = &self.0.options.objects else { return Ok(()) };
        if kept.taken.as_deref() == Some(&format!("{name}.owl")) {
            return Err(Failure::new(
                StatusCode::CONFLICT,
                "name_taken",
                format!("'{name}' is the name the server's own database has in the object store"),
            ));
        }
        Ok(())
    }

    /// Open the database `name` in its file, or in the object store. A
    /// reader opens what was published of it, and is given what keeps
    /// that up with the writer.
    fn open_store(
        options: &DatabasesOptions,
        role: Role,
        name: &str,
    ) -> Result<(Arc<RustStore>, Option<Reader>), String> {
        let file = options.directory.join(format!("{name}.owl"));
        std::fs::create_dir_all(&options.directory).map_err(|error| error.to_string())?;
        let Some(kept) = &options.objects else {
            let store = RustStore::new(&file, options.max_size_bytes).map_err(|error| error.to_string())?;
            return Ok((Arc::new(store), None));
        };
        if role == Role::Reader {
            let (mut reader, store) = Reader::open(&file, options.max_size_bytes, &kept.options)?;
            if kept.replicate_wal {
                // What was shipped since the publication. Without it the
                // publication is still a true state of the database.
                let _ = reader.catch_up(&store);
            }
            return Ok((store, Some(reader)));
        }
        // A database this directory wrote last is claimed again. One
        // another machine wrote last is refused that, and is taken over
        // if this server is one that takes over.
        let claim = ObjectOptions { role: Role::Writer, ..kept.options.clone() };
        match open_writer(&file, options.max_size_bytes, &claim, kept.replicate_wal) {
            Ok((store, _)) => Ok((store, None)),
            Err(_) if role == Role::TakeOver => {
                let take = ObjectOptions { role: Role::TakeOver, ..kept.options.clone() };
                Ok((open_writer(&file, options.max_size_bytes, &take, kept.replicate_wal)?.0, None))
            }
            Err(error) => Err(error),
        }
    }

    /// The most one database may hold in decoded rows.
    fn share(&self) -> Option<usize> {
        match (self.0.options.decoded_bytes, self.0.options.shared_decoded_bytes) {
            (Some(own), Some(shared)) => Some(own.min(shared)),
            (own, shared) => own.or(shared),
        }
    }

    /// Add up what the open databases hold in decoded rows, and while it
    /// is more than they may hold together, close the quietest that is
    /// at rest. `but` is the one a request is about to use. Looked at
    /// ten times a second at most.
    async fn weigh(&self, but: &str) {
        let Some(most) = self.0.options.shared_decoded_bytes else { return };
        {
            let mut weighed = self.0.weighed.lock().expect("weighed");
            if weighed.elapsed() < Duration::from_millis(100) {
                return;
            }
            *weighed = Instant::now();
        }
        loop {
            let mut held_now = 0usize;
            let mut quietest: Option<(Instant, Arc<Place>)> = None;
            for (name, place) in self.places() {
                let Ok(held) = place.open.try_lock() else { continue };
                let Some(database) = held.as_ref() else { continue };
                held_now = held_now.saturating_add(database.server.store.get().decoded_bytes());
                let touched = *database.touched.lock().expect("touched");
                if name != but
                    && Self::at_rest(database)
                    && quietest.as_ref().is_none_or(|(least, _)| touched < *least)
                {
                    quietest = Some((touched, place.clone()));
                }
            }
            if held_now <= most {
                return;
            }
            let Some((_, place)) = quietest else { return };
            let mut held = place.open.lock().await;
            if held.as_ref().is_some_and(Self::at_rest) {
                self.close(&mut held).await;
            }
        }
    }

    /// Whether a request may use the database `name`, or with `None` do
    /// what is the server's own to allow: list the databases, make one.
    fn admits(&self, name: Option<&str>, request: &Request) -> bool {
        let own = name.and_then(|name| self.0.options.tokens.get(name));
        match (&self.0.serving.token, own) {
            (None, None) => true,
            (Some(servers), None) => carries(request, servers),
            (None, Some(own)) => carries(request, own),
            (Some(servers), Some(own)) => carries(request, servers) || carries(request, own),
        }
    }

    /// The database `name`, open, and a count of this request against
    /// it. It is opened if it is not, and made first if `make` says so.
    async fn enter(&self, name: &str, make: bool) -> Result<(Router, Doing), Failure> {
        self.may_open(name)?;
        if make {
            self.may_write()?;
        }
        if !make && !self.exists(name).await? {
            return Err(Failure::new(
                StatusCode::NOT_FOUND,
                "no_such_database",
                format!("there is no database '{name}' here; PUT /v1/db/{name} makes one"),
            ));
        }
        let place = {
            let mut places = self.0.places.lock().expect("databases");
            places.entry(name.to_string()).or_default().clone()
        };
        let mut open = place.open.lock().await;
        // One opened for reading before this server took over is now
        // this server's to write: it is closed, and opened as that.
        if open.as_ref().is_some_and(|database| database.reading.is_some()) && self.role() != Role::Reader {
            self.close(&mut open).await;
        }
        if open.is_none() {
            self.make_room(name).await?;
            let (options, serving, named) = (self.0.options.clone(), self.0.serving.clone(), name.to_string());
            let (role, share) = (self.role(), self.share());
            let opened = tokio::task::spawn_blocking(move || {
                let (store, reader) = Self::open_store(&options, role, &named)?;
                if let Some(bytes) = share {
                    store.set_decoded_bytes_budget(Some(bytes)).map_err(|error| error.to_string())?;
                }
                let server = Server {
                    store: StoreSlot(Arc::new(std::sync::RwLock::new(store))),
                    options: Arc::new(Options {
                        // Who may come in was settled at the door.
                        token: None,
                        backup_directory: serving.backup_directory.map(|backups| backups.join(&named)),
                        lease: LeaseGate::default(),
                        pointer: None,
                        ..serving
                    }),
                    transactions: Arc::new(Mutex::new(HashMap::new())),
                    keys_in_hand: Arc::new((Mutex::new(HashSet::new()), Condvar::new())),
                    plans: PlanCache::default(),
                };
                Ok::<_, String>((server, reader))
            })
            .await;
            let (server, reader) = match opened {
                Ok(Ok(opened)) => opened,
                Ok(Err(error)) => {
                    return Err(Failure::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("open the database '{name}': {error}"),
                    ))
                }
                Err(error) => {
                    return Err(Failure::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("open the database '{name}': {error}"),
                    ))
                }
            };
            self.0.opened.fetch_add(1, Ordering::AcqRel);
            *open = Some(Open {
                // Its health is asked for like the rest, past the door.
                router: routes().route("/v1/health", get(health)).with_state(server.clone()),
                server,
                doing: Arc::new(AtomicUsize::new(0)),
                touched: Arc::new(Mutex::new(Instant::now())),
                reading: reader.map(|reader| Reading {
                    reader: Arc::new(Mutex::new(reader)),
                    looked: Arc::new(Mutex::new(Instant::now())),
                }),
            });
        }
        let database = open.as_ref().expect("opened above");
        // Counted while the place is held, so that a database is never
        // closed between a request finding it open and using it.
        let doing = database.doing.fetch_add(1, Ordering::AcqRel);
        let counted = Doing(database.doing.clone());
        if self.0.options.most_requests.is_some_and(|most| doing >= most) {
            return Err(Failure::new(
                StatusCode::TOO_MANY_REQUESTS,
                "busy",
                format!("the database '{name}' is doing as many requests as it may at one time; send this one again"),
            ));
        }
        *database.touched.lock().expect("touched") = Instant::now();
        let router = database.router.clone();
        drop(open);
        self.weigh(name).await;
        Ok((router, counted))
    }

    /// Before opening `name`: if as many databases are open as may be,
    /// close the one left quiet longest. Refuse if every one is busy.
    async fn make_room(&self, name: &str) -> Result<(), Failure> {
        loop {
            let mut open = 0;
            let mut quietest: Option<(Instant, Arc<Place>)> = None;
            for (other, place) in self.places() {
                if other == name {
                    continue;
                }
                // One being opened or closed now is counted as open.
                let Ok(held) = place.open.try_lock() else {
                    open += 1;
                    continue;
                };
                let Some(database) = held.as_ref() else { continue };
                open += 1;
                let touched = *database.touched.lock().expect("touched");
                if Self::at_rest(database) && quietest.as_ref().is_none_or(|(least, _)| touched < *least) {
                    quietest = Some((touched, place.clone()));
                }
            }
            if open < self.0.options.most_open.max(1) {
                return Ok(());
            }
            let Some((_, place)) = quietest else {
                return Err(Failure::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "too_many_open",
                    format!(
                        "{open} databases are open, which is as many as this server keeps open, and every one \
                         is in use; send this again"
                    ),
                ));
            };
            let mut held = place.open.lock().await;
            if held.as_ref().is_some_and(Self::at_rest) {
                self.close(&mut held).await;
            }
        }
    }

    /// Whether a database is doing nothing: no request, and no
    /// transaction left open that a client may come back to.
    fn at_rest(database: &Open) -> bool {
        database.doing.load(Ordering::Acquire) == 0
            && database.server.transactions.lock().map_or(false, |open| open.is_empty())
    }

    /// Close the database in a place that is held: a checkpoint if
    /// anything was written, and then its files. One that was only
    /// being read has nothing of its own to keep.
    async fn close(&self, held: &mut Option<Open>) {
        let Some(database) = held.take() else { return };
        let _ = tokio::task::spawn_blocking(move || {
            let store = database.server.store.get();
            if database.reading.is_none() {
                let _ = checkpoint_if_written(&store);
            }
            let _ = store.wait_for_maintenance();
            drop(store);
            drop(database);
        })
        .await;
        self.0.closed.fetch_add(1, Ordering::AcqRel);
    }

    /// What is done for the open databases on a timer: transactions left
    /// idle are rolled back, a database no request has touched since
    /// `idle` before `now` is closed, and one being read is brought up
    /// with its writer when that is due. Says how many were closed.
    pub async fn tend(&self, now: Instant) -> usize {
        let mut closed = 0;
        let mut reading = Vec::new();
        for (name, place) in self.places() {
            let Ok(mut held) = place.open.try_lock() else { continue };
            let Some(database) = held.as_ref() else { continue };
            let janitor = Janitor { server: database.server.clone() };
            let _ = tokio::task::spawn_blocking(move || janitor.expire_idle_transactions()).await;
            let quiet = now.saturating_duration_since(*database.touched.lock().expect("touched"));
            if quiet >= self.0.options.idle && Self::at_rest(database) {
                self.close(&mut held).await;
                closed += 1;
                continue;
            }
            if let (Some(every), Some(read)) = (self.0.options.refresh, &database.reading) {
                let mut looked = read.looked.lock().expect("looked");
                if now.saturating_duration_since(*looked) >= every {
                    *looked = now;
                    reading.push((name, place.clone(), read.reader.clone(), database.server.store.clone()));
                }
            }
        }
        // The place is not held while a database is fetched, so that the
        // requests for it are answered meanwhile from what it has.
        for (name, place, reader, slot) in reading {
            closed += usize::from(self.refresh(&name, &place, reader, slot).await);
        }
        closed
    }

    /// Bring a database being read up with its writer. If the database
    /// has been removed it is closed, requests under way finishing
    /// against the copy they began with, and this says so.
    async fn refresh(&self, name: &str, place: &Arc<Place>, reader: Arc<Mutex<Reader>>, slot: StoreSlot) -> bool {
        let live = self.0.options.objects.as_ref().is_some_and(|kept| kept.replicate_wal);
        let (current, share) = (slot.get(), self.share());
        let looked = tokio::task::spawn_blocking(move || {
            let mut reader = reader.lock().expect("reader");
            let newer = if live { reader.refresh_live(&current) } else { reader.refresh() };
            if reader.gone() {
                return Ok(Err(()));
            }
            let newer = newer?;
            if let (Some(store), Some(bytes)) = (&newer, share) {
                store.set_decoded_bytes_budget(Some(bytes)).map_err(|error| error.to_string())?;
            }
            Ok::<_, String>(Ok(newer))
        })
        .await;
        match looked {
            // Removed by its writer: there is nothing left to read.
            Ok(Ok(Err(()))) => {
                let mut held = place.open.lock().await;
                if held.as_ref().is_some_and(|database| database.reading.is_some()) {
                    self.close(&mut held).await;
                    return true;
                }
                false
            }
            Ok(Ok(Ok(Some(store)))) => {
                let held = place.open.lock().await;
                // Closed meanwhile, or opened as the writer after a
                // take-over: what was fetched is of no use then.
                if held.as_ref().is_some_and(|database| database.reading.is_some() && database.server.store.same(&slot))
                {
                    slot.replace(store);
                }
                false
            }
            Ok(Ok(Ok(None))) => false,
            // What it has is still served.
            Ok(Err(error)) => {
                eprintln!("refresh of the database '{name}' failed: {error}");
                false
            }
            Err(_) => false,
        }
    }

    /// Tend the databases for as long as the server runs.
    pub async fn run(self) {
        let every = (self.0.options.idle / 4).clamp(Duration::from_millis(50), Duration::from_secs(15));
        let every = self.0.options.refresh.map_or(every, |refresh| every.min(refresh.max(Duration::from_millis(50))));
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            self.tend(Instant::now()).await;
        }
    }

    /// Close every database, as a server does before it stops.
    pub async fn close_all(&self) {
        for (_, place) in self.places() {
            let mut held = place.open.lock().await;
            self.close(&mut held).await;
        }
    }
}

fn refused() -> Response {
    Failure::new(StatusCode::UNAUTHORIZED, "unauthorized", "a valid bearer token is required").into_response()
}

fn bad_name(name: &str) -> Response {
    Failure::new(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        format!(
            "'{name}' cannot name a database: a name is lower-case letters, digits, '-' and '_', at most 64, \
             beginning with a letter or a digit"
        ),
    )
    .into_response()
}

/// The databases in the directory, and whether each is open.
async fn list(State(databases): State<Databases>, request: Request) -> Response {
    if !databases.admits(None, &request) {
        return refused();
    }
    let open: HashSet<String> = databases
        .places()
        .into_iter()
        .filter(|(_, place)| place.open.try_lock().map_or(true, |open| open.is_some()))
        .map(|(name, _)| name)
        .collect();
    let directory = databases.0.options.directory.clone();
    let objects = match databases.objects() {
        Ok(objects) => objects,
        Err(failure) => return failure.into_response(),
    };
    let taken = databases.0.options.objects.as_ref().and_then(|kept| kept.taken.clone());
    let names = tokio::task::spawn_blocking(move || {
        let mut names: std::collections::BTreeSet<String> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.strip_suffix(".owl").map(str::to_string))
            .collect();
        // One another machine made has no file here, and has a pointer.
        if let Some(objects) = objects {
            for key in objects.list("")? {
                if taken.as_deref() == key.strip_suffix(".published") {
                    continue;
                }
                if let Some(name) = key.strip_suffix(".owl.published") {
                    names.insert(name.to_string());
                }
            }
        }
        Ok::<_, std::io::Error>(names.into_iter().filter(|name| is_name(name)).collect::<Vec<String>>())
    })
    .await;
    let names = match names {
        Ok(Ok(names)) => names,
        Ok(Err(error)) => {
            return Failure::new(StatusCode::BAD_GATEWAY, "object_store", format!("list the databases: {error}"))
                .into_response()
        }
        Err(error) => {
            return Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error.to_string()).into_response()
        }
    };
    let listed: Vec<Json> = names.iter().map(|name| json!({ "name": name, "open": open.contains(name) })).collect();
    axum::Json(json!({ "databases": listed })).into_response()
}

/// Make the database `name`, if it is not there already.
async fn create(State(databases): State<Databases>, Path(name): Path<String>, request: Request) -> Response {
    if !databases.admits(None, &request) {
        return refused();
    }
    if !is_name(&name) {
        return bad_name(&name);
    }
    if let Some(lapsed) = databases.lapsed() {
        return lapsed;
    }
    let made = match databases.exists(&name).await {
        Ok(exists) => !exists,
        Err(failure) => return failure.into_response(),
    };
    match databases.enter(&name, true).await {
        Ok(_) => axum::Json(json!({ "name": name, "created": made })).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// Remove the database `name`: its files here and, where it is kept in
/// an object store, its objects. Refused while anything is using it.
async fn remove(State(databases): State<Databases>, Path(name): Path<String>, request: Request) -> Response {
    if !databases.admits(None, &request) {
        return refused();
    }
    if !is_name(&name) {
        return bad_name(&name);
    }
    if let Some(lapsed) = databases.lapsed() {
        return lapsed;
    }
    if let Err(failure) = databases.may_open(&name).and_then(|()| databases.may_write()) {
        return failure.into_response();
    }
    match databases.exists(&name).await {
        Ok(true) => {}
        Ok(false) => {
            return Failure::new(
                StatusCode::NOT_FOUND,
                "no_such_database",
                format!("there is no database '{name}' here"),
            )
            .into_response()
        }
        Err(failure) => return failure.into_response(),
    }
    let objects = match databases.objects() {
        Ok(objects) => objects,
        Err(failure) => return failure.into_response(),
    };
    let place = {
        let mut places = databases.0.places.lock().expect("databases");
        places.entry(name.clone()).or_default().clone()
    };
    // Held until the files are gone, so that no request opens the
    // database while it is being removed.
    let mut held = place.open.lock().await;
    if let Some(database) = held.take() {
        if !Databases::at_rest(&database) {
            *held = Some(database);
            return Failure::new(
                StatusCode::CONFLICT,
                "in_use",
                format!("the database '{name}' is doing a request or has a transaction open; it is not removed"),
            )
            .into_response();
        }
        // Nothing of it is kept, so it is closed without a checkpoint.
        let _ = tokio::task::spawn_blocking(move || {
            let _ = database.server.store.get().wait_for_maintenance();
            drop(database);
        })
        .await;
        databases.0.closed.fetch_add(1, Ordering::AcqRel);
    }
    let (directory, file) = (databases.0.options.directory.clone(), format!("{name}.owl"));
    let removed = tokio::task::spawn_blocking(move || {
        // The pointer goes first: without it there is no database, and
        // what is left of one is only objects nothing refers to.
        if let Some(objects) = objects {
            objects.delete(&format!("{file}.published"))?;
            for key in objects.list(&file)? {
                objects.delete(&key)?;
            }
        }
        // Every file of a database begins with the name of its file,
        // and a name has no '.' in it, so no other database's does.
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with(&file) {
                continue;
            }
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok::<_, std::io::Error>(())
    })
    .await;
    drop(held);
    databases.0.places.lock().expect("databases").remove(&name);
    match removed {
        Ok(Ok(())) => axum::Json(json!({ "name": name, "deleted": true })).into_response(),
        Ok(Err(error)) => Failure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("remove the database '{name}': {error}"),
        )
        .into_response(),
        Err(error) => {
            Failure::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error.to_string()).into_response()
        }
    }
}

/// A request for the database `name`: the rest of its path is what is
/// asked, as `/v1/{rest}` is asked of the server's own database.
async fn pass(
    State(databases): State<Databases>,
    Path((name, rest)): Path<(String, String)>,
    mut request: Request,
) -> Response {
    if !is_name(&name) {
        return bad_name(&name);
    }
    if !databases.admits(Some(&name), &request) {
        return refused();
    }
    // The server's lease is theirs, and so is its answer to who the
    // writer is: a client of one of these asks here, and is told where
    // the server that writes them all is.
    if rest == "writer" && databases.0.options.objects.is_some() {
        return who_writes(Arc::new(databases.0.serving.clone())).await;
    }
    if let Some(lapsed) = databases.lapsed() {
        return lapsed;
    }
    let (router, _doing) = match databases.enter(&name, false).await {
        Ok(entered) => entered,
        Err(failure) => return failure.into_response(),
    };
    // A model's tools are at /mcp for the server's own database, and at
    // /v1/db/{name}/mcp for this one.
    let inner = match rest.as_str() {
        "mcp" => "/mcp".to_string(),
        rest => format!("/v1/{rest}"),
    };
    let inner = match request.uri().query() {
        Some(query) => format!("{inner}?{query}"),
        None => inner,
    };
    // What the path matched here is not what it matches there: the
    // database's own requests read their own path, `{id}` and all.
    request.extensions_mut().clear();
    match inner.parse() {
        Ok(uri) => *request.uri_mut() = uri,
        Err(_) => {
            return Failure::new(StatusCode::BAD_REQUEST, "invalid_request", "the path cannot be read").into_response()
        }
    }
    match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}
