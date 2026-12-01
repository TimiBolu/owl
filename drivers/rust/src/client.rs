use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{Checked, Error, Transaction};

/// Talks to one owl-server. Clone it freely: the clones share one pool of
/// connections.
#[derive(Clone, Debug)]
pub struct Client {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    base: String,
    token: Option<String>,
    http: reqwest::Client,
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

    /// Use this HTTP client, for its timeouts, proxy or connection pool.
    /// [`Builder::timeout`] then has no effect.
    pub fn http_client(mut self, http: reqwest::Client) -> Self {
        self.http = Some(http);
        self
    }

    pub fn build(self) -> Client {
        let http = self.http.unwrap_or_else(|| {
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(self.timeout)
                .build()
                .expect("an HTTP client with these settings can always be made")
        });
        Client { inner: Arc::new(Inner { base: self.base, token: self.token, http, attempts: self.attempts, retries: self.retries, lsn: AtomicU64::new(0) }) }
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
        }
    }

    /// The address this client was made for.
    pub fn url(&self) -> &str {
        &self.inner.base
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
        self.call(Method::POST, "/v1/check", Some(json!({ "query": text }))).await
    }

    /// The same as [`Client::check`], read into a [`Checked`]: whether the
    /// statement is accepted and, if so, what it takes and gives.
    pub async fn checked(&self, text: &str) -> Result<Checked, Error> {
        self.call(Method::POST, "/v1/check", Some(json!({ "query": text }))).await
    }

    /// What is in the database: collections, fields, relationships,
    /// indexes and functions, and the same as schema text under `text`.
    pub async fn catalogue(&self) -> Result<Value, Error> {
        self.call(Method::GET, "/v1/catalogue", None).await
    }

    /// Take a backup into the server's backup directory. Gives
    /// `{name, bytes, files, committed_lsn}`.
    pub async fn backup(&self) -> Result<Value, Error> {
        self.call(Method::POST, "/v1/backups", Some(json!({}))).await
    }

    /// Open a transaction. Prefer [`Client::transaction`], which commits,
    /// rolls back and retries for you. A transaction left untouched for
    /// longer than the server's idle time is rolled back by the server.
    pub async fn begin(&self) -> Result<Transaction, Error> {
        let opened: Opened = self.call(Method::POST, "/v1/transactions", Some(json!({}))).await?;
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
            None if !options.read_only && !options.reads => self.call_keyed("/v1/query", body).await.0?,
            _ => self.call(Method::POST, "/v1/query", Some(body)).await?,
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
            Some(_) => self.call(Method::POST, "/v1/insert", Some(body)).await?,
            None => self.call_keyed("/v1/insert", body).await.0?,
        };
        self.note_lsn(answer.lsn);
        Ok(answer.ids)
    }

    /// One request, and its answer decoded or its failure as an error.
    pub(crate) async fn call<A: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<A, Error> {
        self.send(method, path, body.as_ref(), None).await
    }

    /// A write the server applies once however often it is sent: it goes
    /// with a key made for this call, and is sent again with the same key
    /// for as long as no answer comes and tries are left. Also says
    /// whether it was sent more than once.
    pub(crate) async fn call_keyed<A: DeserializeOwned>(&self, path: &str, body: Value) -> (Result<A, Error>, bool) {
        let key = idempotency_key();
        let mut resent = 0;
        loop {
            match self.send(Method::POST, path, Some(&body), Some(&key)).await {
                Err(Error::Unreachable { .. }) if resent < self.inner.retries => {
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
        method: Method,
        path: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> Result<A, Error> {
        let mut request = self.inner.http.request(method, format!("{}{path}", self.inner.base));
        if let Some(token) = &self.inner.token {
            request = request.bearer_auth(token);
        }
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            let encoded = serde_json::to_vec(body).map_err(Error::Encode)?;
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json").body(encoded);
        }
        let response = request.send().await.map_err(|error| self.unreachable(error))?;
        let status = response.status();
        let content = response.bytes().await.map_err(|error| self.unreachable(error))?;
        if !status.is_success() {
            return Err(failure(status, &content));
        }
        serde_json::from_slice(&content).map_err(Error::Decode)
    }

    fn unreachable(&self, error: reqwest::Error) -> Error {
        // reqwest's own words stop at "error sending request"; the cause
        // is in the errors beneath it.
        let error = error.without_url();
        let mut reason = error.to_string();
        let mut cause = std::error::Error::source(&error);
        while let Some(inner) = cause {
            reason.push_str(": ");
            reason.push_str(&inner.to_string());
            cause = inner.source();
        }
        Error::Unreachable { url: self.inner.base.clone(), reason }
    }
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
