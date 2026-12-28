use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hyper::body::Bytes;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::plain::Plain;
use crate::{Checked, Error, Transaction};

/// Talks to one owl-server. Clone it freely: the clones share one pool of
/// connections, and the server they talk to when the client follows the
/// writer to another.
#[derive(Clone, Debug)]
pub struct Client {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// The address of the server the client talks to now.
    place: Mutex<Arc<str>>,
    /// The other servers that can say who the writer is.
    servers: Vec<String>,
    follow: bool,
    /// `/v1/db/{name}`, or empty for the server's own database.
    database: String,
    token: Option<String>,
    http: reqwest::Client,
    /// What sends plain HTTP, unless the application gave its own client.
    plain: Option<Plain>,
    attempts: u32,
    retries: u32,
    /// The highest commit number any answer has carried.
    lsn: AtomicU64,
}

/// Sets up a [`Client`]. Made by [`Client::builder`].
#[derive(Debug)]
pub struct Builder {
    base: String,
    token: Option<String>,
    http: Option<reqwest::Client>,
    attempts: u32,
    retries: u32,
    timeout: Duration,
    database: Option<String>,
    servers: Vec<String>,
    follow: bool,
}

/// How one request may be sent when its server is not the writer.
#[derive(Clone, Copy)]
pub(crate) struct Sent {
    /// It writes nothing, so it may be sent to another server when this
    /// one cannot be reached. A request with a key may too, whatever this
    /// says: the new writer knows the key if it has the write.
    again: bool,
    /// It may be sent to another server when this one refuses it for not
    /// being the writer: nothing was done, so any request may, except one
    /// in a transaction, which lives on the server that opened it.
    moves: bool,
    /// It is about the server's databases, not of one.
    server: bool,
}

impl Sent {
    /// A request outside a transaction that may write.
    pub(crate) const ALONE: Sent = Sent { again: false, moves: true, server: false };
    /// A request that writes nothing.
    const READ: Sent = Sent { again: true, moves: true, server: false };
    /// A request in a transaction.
    pub(crate) const HELD: Sent = Sent { again: false, moves: false, server: false };
    /// A request about the server's databases.
    const SERVER: Sent = Sent { again: false, moves: true, server: true };
}

impl Builder {
    /// Send `token` as the bearer token on every request.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// How many times [`Client::transaction`] runs its work before giving
    /// up on a conflict. The default is 3; nought is taken as one.
    pub fn transaction_attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts.max(1);
        self
    }

    /// How many more times a write is sent when no answer came to it. The
    /// default is 2; nought turns it off.
    ///
    /// A query or insert outside a transaction, and a commit, carry an
    /// `Idempotency-Key` of the driver's making, and the server applies a
    /// write once however many times it arrives with the same key. So when
    /// the connection fails before an answer comes, the same request is
    /// sent again after a short pause, and the answer is that of the one
    /// time it ran. An answer from the server, whatever its status, is
    /// never sent for again.
    ///
    /// A query marked [`QueryOptions::read_only`] or
    /// [`QueryOptions::reads`] carries no key and is sent once: the server
    /// does not keep reads, so sending one again would only run it again.
    pub fn write_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// How long one request may take from start to finish. The default is
    /// 30 seconds.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Name one database of a server that holds many: every request then
    /// goes to `/v1/db/{database}/...`. Without it the client talks to the
    /// server's own database. An empty name is taken as none.
    pub fn database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into()).filter(|name| !name.is_empty());
        self
    }

    /// The addresses of the other servers of a database kept in an object
    /// store: its standby and its readers. When the server the client was
    /// made for stops being the writer, the client asks them who the
    /// writer is now and goes there: see [`Client::find_writer`].
    pub fn servers<S: Into<String>>(mut self, servers: impl IntoIterator<Item = S>) -> Self {
        self.servers = servers.into_iter().map(|server| server.into().trim_end_matches('/').to_string()).collect();
        self
    }

    /// Whether the client goes to the new writer by itself when its server
    /// refuses a request because it is no longer the writer, or cannot be
    /// reached. On unless this says otherwise. [`Client::find_writer`]
    /// works either way.
    pub fn follow_writer(mut self, follow: bool) -> Self {
        self.follow = follow;
        self
    }

    /// Use this HTTP client, for its timeouts, proxy or connection pool.
    /// [`Builder::timeout`] then has no effect. Every request goes through
    /// it; without one, plain HTTP takes a shorter path.
    pub fn http_client(mut self, http: reqwest::Client) -> Self {
        self.http = Some(http);
        self
    }

    pub fn build(self) -> Client {
        let plain = match self.http {
            Some(_) => None,
            None => Plain::new(self.timeout),
        };
        let http = self.http.unwrap_or_else(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(self.timeout)
                .build()
                .expect("an HTTP client with these settings can always be made")
        });
        Client {
            inner: Arc::new(Inner {
                place: Mutex::new(self.base.into()),
                servers: self.servers,
                follow: self.follow,
                database: self.database.map(|name| format!("/v1/db/{}", percent_encoded(&name))).unwrap_or_default(),
                token: self.token,
                http,
                plain,
                attempts: self.attempts,
                retries: self.retries,
                lsn: AtomicU64::new(0),
            }),
        }
    }
}

/// Limits on one query.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryOptions {
    read_only: bool,
    reads: bool,
    max_ms: Option<u64>,
    max_rows: Option<u64>,
    min_lsn: Option<u64>,
}

impl QueryOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse the statement if it would write. Outside a transaction such
    /// a query is sent once, with no `Idempotency-Key`: see
    /// [`Builder::write_retries`].
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Say the statement is known not to write. Outside a transaction it
    /// is then sent once, with no `Idempotency-Key`, as one marked
    /// [`QueryOptions::read_only`] is. Unlike that, it asks nothing of the
    /// server: it changes only what the client does. The functions owlgen
    /// writes use it for the statements the server said do not write.
    pub fn reads(mut self, reads: bool) -> Self {
        self.reads = reads;
        self
    }

    /// Stop the statement once it has run this many milliseconds.
    pub fn max_ms(mut self, milliseconds: u64) -> Self {
        self.max_ms = Some(milliseconds);
        self
    }

    /// Stop the statement once it holds more rows than this at one time.
    pub fn max_rows(mut self, rows: u64) -> Self {
        self.max_rows = Some(rows);
        self
    }

    /// Answer only from a server that has reached this commit, such as one
    /// client's [`Client::last_lsn`] after its write. A server that has
    /// not, a replica still behind, refuses with an error for which
    /// [`Error::is_stale`] holds. The driver does not ask again by itself.
    pub fn min_lsn(mut self, lsn: u64) -> Self {
        self.min_lsn = Some(lsn);
        self
    }
}

/// What a script did.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ScriptReport {
    /// What the last statement gave, when it was a query.
    pub rows: Vec<Value>,
    /// How many statements ran.
    pub statements: u64,
    /// How many of them declared a schema.
    pub schemas: u64,
    /// How many of them were queries.
    pub queries: u64,
    /// How many of them declared a function.
    pub functions: u64,
}

/// One database of a server that holds many.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Database {
    pub name: String,
    /// Whether the server has it open now.
    #[serde(default)]
    pub open: bool,
}

#[derive(Deserialize)]
struct Rows<T> {
    rows: Vec<T>,
    #[serde(default)]
    lsn: Option<u64>,
}

#[derive(Deserialize)]
struct Inserted {
    ids: Vec<String>,
    #[serde(default)]
    lsn: Option<u64>,
}

#[derive(Deserialize)]
struct Opened {
    transaction: u64,
}

impl Client {
    /// A client for the server at `url`, such as `http://127.0.0.1:7878`,
    /// with no token.
    pub fn new(url: impl Into<String>) -> Self {
        Self::builder(url).build()
    }

    /// A client for the server at `url`, to be set up further.
    pub fn builder(url: impl Into<String>) -> Builder {
        Builder {
            base: url.into().trim_end_matches('/').to_string(),
            token: None,
            http: None,
            attempts: 3,
            retries: 2,
            timeout: Duration::from_secs(30),
            database: None,
            servers: Vec::new(),
            follow: true,
        }
    }

    /// The address of the server the client talks to now. It is the one
    /// the client was made for until the client follows the writer to
    /// another.
    pub fn url(&self) -> String {
        self.place().to_string()
    }

    fn place(&self) -> Arc<str> {
        self.inner.place.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// The number of the database's last commit, as the latest answer to
    /// this client or a clone of it gave it: the highest seen, and nought
    /// before any. Answers to a query or insert outside a transaction and
    /// to a commit carry it, so after a write it is at or past that
    /// write's own commit. Give it to [`QueryOptions::min_lsn`] to read
    /// the write back from another server.
    pub fn last_lsn(&self) -> u64 {
        self.inner.lsn.load(Ordering::SeqCst)
    }

    pub(crate) fn note_lsn(&self, lsn: Option<u64>) {
        if let Some(lsn) = lsn {
            self.inner.lsn.fetch_max(lsn, Ordering::SeqCst);
        }
    }

    /// Whether the server is up, and its version: `{status, version}`.
    pub async fn health(&self) -> Result<Value, Error> {
        self.call(Method::GET, "/v1/health", None).await
    }

    /// Run one OQL statement and decode its rows.
    ///
    /// `params` gives the statement's `$name` parameters: anything that
    /// serialises to a JSON object, such as `json!({ "id": id })`, a map or
    /// a struct. Pass `()` when there are none.
    ///
    /// Each row is decoded into `T`. Name [`crate::Row`] or
    /// [`serde_json::Value`] to have rows as the server sent them, fields
    /// in the order the statement asked for.
    pub async fn query<T: DeserializeOwned>(&self, text: &str, params: impl Serialize) -> Result<Vec<T>, Error> {
        self.run_query(None, text, params, QueryOptions::default()).await
    }

    /// Run one OQL statement within limits: read only, for so long,
    /// holding so many rows, or from a server that has reached a commit.
    pub async fn query_with<T: DeserializeOwned>(
        &self,
        text: &str,
        params: impl Serialize,
        options: QueryOptions,
    ) -> Result<Vec<T>, Error> {
        self.run_query(None, text, params, options).await
    }

    /// Add documents to a collection in one commit: all of them or, if any
    /// is refused, none. `documents` is a list of structs or maps. A
    /// reference is given as the id it points at and a timestamp as RFC
    /// 3339 text. Gives the ids of the documents inserted.
    pub async fn insert(&self, collection: &str, documents: impl Serialize) -> Result<Vec<String>, Error> {
        self.run_insert(None, collection, documents).await
    }

    /// Run an OQL script: schema declarations, functions and statements,
    /// in order. It is how a schema is created or changed.
    pub async fn script(&self, source: &str) -> Result<ScriptReport, Error> {
        self.call(Method::POST, "/v1/script", Some(json!({ "source": source }))).await
    }

    /// Ask whether a statement would be accepted, without running it. The
    /// answer is `{ok: true, collection, writes, one, parameters, takes,
    /// gives}` or `{ok: false, problem}`; both are answers, not errors.
    pub async fn check(&self, text: &str) -> Result<Value, Error> {
        self.request(Method::POST, "/v1/check", Some(&json!({ "query": text })), None, Sent::READ).await.0
    }

    /// The same as [`Client::check`], read into a [`Checked`]: whether the
    /// statement is accepted and, if so, what it takes and gives.
    pub async fn checked(&self, text: &str) -> Result<Checked, Error> {
        self.request(Method::POST, "/v1/check", Some(&json!({ "query": text })), None, Sent::READ).await.0
    }

    /// What is in the database: collections, fields, relationships,
    /// indexes and functions, and the same as schema text under `text`.
    pub async fn catalogue(&self) -> Result<Value, Error> {
        self.request(Method::GET, "/v1/catalogue", None, None, Sent::READ).await.0
    }

    /// Take a backup into the server's backup directory. Gives
    /// `{name, bytes, files, committed_lsn}`.
    pub async fn backup(&self) -> Result<Value, Error> {
        self.call(Method::POST, "/v1/backups", Some(json!({}))).await
    }

    /// The databases of a server that holds many, in order of name. It
    /// asks the server, whatever database the client was made with.
    pub async fn databases(&self) -> Result<Vec<Database>, Error> {
        #[derive(Deserialize)]
        struct Listed {
            databases: Vec<Database>,
        }
        let listed: Listed = self.request(Method::GET, "/v1/db", None, None, Sent::SERVER).await.0?;
        Ok(listed.databases)
    }

    /// Make the database `name` on a server that holds many, if it is not
    /// there. Gives whether it was made now. A client made with
    /// [`Builder::database`] of that name then talks to it.
    pub async fn create_database(&self, name: &str) -> Result<bool, Error> {
        #[derive(Deserialize)]
        struct Made {
            created: bool,
        }
        let path = format!("/v1/db/{}", percent_encoded(name));
        let made: Made = self.request(Method::PUT, &path, None, None, Sent::SERVER).await.0?;
        Ok(made.created)
    }

    /// Remove the database `name` and everything in it. The server
    /// refuses, with the code `in_use`, while a request or an open
    /// transaction is using it.
    pub async fn delete_database(&self, name: &str) -> Result<(), Error> {
        let path = format!("/v1/db/{}", percent_encoded(name));
        self.request::<Value>(Method::DELETE, &path, None, None, Sent::SERVER).await.0.map(|_| ())
    }

    /// Ask who the writer is now, and go there. Gives whether the client
    /// moved to another server; its clones move with it.
    ///
    /// A database kept in an object store has one writer, and a standby
    /// takes its place when it stops. The server the client talks to is
    /// asked first, then each of [`Builder::servers`], and the first that
    /// names a writer with an address is believed. The client calls this
    /// by itself when its server refuses a request because it is no longer
    /// the writer, or cannot be reached; the request is then sent to the
    /// new writer if it can be sent again safely. A read can, and so can a
    /// write with a key: the key is kept in the same commit as the write,
    /// so the new writer has it if it has the write, and makes the write
    /// once either way. Opening a transaction is sent again too, since it
    /// writes nothing. A script or a statement in a transaction has no
    /// key: its failure goes to the caller, and the next request goes to
    /// the new writer.
    pub async fn find_writer(&self) -> bool {
        self.find_writer_from(&self.place(), true).await
    }

    /// Open a transaction. Prefer [`Client::transaction`], which commits,
    /// rolls back and retries for you. A transaction left untouched for
    /// longer than the server's idle time is rolled back by the server.
    pub async fn begin(&self) -> Result<Transaction, Error> {
        // Opening one writes nothing: if this server cannot be reached and
        // another is the writer, it is opened there. One the lost server
        // did open is rolled back by it when left idle.
        let opened: Opened = self.request(Method::POST, "/v1/transactions", Some(&json!({})), None, Sent::READ).await.0?;
        Ok(Transaction::new(self.clone(), opened.transaction))
    }

    /// Run `work` in a transaction and commit it.
    ///
    /// ```no_run
    /// # use owl_client::{Client, Error};
    /// # use serde_json::{json, Value};
    /// # async fn example(db: Client, from: &str, to: &str) -> Result<(), Error> {
    /// db.transaction(|tx| async move {
    ///     tx.query::<Value>("accounts.where { .id == $id }.update { balance: .balance - 5 }", json!({ "id": from })).await?;
    ///     tx.query::<Value>("accounts.where { .id == $id }.update { balance: .balance + 5 }", json!({ "id": to })).await?;
    ///     Ok::<_, Error>(())
    /// })
    /// .await
    /// # }
    /// ```
    ///
    /// If `work` gives an error the transaction is rolled back and the
    /// error returned. The error may be the caller's own type, so long as
    /// one of the driver's can be turned into it.
    ///
    /// If the commit is refused because another commit changed a document
    /// this one wrote, `work` is run again in a new transaction, so it must
    /// read what it needs afresh each time and must not do anything outside
    /// the database that cannot be repeated. After the configured number of
    /// attempts the conflict is returned.
    ///
    /// The same is done when no answer came to the commit and, sent again,
    /// it is answered `no_such_transaction`: the commit was not made.
    ///
    /// If the returned future is dropped part way, nothing is committed and
    /// the server rolls the transaction back when its idle time is up.
    pub async fn transaction<T, E, F, Fut>(&self, mut work: F) -> Result<T, E>
    where
        F: FnMut(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<Error>,
    {
        let mut attempt = 1;
        loop {
            let tx = self.begin().await?;
            let done = match work(tx.clone()).await {
                Ok(done) => done,
                Err(error) => {
                    // The work's error is the one worth reporting.
                    let _ = tx.rollback().await;
                    return Err(error);
                }
            };
            let (committed, resent) = tx.commit_once().await;
            match committed {
                Ok(()) => return Ok(done),
                // Sent again and not known: the commit was not made.
                Err(error)
                    if (error.is_conflict() || (resent && error.code() == "no_such_transaction"))
                        && attempt < self.inner.attempts =>
                {
                    attempt += 1
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub(crate) async fn run_query<T: DeserializeOwned>(
        &self,
        transaction: Option<u64>,
        text: &str,
        params: impl Serialize,
        options: QueryOptions,
    ) -> Result<Vec<T>, Error> {
        let mut body = Map::new();
        body.insert("query".into(), json!(text));
        match serde_json::to_value(params).map_err(Error::Encode)? {
            Value::Null => {}
            params @ Value::Object(_) => {
                body.insert("params".into(), params);
            }
            _ => return Err(Error::Encode(serde::ser::Error::custom("parameters are names and their values"))),
        }
        if let Some(transaction) = transaction {
            body.insert("transaction".into(), json!(transaction));
        }
        if options.read_only {
            body.insert("read_only".into(), json!(true));
        }
        if let Some(max_ms) = options.max_ms {
            body.insert("max_ms".into(), json!(max_ms));
        }
        if let Some(max_rows) = options.max_rows {
            body.insert("max_rows".into(), json!(max_rows));
        }
        if let Some(min_lsn) = options.min_lsn {
            body.insert("min_lsn".into(), json!(min_lsn));
        }
        let body = Value::Object(body);
        // The server refuses a key on a statement inside a transaction,
        // and keeps no read: one marked read only, or known to read, is
        // sent once.
        let answer: Rows<T> = match transaction {
            None if !options.read_only && !options.reads => self.call_keyed("/v1/query", body, Sent::ALONE).await.0?,
            // A read on its own writes nothing: another server may answer it.
            None => self.request(Method::POST, "/v1/query", Some(&body), None, Sent::READ).await.0?,
            Some(_) => self.request(Method::POST, "/v1/query", Some(&body), None, Sent::HELD).await.0?,
        };
        self.note_lsn(answer.lsn);
        Ok(answer.rows)
    }

    pub(crate) async fn run_insert(
        &self,
        transaction: Option<u64>,
        collection: &str,
        documents: impl Serialize,
    ) -> Result<Vec<String>, Error> {
        let documents = serde_json::to_value(documents).map_err(Error::Encode)?;
        let mut body = json!({ "collection": collection, "documents": documents });
        if let Some(transaction) = transaction {
            body["transaction"] = json!(transaction);
        }
        let answer: Inserted = match transaction {
            Some(_) => self.request(Method::POST, "/v1/insert", Some(&body), None, Sent::HELD).await.0?,
            None => self.call_keyed("/v1/insert", body, Sent::ALONE).await.0?,
        };
        self.note_lsn(answer.lsn);
        Ok(answer.ids)
    }

    /// One request outside a transaction, and its answer decoded or its
    /// failure as an error.
    pub(crate) async fn call<A: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<A, Error> {
        self.request(method, path, body.as_ref(), None, Sent::ALONE).await.0
    }

    /// One request in a transaction. It stays with the server that opened
    /// the transaction.
    pub(crate) async fn held<A: DeserializeOwned>(&self, method: Method, path: &str, body: Value) -> Result<A, Error> {
        self.request(method, path, Some(&body), None, Sent::HELD).await.0
    }

    /// A write the server applies once however often it is sent: it goes
    /// with a key made for this call, and is sent again with the same key
    /// for as long as no answer comes and tries are left. Also says
    /// whether it was sent more than once.
    pub(crate) async fn call_keyed<A: DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
        sent: Sent,
    ) -> (Result<A, Error>, bool) {
        self.request(Method::POST, path, Some(&body), Some(&idempotency_key()), sent).await
    }

    /// One request, to the server the client talks to now, and to the new
    /// writer when that server is no longer it and `sent` allows. Also
    /// says whether the request was sent more than once to one server.
    async fn request<A: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
        sent: Sent,
    ) -> (Result<A, Error>, bool) {
        let path = match sent.server || self.inner.database.is_empty() {
            true => path.to_string(),
            false => format!("{}{}", self.inner.database, &path["/v1".len()..]),
        };
        let place = self.place();
        let mut answer = self.exchange(&place, &method, &path, body, key).await;
        if !self.inner.follow {
            return answer;
        }
        // Another server may know of a new writer. A request that writes
        // nothing goes there now, and so does a write with a key. Any
        // other goes to the caller.
        if matches!(answer.0, Err(Error::Unreachable { .. }))
            && self.find_writer_from(&place, false).await
            && (sent.again || key.is_some())
        {
            answer = self.exchange(&self.place(), &method, &path, body, key).await;
            // Sent more than once: a commit the new writer does not know
            // of was not made, as after any commit sent again.
            answer.1 = true;
        }
        // Refused before anything was done, by a server that was the
        // writer and no longer is.
        if matches!(&answer.0, Err(error) if error.code() == "lease_lapsed")
            && sent.moves
            && self.find_writer_from(&place, true).await
        {
            answer = self.exchange(&self.place(), &method, &path, body, key).await;
        }
        answer
    }

    /// Move from `place` to the writer, if a server names another. Whether
    /// the client is now somewhere else than `place`.
    async fn find_writer_from(&self, place: &str, ask_it: bool) -> bool {
        if *self.place() != *place {
            return true; // Another task has moved the client already.
        }
        let others = self.inner.servers.iter().map(String::as_str).filter(|server| *server != place);
        for server in ask_it.then_some(place).into_iter().chain(others) {
            let Some(address) = self.writer_named_by(server).await else { continue };
            if address == place {
                continue;
            }
            let mut now = self.inner.place.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Left alone if another task moved the client meanwhile.
            if **now == *place {
                *now = address.into();
            }
            return true;
        }
        false
    }

    /// The address `server` gives for the writer, or none if it cannot be
    /// asked or names none.
    async fn writer_named_by(&self, server: &str) -> Option<String> {
        let path = match self.inner.database.is_empty() {
            true => "/v1/writer".to_string(),
            false => format!("{}/writer", self.inner.database),
        };
        let answer: Value = self.send(server, Method::GET, &path, None, None).await.ok()?;
        let address = answer.get("address")?.as_str()?.trim_end_matches('/');
        let parsed = reqwest::Url::parse(address).ok()?;
        (matches!(parsed.scheme(), "http" | "https") && parsed.has_host()).then(|| address.to_string())
    }

    /// One request to the server at `place`. With a key it is sent again
    /// for as long as no answer comes and tries are left; says whether it
    /// was.
    async fn exchange<A: DeserializeOwned>(
        &self,
        place: &str,
        method: &Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> (Result<A, Error>, bool) {
        let retries = if key.is_some() { self.inner.retries } else { 0 };
        let mut resent = 0;
        loop {
            match self.send(place, method.clone(), path, body, key).await {
                Err(Error::Unreachable { .. }) if resent < retries => {
                    // 50 ms, then 200 ms, and no longer than 3.2 seconds.
                    tokio::time::sleep(Duration::from_millis(50 << (2 * resent.min(3)))).await;
                    resent += 1;
                }
                answer => return (answer, resent > 0),
            }
        }
    }

    async fn send<A: DeserializeOwned>(
        &self,
        place: &str,
        method: Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> Result<A, Error> {
        let url = format!("{place}{path}");
        let encoded = body.map(serde_json::to_vec).transpose().map_err(Error::Encode)?.map(Bytes::from);
        if let Some(plain) = &self.inner.plain {
            let token = self.inner.token.as_deref();
            if let Some(request) = plain.request(&method, &url, token, key, encoded.clone()) {
                let (status, content) = plain.send(place, request).await?;
                // A redirect is followed by the client that knows how, which
                // sends the request again from the start.
                if !status.is_redirection() {
                    return answer(status, &content);
                }
            }
        }
        let mut request = self.inner.http.request(method, url);
        if let Some(token) = &self.inner.token {
            request = request.bearer_auth(token);
        }
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(encoded) = encoded {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json").body(encoded);
        }
        let response = request.send().await.map_err(|error| unreachable(place, error))?;
        let status = response.status();
        let content = response.bytes().await.map_err(|error| unreachable(place, error))?;
        answer(status, &content)
    }
}

/// What an answer says: the server's failure, or what was asked for.
fn answer<A: DeserializeOwned>(status: reqwest::StatusCode, content: &[u8]) -> Result<A, Error> {
    if !status.is_success() {
        return Err(failure(status, content));
    }
    // An answer with nothing in it says only that the request was done.
    let content: &[u8] = if content.is_empty() { b"null" } else { content };
    serde_json::from_slice(content).map_err(Error::Decode)
}

fn unreachable(place: &str, error: reqwest::Error) -> Error {
    // reqwest's own words stop at "error sending request"; the cause is in
    // the errors beneath it.
    let error = error.without_url();
    let mut reason = error.to_string();
    let mut cause = std::error::Error::source(&error);
    while let Some(inner) = cause {
        reason.push_str(": ");
        reason.push_str(&inner.to_string());
        cause = inner.source();
    }
    Error::Unreachable { url: place.to_string(), reason }
}

/// A name as one piece of a path: every byte but a letter, a digit and
/// `-._~` is written as `%` and its two hex digits.
fn percent_encoded(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// A key no other call has: 128 bits as hex. The bits are the standard
/// library's, which seeds each hasher from the system's random numbers.
fn idempotency_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    let half = || std::collections::hash_map::RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", half(), half())
}

/// The server's failure, unchanged, from an answer that is not a success.
fn failure(status: reqwest::StatusCode, content: &[u8]) -> Error {
    #[derive(Deserialize)]
    struct Envelope {
        error: Described,
    }
    #[derive(Deserialize)]
    struct Described {
        code: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        problem: Option<Value>,
    }
    match serde_json::from_slice::<Envelope>(content) {
        Ok(Envelope { error }) if !error.code.is_empty() => {
            Error::Server { status: status.as_u16(), code: error.code, message: error.message, problem: error.problem.map(Box::new) }
        }
        // Not one of the server's own failures: a proxy, or a request the
        // server could not read.
        _ => {
            let text = String::from_utf8_lossy(content).trim().to_string();
            Error::Server {
                status: status.as_u16(),
                code: if status.is_server_error() { "internal" } else { "invalid_request" }.to_string(),
                message: if text.is_empty() { status.to_string() } else { text },
                problem: None,
            }
        }
    }
}
