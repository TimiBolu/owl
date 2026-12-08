//! Following the writer through a take-over, with real servers.
//!
//! A writer and a standby share a directory that stands for the object
//! store. The writer is stopped, the standby takes the database over, and
//! the client is expected to find it and lose nothing it was told was
//! written.
//!
//! The server binary is taken from `OWL_SERVER_BIN`, or from this
//! repository's target directory. Build it with `cargo build -p owl-server`.

use std::future::Future;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use owl_client::{Builder, Client, Error};
use serde::Deserialize;
use serde_json::{json, Value};

const TOKEN: &str = "test-token";
const SCHEMA: &str = "schema notes { id: String, n: Integer }";
/// How long a writer's lease lasts, in seconds.
const LEASE: &str = "1";

fn binary() -> PathBuf {
    if let Ok(path) = std::env::var("OWL_SERVER_BIN") {
        return PathBuf::from(path);
    }
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
    for profile in ["release", "debug"] {
        let candidate = target.join(profile).join("owl-server");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("no owl-server binary: run `cargo build -p owl-server` or set OWL_SERVER_BIN");
}

/// A writer and a standby of one database kept in a directory that stands
/// for the object store, both real servers. `writer` and `standby` are
/// their addresses, and `stop`, `halt` and `resume` act on the writer's
/// process. Both are stopped, and the database removed, on drop.
struct Pair {
    writer: String,
    standby: String,
    writing: Child,
    standing_by: Child,
    _folder: tempfile::TempDir,
}

impl Drop for Pair {
    fn drop(&mut self) {
        // A kill ends a halted process too.
        for process in [&mut self.writing, &mut self.standing_by] {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

/// Stops the process it still holds on drop: the writer, should it not
/// come up.
struct Stopped(Option<Child>);

impl Drop for Stopped {
    fn drop(&mut self) {
        if let Some(process) = &mut self.0 {
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}

impl Pair {
    async fn start() -> Pair {
        let folder = tempfile::tempdir().expect("a folder for the databases");
        // The standby is started once the writer is up: it stops at once
        // if the database has not been published yet.
        let (writer, writing) = serve(&folder, "a", &[]);
        let mut writing = Stopped(Some(writing));
        ready(&writer, || up(&writer)).await;
        let (standby, standing_by) = serve(&folder, "b", &["--standby", "--refresh-seconds", "1"]);
        let writing = writing.0.take().expect("the writer's process");
        let pair = Pair { writer, standby, writing, standing_by, _folder: folder };
        ready(&pair.standby, || up(&pair.standby)).await;
        pair
    }

    /// A client made for the writer that knows of the standby.
    fn client(&self) -> Builder {
        Client::builder(&self.writer).token(TOKEN).timeout(Duration::from_secs(3)).servers([&self.standby])
    }

    /// The writer is gone, with no word to anyone.
    fn stop(&mut self) {
        let _ = self.writing.kill();
        let _ = self.writing.wait();
    }

    /// The writer stops running, and does not know it.
    fn halt(&self) {
        self.signal("-STOP");
    }

    fn resume(&self) {
        self.signal("-CONT");
    }

    fn signal(&self, signal: &str) {
        let sent = Command::new("kill").arg(signal).arg(self.writing.id().to_string()).status().expect("kill runs");
        assert!(sent.success(), "kill {signal} of the writer failed");
    }

    /// Waits until the standby says it is the writer.
    async fn taken_over(&self) {
        ready(&self.standby, || async {
            let asked = reqwest::Client::new()
                .get(format!("{}/v1/writer", self.standby))
                .bearer_auth(TOKEN)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            let Ok(answer) = asked else { return false };
            if !answer.status().is_success() {
                return false;
            }
            let Ok(content) = answer.bytes().await else { return false };
            let named: Value = serde_json::from_slice(&content).unwrap_or_default();
            named["address"].as_str() == Some(self.standby.as_str())
        })
        .await;
    }
}

/// Starts one server of the pair, with its own files under `name`, and
/// gives its address.
fn serve(folder: &tempfile::TempDir, name: &str, more: &[&str]) -> (String, Child) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("its address").to_string();
    drop(listener);
    let url = format!("http://{address}");
    let process = Command::new(binary())
        .arg("--data")
        .arg(folder.path().join(name).join("db.owl"))
        .arg("--objects-dir")
        .arg(folder.path().join("objects"))
        .args(["--replicate-wal", "--lease-seconds", LEASE, "--advertise", &url])
        .args(["--listen", &address, "--token", TOKEN, "--max-gib", "1"])
        .args(more)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("owl-server starts");
    (url, process)
}

/// Whether the server at `url` answers.
async fn up(url: &str) -> bool {
    let db = Client::builder(url).token(TOKEN).timeout(Duration::from_secs(2)).follow_writer(false).build();
    db.health().await.is_ok()
}

/// Waits until `check` holds, for 30 seconds at most.
async fn ready<F, Fut>(url: &str, check: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !check().await {
        assert!(Instant::now() < deadline, "{url} was not ready in 30 seconds");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Debug, Deserialize)]
struct Note {
    id: String,
    n: i64,
}

fn note(n: i64) -> [Value; 1] {
    [json!({ "id": format!("n{n}"), "n": n })]
}

/// The `n` of every note, in order.
async fn numbers(db: &Client) -> Vec<i64> {
    let notes: Vec<Note> = db.query("notes.sort{n}", ()).await.expect("the notes are read");
    notes.iter().map(|note| note.n).collect()
}

#[tokio::test]
async fn writes_go_on_after_the_writer_dies() {
    let mut pair = Pair::start().await;
    let db = pair.client().build();
    db.script(SCHEMA).await.expect("the schema is accepted");
    let mut written = Vec::new();
    for n in 0..20 {
        written.extend(db.insert("notes", note(n)).await.expect("the writer takes it"));
    }

    pair.stop();
    // Until the standby has taken over there is no writer to find, and
    // the client says so. After it, the same call lands on the new one.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match db.insert("notes", note(20)).await {
            Ok(ids) => break written.extend(ids),
            Err(Error::Unreachable { .. }) => {
                assert!(Instant::now() < deadline, "no writer was found in 30 seconds");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => panic!("the insert was refused: {error}"),
        }
    }
    assert_eq!(db.url(), pair.standby);
    for n in 21..40 {
        written.extend(db.insert("notes", note(n)).await.expect("the new writer takes it"));
    }

    let notes: Vec<Note> = db.query("notes.sort{n}", ()).await.expect("the notes are read");
    assert_eq!(notes.iter().map(|note| note.n).collect::<Vec<_>>(), (0..40).collect::<Vec<_>>());
    let mut ids: Vec<String> = notes.into_iter().map(|note| note.id).collect();
    ids.sort();
    written.sort();
    assert_eq!(ids, written);
}

#[tokio::test]
async fn a_writer_that_was_replaced_while_it_slept_sends_the_client_on() {
    let pair = Pair::start().await;
    let db = pair.client().build();
    db.script(SCHEMA).await.expect("the schema is accepted");
    db.insert("notes", note(0)).await.expect("the writer takes it");

    pair.halt();
    pair.taken_over().await;
    pair.resume();
    // The old writer is running again and is no longer the writer: it
    // refuses, or has gone. Either way the write is not the caller's to
    // send again.
    db.insert("notes", note(1)).await.expect("the write lands on the new writer");
    assert_eq!(db.url(), pair.standby);
    assert_eq!(numbers(&db).await, [0, 1]);
}

#[tokio::test]
async fn a_transaction_is_run_again_on_the_new_writer() {
    let pair = Pair::start().await;
    let db = pair.client().build();
    db.script(SCHEMA).await.expect("the schema is accepted");
    pair.halt();
    pair.taken_over().await;
    pair.resume();

    db.transaction(|tx| async move {
        tx.insert("notes", note(7)).await?;
        Ok::<_, Error>(())
    })
    .await
    .expect("the transaction commits on the new writer");
    assert_eq!(db.url(), pair.standby);
    assert_eq!(numbers(&db).await, [7]);
}

#[tokio::test]
async fn a_client_told_not_to_follow_stays_where_it_is() {
    let mut pair = Pair::start().await;
    let db = pair.client().follow_writer(false).build();
    db.script(SCHEMA).await.expect("the schema is accepted");
    pair.stop();
    pair.taken_over().await;
    db.insert("notes", note(1)).await.expect_err("nobody is at the old address");
    assert_eq!(db.url(), pair.writer);
    // Asked to, the client still finds the writer.
    assert!(db.find_writer().await);
    assert_eq!(db.url(), pair.standby);
    assert_eq!(db.insert("notes", note(1)).await.expect("the new writer takes it").len(), 1);
}
