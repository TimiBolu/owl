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
        Self(Arc::new(Inner {
            options,
            serving: serving.clone(),
            places: Mutex::new(HashMap::new()),
            opened: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
        }))
    }

    /// The requests this adds to a server.
    pub fn routes(&self) -> Router {
        Router::new()
            .route("/v1/db", get(list))
            .route("/v1/db/:name", axum::routing::put(create))
            .route("/v1/db/:name/*rest", axum::routing::any(pass))
            .with_state(self.clone())
    }

    /// How many databases are open now.
    pub fn open_now(&self) -> usize {
        self.places().iter().filter(|(_, place)| place.open.try_lock().map_or(true, |open| open.is_some())).count()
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
        let file = self.file(name);
        if !make && !file.exists() {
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
        if open.is_none() {
            self.make_room(name).await?;
            let (options, serving, named) = (self.0.options.clone(), self.0.serving.clone(), name.to_string());
            let opened = tokio::task::spawn_blocking(move || {
                std::fs::create_dir_all(&options.directory).map_err(|error| error.to_string())?;
                let store = RustStore::new(&file, options.max_size_bytes).map_err(|error| error.to_string())?;
                if let Some(bytes) = options.decoded_bytes {
                    store.set_decoded_bytes_budget(Some(bytes)).map_err(|error| error.to_string())?;
                }
                Ok::<_, String>(Server {
                    store: StoreSlot(Arc::new(std::sync::RwLock::new(Arc::new(store)))),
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
                })
            })
            .await;
            let server = match opened {
                Ok(Ok(server)) => server,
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
                router: routes().with_state(server.clone()),
                server,
                doing: Arc::new(AtomicUsize::new(0)),
                touched: Arc::new(Mutex::new(Instant::now())),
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
        Ok((database.router.clone(), counted))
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
    /// anything was written, and then its files.
    async fn close(&self, held: &mut Option<Open>) {
        let Some(database) = held.take() else { return };
        let _ = tokio::task::spawn_blocking(move || {
            let store = database.server.store.get();
            let _ = checkpoint_if_written(&store);
            let _ = store.wait_for_maintenance();
            drop(store);
            drop(database);
        })
        .await;
        self.0.closed.fetch_add(1, Ordering::AcqRel);
    }

    /// What is done for the open databases on a timer: transactions left
    /// idle are rolled back, and a database no request has touched since
    /// `idle` before `now` is closed. Says how many were closed.
    pub async fn tend(&self, now: Instant) -> usize {
        let mut closed = 0;
        for (_, place) in self.places() {
            let Ok(mut held) = place.open.try_lock() else { continue };
            let Some(database) = held.as_ref() else { continue };
            let janitor = Janitor { server: database.server.clone() };
            let _ = tokio::task::spawn_blocking(move || janitor.expire_idle_transactions()).await;
            let quiet = now.saturating_duration_since(*database.touched.lock().expect("touched"));
            if quiet >= self.0.options.idle && Self::at_rest(database) {
                self.close(&mut held).await;
                closed += 1;
            }
        }
        closed
    }

    /// Tend the databases for as long as the server runs.
    pub async fn run(self) {
        let every = (self.0.options.idle / 4).clamp(Duration::from_millis(50), Duration::from_secs(15));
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
    let names = tokio::task::spawn_blocking(move || {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.strip_suffix(".owl").map(str::to_string))
            .filter(|name| is_name(name))
            .collect();
        names.sort();
        names
    })
    .await
    .unwrap_or_default();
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
    let made = !databases.file(&name).exists();
    match databases.enter(&name, true).await {
        Ok(_) => axum::Json(json!({ "name": name, "created": made })).into_response(),
        Err(failure) => failure.into_response(),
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
