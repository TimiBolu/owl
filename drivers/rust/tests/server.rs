//! The driver against a real owl-server, started on a free port over an
//! empty database for each test.
//!
//! The server binary is taken from `OWL_SERVER_BIN`, or from this
//! repository's target directory. Build it with `cargo build -p owl-server`.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use owl_client::{Client, Error, QueryOptions, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const TOKEN: &str = "test-token";

/// A running server. It is stopped, and its database removed, on drop.
struct Server {
    process: Child,
    address: String,
    _folder: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server {
    fn client(&self) -> Client {
        Client::builder(&self.address).token(TOKEN).build()
    }
}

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

async fn start() -> (Server, Client) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("its address").port();
    drop(listener);
    let folder = tempfile::tempdir().expect("a folder for the database");
    let process = Command::new(binary())
        .arg("--data")
        .arg(folder.path().join("db.owl"))
        .arg("--backup-dir")
        .arg(folder.path().join("backups"))
        .args(["--listen", &format!("127.0.0.1:{port}"), "--token", TOKEN])
        .args(["--max-gib", "1", "--transaction-idle-seconds", "1"])
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("owl-server starts");
    let server = Server { process, address: format!("http://127.0.0.1:{port}"), _folder: folder };
    let client = server.client();
    let deadline = Instant::now() + Duration::from_secs(15);
    while client.health().await.is_err() {
        assert!(Instant::now() < deadline, "owl-server did not come up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (server, client)
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Item {
    sku: String,
    qty: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Order {
    id: String,
    customer: String,
    total: f64,
    stock: i64,
    placed: String,
    items: Vec<Item>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

fn order(id: &str, customer: &str, total: f64, placed: &str, items: Vec<Item>, note: Option<&str>) -> Order {
    Order {
        id: id.into(),
        customer: customer.into(),
        total,
        stock: 10,
        placed: placed.into(),
        items,
        note: note.map(str::to_string),
    }
}

/// A server holding two customers and two orders.
async fn shop() -> (Server, Client) {
    let (server, db) = start().await;
    let report = db
        .script(
            "schema customers { id: String, name: String, email: String unique }
             schema orders {
               id: String,
               customer: Ref(customers),
               total: Float,
               stock: Integer = 0,
               placed: DateTime,
               items: List({ sku: String, qty: Integer }),
               note: Optional(String)
             }",
        )
        .await
        .expect("the schema is accepted");
    assert_eq!(report.schemas, 2);
    let ids = db
        .insert(
            "customers",
            json!([
                { "id": "c1", "name": "Ada", "email": "ada@x.org" },
                { "id": "c2", "name": "Bo", "email": "bo@x.org" },
            ]),
        )
        .await
        .expect("customers go in");
    assert_eq!(ids, ["c1", "c2"]);
    let orders = [
        order("o1", "c1", 12.5, "2026-01-05T10:00:00Z", vec![Item { sku: "a".into(), qty: 2 }], None),
        order("o2", "c2", 40.0, "2026-02-01T00:00:00Z", vec![], Some("gift")),
    ];
    assert_eq!(db.insert("orders", &orders).await.expect("orders go in"), ["o1", "o2"]);
    (server, db)
}

async fn count(db: &Client, collection: &str) -> i64 {
    let rows: Vec<Row> = db.query(&format!("{collection}.count()"), ()).await.expect("a count");
    rows[0]["count"].as_i64().expect("a whole number")
}

#[tokio::test]
async fn rows_come_typed_or_as_sent() {
    let (_server, db) = shop().await;

    let orders: Vec<Order> =
        db.query("orders.where { .total >= $least }.sort { .id.asc }", json!({ "least": 10 })).await.unwrap();
    assert_eq!(orders.len(), 2);
    assert_eq!(orders[0].customer, "c1");
    assert_eq!(orders[0].items, [Item { sku: "a".into(), qty: 2 }]);
    assert!(orders[0].placed.starts_with("2026-01-05T10:00:00"));
    assert_eq!(orders[1].note.as_deref(), Some("gift"));
    assert_eq!(orders[0].note, None);

    // Parameters from a struct, and rows as the server sent them.
    #[derive(Serialize)]
    struct Least {
        least: f64,
    }
    let rows: Vec<Row> = db
        .query(
            "orders.where { .total >= $least }.sort { .id.asc }.select { who: .customer.name, total, id, stock, lines: .items.count() }",
            Least { least: 10.0 },
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["who"], "Ada");
    assert_eq!(rows[0]["stock"], 10);
    assert_eq!(rows[0]["total"], 12.5);
    assert_eq!(rows[1]["lines"], 0);

    // The fields are in the order the statement asked for them, in a Row
    // and in a Value alike, and when written out again.
    let names: Vec<&str> = rows[0].keys().map(String::as_str).collect();
    assert_eq!(names, ["who", "total", "id", "stock", "lines"]);
    let values: Vec<Value> = db.query("orders.where { .id == \"o2\" }.select { total, note, id }", ()).await.unwrap();
    assert_eq!(serde_json::to_string(&values[0]).unwrap(), r#"{"total":40.0,"note":"gift","id":"o2"}"#);

    let matched: Vec<Row> =
        db.query("customers.where { matches(.email, $pattern) }.select { id }", json!({ "pattern": "^bo@" })).await.unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0]["id"], "c2");
}

#[tokio::test]
async fn parameters_are_never_query_text() {
    let (_server, db) = shop().await;
    let hostile = r#"x" } .delete //"#;
    let rows: Vec<Row> = db.query("customers.where { .name == $name }.count()", json!({ "name": hostile })).await.unwrap();
    assert_eq!(rows[0]["count"], 0);
    db.query::<Row>("customers.where { .id == $id }.update { name: $name }", json!({ "id": "c1", "name": hostile }))
        .await
        .unwrap();
    let rows: Vec<Row> = db.query("customers.sort { .id.asc }.select { name }", ()).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], hostile);

    // Parameters that are not names and values are refused before sending.
    let error = db.query::<Row>("customers.count()", json!([1, 2])).await.unwrap_err();
    assert!(matches!(error, Error::Encode(_)), "{error:?}");
}

#[tokio::test]
async fn failures_carry_the_servers_words() {
    let (server, db) = shop().await;

    let parse = db.query::<Row>("orders.where {", ()).await.unwrap_err();
    assert_eq!((parse.status(), parse.code()), (Some(400), "parse_error"));

    let unknown = db.query::<Row>("orders.select { nope }", ()).await.unwrap_err();
    assert_eq!((unknown.status(), unknown.code()), (Some(422), "rejected"));
    assert!(unknown.problem().is_some(), "a statement's failure comes as data too: {unknown:?}");
    let Error::Server { message, .. } = &unknown else { panic!("{unknown:?}") };
    assert!(!message.is_empty());
    assert!(unknown.to_string().contains(message.as_str()));

    let missing = db.query::<Row>("orders.where { .id == $id }", ()).await.unwrap_err();
    assert_eq!((missing.status(), missing.code()), (Some(400), "invalid_request"));

    let duplicate =
        db.insert("customers", json!([{ "id": "c1", "name": "Dup", "email": "d@x.org" }])).await.unwrap_err();
    assert_eq!(duplicate.code(), "rejected");

    let dangling = db
        .insert("orders", json!([{ "id": "o9", "customer": "nobody", "total": 1.0, "placed": "2026-01-01", "items": [] }]))
        .await
        .unwrap_err();
    assert_eq!(dangling.code(), "rejected");

    let wrong = Client::builder(&server.address).token("wrong").build();
    let refused = wrong.script("schema x { id: String }").await.unwrap_err();
    assert_eq!((refused.status(), refused.code()), (Some(401), "unauthorized"));
    // Health needs no token.
    assert_eq!(Client::new(&server.address).health().await.unwrap()["status"], "ok");

    for error in [&parse, &unknown, &missing, &duplicate, &dangling, &refused] {
        assert!(!error.is_conflict() && !error.is_unreachable(), "{error:?}");
    }

    // A batch with one bad document inserts none of it.
    let clash = db
        .insert(
            "customers",
            json!([
                { "id": "c7", "name": "Fine", "email": "f@x.org" },
                { "id": "c8", "name": "Clash", "email": "ada@x.org" },
            ]),
        )
        .await;
    assert!(clash.is_err(), "a repeated unique email was accepted");
    assert_eq!(count(&db, "customers").await, 2);
}

#[tokio::test]
async fn a_server_that_is_not_there_is_its_own_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = Client::new(&address).health().await.unwrap_err();
    assert!(error.is_unreachable(), "{error:?}");
    assert_eq!(error.code(), "owl_unreachable");
    assert_eq!(error.status(), None);
    assert!(error.to_string().contains(&address), "{error}");
}

#[tokio::test]
async fn limits_on_a_query() {
    let (_server, db) = shop().await;
    let reading = QueryOptions::new().read_only(true);
    let refused = db.query_with::<Row>("orders.delete()", (), reading).await.unwrap_err();
    assert_eq!((refused.status(), refused.code()), (Some(403), "read_only"));
    assert_eq!(count(&db, "orders").await, 2);

    let rows: Vec<Row> = db.query_with("orders.select { id }", (), reading.max_ms(2000).max_rows(100)).await.unwrap();
    assert_eq!(rows.len(), 2);

    let over = db
        .query_with::<Row>("orders { a in orders  b in customers  select { id } }", (), QueryOptions::new().max_rows(1))
        .await
        .unwrap_err();
    assert_eq!((over.status(), over.code()), (Some(422), "over_budget"));
}

#[tokio::test]
async fn check_catalogue_and_backup() {
    let (_server, db) = shop().await;

    let good = db.check("orders.where { .total > $least }.count()").await.unwrap();
    assert_eq!(good["ok"], true);
    assert_eq!(good["collection"], "orders");
    assert_eq!(good["writes"], false);

    let bad = db.check("orders.where { .totl > 1 }").await.unwrap();
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["problem"]["suggestion"], "total");

    let catalogue = db.catalogue().await.unwrap();
    assert!(catalogue["text"].as_str().unwrap().contains("schema orders"));

    let backup = db.backup().await.unwrap();
    assert!(backup["name"].as_str().unwrap().starts_with("backup-"), "{backup}");
}

#[derive(Debug, PartialEq)]
enum Mine {
    ChangedMyMind,
    Owl(String),
}

impl From<Error> for Mine {
    fn from(error: Error) -> Self {
        Mine::Owl(error.code().to_string())
    }
}

#[tokio::test]
async fn a_transaction_commits_or_leaves_nothing() {
    let (_server, db) = shop().await;

    let outside = &db;
    let seen = db
        .transaction(|tx| async move {
            tx.insert("customers", json!([{ "id": "c3", "name": "Cy", "email": "cy@x.org" }])).await?;
            let inside: Vec<Row> = tx.query("customers.count()", ()).await?;
            tx.query::<Row>("orders.where { .id == \"o1\" }.update { total: 99.0 }", ()).await?;
            Ok::<_, Error>((inside[0]["count"].as_i64(), count(outside, "customers").await))
        })
        .await
        .unwrap();
    assert_eq!(seen, (Some(3), 2), "inside sees its own writes and outside does not");
    assert_eq!(count(&db, "customers").await, 3);

    // The work's own error rolls back and comes out as it is.
    let failed: Result<(), Mine> = db
        .transaction(|tx| async move {
            tx.query::<Row>("customers.where { .id == \"c3\" }.delete", ()).await?;
            Err(Mine::ChangedMyMind)
        })
        .await;
    assert_eq!(failed, Err(Mine::ChangedMyMind));
    assert_eq!(count(&db, "customers").await, 3);

    // A failure of Owl's inside the work is turned into the caller's type.
    let failed: Result<(), Mine> = db
        .transaction(|tx| async move {
            tx.query::<Row>("customers.where { .id == \"c3\" }.delete", ()).await?;
            tx.query::<Row>("customers.select { nope }", ()).await?;
            Ok(())
        })
        .await;
    assert_eq!(failed, Err(Mine::Owl("rejected".into())));
    assert_eq!(count(&db, "customers").await, 3);

    // By hand: a committed transaction is over, and a rollback after it
    // does nothing.
    let tx = db.begin().await.unwrap();
    tx.query::<Row>("customers.where { .id == \"c3\" }.update { name: \"Cyd\" }", ()).await.unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(tx.commit().await, Err(Error::TransactionOver)));
    tx.rollback().await.unwrap();
    let rows: Vec<Row> = db.query("customers.where { .id == \"c3\" }.select { name }", ()).await.unwrap();
    assert_eq!(rows[0]["name"], "Cyd");
}

#[tokio::test]
async fn a_conflict_is_reported_and_the_work_run_again() {
    let (server, db) = shop().await;
    let first = db.begin().await.unwrap();
    let second = db.begin().await.unwrap();
    for tx in [&first, &second] {
        tx.query::<Row>("orders.where { .id == \"o1\" }.update { total: .total + 1 }", ()).await.unwrap();
    }
    first.commit().await.unwrap();
    let lost = second.commit().await.unwrap_err();
    assert!(lost.is_conflict(), "{lost:?}");
    assert_eq!((lost.status(), lost.code()), (Some(409), "conflict"));

    // The work is run again when it loses.
    let runs = AtomicUsize::new(0);
    let (runs_ref, outside) = (&runs, &db);
    db.transaction(|tx| async move {
        let run = runs_ref.fetch_add(1, Ordering::SeqCst) + 1;
        let seen: Vec<Order> = tx.query("orders.where { .id == \"o2\" }", ()).await?;
        if run == 1 {
            // Someone else gets in first.
            outside.query::<Row>("orders.where { .id == \"o2\" }.update { total: 500.0 }", ()).await?;
        }
        tx.query::<Row>("orders.where { .id == \"o2\" }.update { total: $total }", json!({ "total": seen[0].total + 1.0 }))
            .await?;
        Ok::<_, Error>(())
    })
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let rows: Vec<Row> = db.query("orders.where { .id == \"o2\" }.select { total }", ()).await.unwrap();
    assert_eq!(rows[0]["total"], 501.0);

    // When every attempt loses, the conflict comes back to the caller:
    // after three attempts by default, or as many as were asked for.
    for (client, expected) in [(db.clone(), 3), (Client::builder(&server.address).token(TOKEN).transaction_attempts(1).build(), 1)] {
        let runs = AtomicUsize::new(0);
        let (runs_ref, outside) = (&runs, &db);
        let error = client
            .transaction(|tx| async move {
                runs_ref.fetch_add(1, Ordering::SeqCst);
                outside.query::<Row>("orders.where { .id == \"o2\" }.update { total: 1.0 }", ()).await?;
                tx.query::<Row>("orders.where { .id == \"o2\" }.update { total: 2.0 }", ()).await?;
                Ok::<_, Error>(())
            })
            .await
            .unwrap_err();
        assert!(error.is_conflict(), "{error:?}");
        assert_eq!(runs.load(Ordering::SeqCst), expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_lose_nothing() {
    let (server, db) = shop().await;
    const WORKERS: usize = 12;
    const EACH: usize = 10;
    let patient = Client::builder(&server.address).token(TOKEN).transaction_attempts(1000).build();
    let taken = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..WORKERS {
        let (db, patient, taken) = (db.clone(), patient.clone(), taken.clone());
        tasks.push(tokio::spawn(async move {
            for _ in 0..EACH {
                // One statement: take one from stock if any is left.
                let rows: Vec<Row> =
                    db.query("orders.where { .id == \"o1\" && .stock > 0 }.update { stock: .stock - 1 }", ()).await?;
                taken.fetch_add(rows.len(), Ordering::SeqCst);
                // A transfer: read two rows, write two rows.
                patient
                    .transaction(|tx| async move {
                        let both: Vec<Order> = tx.query("orders.sort { .id.asc }", ()).await?;
                        tx.query::<Row>("orders.where { .id == \"o1\" }.update { total: $t }", json!({ "t": both[0].total - 1.0 }))
                            .await?;
                        tx.query::<Row>("orders.where { .id == \"o2\" }.update { total: $t }", json!({ "t": both[1].total + 1.0 }))
                            .await?;
                        Ok::<_, Error>(())
                    })
                    .await?;
            }
            Ok::<_, Error>(())
        }));
    }
    for task in tasks {
        task.await.expect("the task finishes").expect("no call fails");
    }
    let orders: Vec<Order> = db.query("orders.sort { .id.asc }", ()).await.unwrap();
    let moved = (WORKERS * EACH) as f64;
    assert_eq!(taken.load(Ordering::SeqCst), 10);
    assert_eq!(orders[0].stock, 0);
    assert_eq!(orders[0].total, 12.5 - moved);
    assert_eq!(orders[1].total, 40.0 + moved);
}

#[tokio::test]
async fn an_abandoned_transaction_is_rolled_back_by_the_server() {
    let (_server, db) = shop().await;
    let tx = db.begin().await.unwrap();
    tx.query::<Row>("orders.where { .id == \"o1\" }.delete", ()).await.unwrap();
    // The server was started with a one second idle limit.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let error = tx.commit().await.unwrap_err();
    assert_eq!((error.status(), error.code()), (Some(404), "no_such_transaction"));
    assert_eq!(count(&db, "orders").await, 2);
}
