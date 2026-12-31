//! The binary protocol's ways to send several statements at once.

use owl_db::storage::RustStore;
use owl_db::DocumentStore;
use owl_server::{router, LeaseGate, ObjectOptions, Objects, Options, Role, WriterLease};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const OK: u8 = 0x80;
const REFUSED: u8 = 0x81;
const BATCH_WRITE: u8 = 0x06;
const TRANSACTION: u8 = 0x07;

struct Served {
    address: SocketAddr,
    store: Arc<RustStore>,
    _directory: TempDir,
}

fn served(options: Options) -> Served {
    let directory = TempDir::new().unwrap();
    let store = Arc::new(RustStore::new(directory.path().join("db.owl"), 16 << 20).unwrap());
    serve(directory, store, options)
}

fn serve(directory: TempDir, store: Arc<RustStore>, options: Options) -> Served {
    let schema = owl_db::parser::parse_oql_file(
        "schema accounts { id: String, name: String unique, balance: Integer }",
    )
    .unwrap();
    let executor = owl_db::QueryExecutor::new_with_real_clock(store.clone());
    let report = owl_db::execute_oql_file_quietly(&schema, &executor).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let (_, janitor) = router(store.clone(), options);
    let address = janitor.spawn_binary_listener("127.0.0.1:0".parse().unwrap()).unwrap();
    Served { address, store, _directory: directory }
}

enum Param<'a> {
    Text(&'a str),
    Whole(i64),
}
use Param::{Text, Whole};

struct Client(TcpStream);

impl Client {
    fn new(served: &Served) -> Self {
        Self(TcpStream::connect(served.address).unwrap())
    }

    fn ask(&mut self, op: u8, body: &[u8]) -> (u8, Vec<u8>) {
        let mut frame = (1 + body.len() as u32).to_le_bytes().to_vec();
        frame.push(op);
        frame.extend_from_slice(body);
        self.0.write_all(&frame).unwrap();
        let mut length = [0; 4];
        self.0.read_exact(&mut length).unwrap();
        let mut answer = vec![0; u32::from_le_bytes(length) as usize];
        self.0.read_exact(&mut answer).unwrap();
        (answer[0], answer.split_off(1))
    }

    fn prepare(&mut self, oql: &str) -> u32 {
        let (op, answer) = self.ask(0x02, oql.as_bytes());
        assert_eq!(op, 0x82, "{}", String::from_utf8_lossy(&answer));
        u32::from_le_bytes(answer.try_into().unwrap())
    }

    /// Send statements as one message, and give the answer's kind and text.
    fn send(&mut self, op: u8, statements: &[(u32, &[Param])]) -> (u8, String) {
        let (op, answer) = self.ask(op, &batch(statements));
        (op, String::from_utf8(answer).unwrap())
    }

    fn insert(&mut self) -> u32 {
        self.prepare("accounts.insert { id: $p1, name: $p1, balance: $p2 }")
    }

    fn add(&mut self) -> u32 {
        self.prepare("accounts.where { .id == $p1 }.update { balance: .balance + $p2 }")
    }
}

fn batch(statements: &[(u32, &[Param])]) -> Vec<u8> {
    let mut body = (statements.len() as u16).to_le_bytes().to_vec();
    for (statement, params) in statements {
        body.extend_from_slice(&statement.to_le_bytes());
        body.extend_from_slice(&(params.len() as u16).to_le_bytes());
        for param in *params {
            match param {
                Whole(number) => {
                    body.push(1);
                    body.extend_from_slice(&number.to_le_bytes());
                }
                Text(text) => {
                    body.push(4);
                    body.extend_from_slice(&(text.len() as u32).to_le_bytes());
                    body.extend_from_slice(text.as_bytes());
                }
            }
        }
    }
    body
}

/// Each account's balance, by id. One that is not there is left out.
fn balances(served: &Served, ids: &[&str]) -> Vec<(String, i64)> {
    let balance = |id: &&str| {
        let row = served.store.get_document("accounts", &id.to_string()).unwrap()?;
        match row.fields.get("balance") {
            Some(owl_db::Value::Integer(balance)) => Some((id.to_string(), *balance)),
            other => panic!("{other:?}"),
        }
    };
    ids.iter().filter_map(balance).collect()
}

fn are(expected: &[(&str, i64)]) -> Vec<(String, i64)> {
    expected.iter().map(|(id, balance)| (id.to_string(), *balance)).collect()
}

#[test]
fn a_transaction_is_one_commit_and_each_statement_sees_the_last() {
    let served = served(Options::default());
    let mut client = Client::new(&served);
    let (insert, add) = (client.insert(), client.add());
    let before = served.store.committed_lsn();
    let answer = client.send(
        TRANSACTION,
        &[
            (insert, &[Text("a"), Whole(10)]),
            (insert, &[Text("b"), Whole(0)]),
            (add, &[Text("a"), Whole(-4)]),
            (add, &[Text("b"), Whole(4)]),
            (add, &[Text("b"), Whole(1)]),
        ],
    );
    assert_eq!(answer, (OK, String::new()));
    assert_eq!(served.store.committed_lsn(), before + 1);
    assert_eq!(balances(&served, &["a", "b"]), are(&[("a", 6), ("b", 5)]));

    // With nothing in it there is nothing to commit.
    assert_eq!(client.send(TRANSACTION, &[]).0, OK);
    assert_eq!(served.store.committed_lsn(), before + 1);
}

#[test]
fn a_transaction_that_fails_leaves_nothing_and_the_connection_open() {
    let served = served(Options::default());
    let mut client = Client::new(&served);
    let insert = client.insert();
    assert_eq!(client.send(TRANSACTION, &[(insert, &[Text("a"), Whole(1)])]).0, OK);

    // The second row's id is taken.
    let twice: [(u32, &[Param]); 2] = [(insert, &[Text("b"), Whole(1)]), (insert, &[Text("a"), Whole(1)])];
    let (op, message) = client.send(TRANSACTION, &twice);
    assert_eq!(op, REFUSED);
    assert!(message.starts_with("statement 2 of 2: "), "{message}");
    assert_eq!(balances(&served, &["a", "b"]), are(&[("a", 1)]));

    // A batch of writes keeps those before the one that fails, as it did.
    let (op, message) = client.send(BATCH_WRITE, &twice);
    assert_eq!(op, REFUSED);
    assert!(!message.starts_with("statement"), "{message}");
    assert_eq!(balances(&served, &["a", "b"]), are(&[("a", 1), ("b", 1)]));

    // Statements that cannot be read run none of those before them.
    let good: (u32, &[Param]) = (insert, &[Text("c"), Whole(1)]);
    let (op, message) = client.send(TRANSACTION, &[good, (99, &[])]);
    assert_eq!((op, message.as_str()), (REFUSED, "unknown stmt_id in batch"));
    assert_eq!(client.send(TRANSACTION, &[good, (insert, &[Text("d")])]).0, REFUSED);
    let whole = batch(&[good, good]);
    for length in 0..whole.len() {
        assert_eq!(client.ask(TRANSACTION, &whole[..length]).0, REFUSED, "{length} bytes");
    }
    assert_eq!(balances(&served, &["c", "d"]), []);
    assert_eq!(client.send(TRANSACTION, &[good]).0, OK);
}

#[test]
fn transactions_in_each_others_way_all_get_through() {
    let served = served(Options::default());
    let mut client = Client::new(&served);
    let insert = client.insert();
    let rows: [(u32, &[Param]); 2] = [(insert, &[Text("a"), Whole(1000)]), (insert, &[Text("b"), Whole(0)])];
    assert_eq!(client.send(TRANSACTION, &rows).0, OK);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                let mut client = Client::new(&served);
                let add = client.add();
                for _ in 0..25 {
                    let moved: [(u32, &[Param]); 2] = [(add, &[Text("a"), Whole(-1)]), (add, &[Text("b"), Whole(1)])];
                    assert_eq!(client.send(TRANSACTION, &moved), (OK, String::new()));
                }
            });
        }
    });
    assert_eq!(balances(&served, &["a", "b"]), are(&[("a", 800), ("b", 200)]));
}

#[test]
fn a_transaction_needs_the_token() {
    let served = served(Options { token: Some("secret".into()), ..Options::default() });
    let mut client = Client::new(&served);
    assert_eq!(client.send(TRANSACTION, &[]), (REFUSED, "authentication required".into()));
    assert_eq!(client.ask(0x01, b"secret").0, OK);
    assert_eq!(client.send(TRANSACTION, &[]).0, OK);
}

#[test]
fn a_batch_of_reads_answers_each() {
    let served = served(Options::default());
    let mut client = Client::new(&served);
    let insert = client.insert();
    let rows: [(u32, &[Param]); 2] = [(insert, &[Text("a"), Whole(1)]), (insert, &[Text("b"), Whole(2)])];
    assert_eq!(client.send(TRANSACTION, &rows).0, OK);
    let read = client.prepare("accounts.where { .id == $p1 }.select { .balance }");
    let (op, answer) = client.ask(0x04, &batch(&[(read, &[Text("b")]), (read, &[Text("none")])]));
    assert_eq!((op, &answer[..2]), (0x84, &2u16.to_le_bytes()[..]));
    let first = u32::from_le_bytes(answer[2..6].try_into().unwrap()) as usize;
    assert!(String::from_utf8_lossy(&answer[6..6 + first]).contains('2'));
    assert_eq!(&answer[6 + first + 4..], b"[]");
}

/// Past its lease another server may be the writer, so nothing is written
/// here that it would never have, and nothing is answered.
#[test]
fn a_writer_whose_lease_has_run_out_writes_and_answers_nothing() {
    let (directory, bucket) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let objects = ObjectOptions {
        objects: Objects::Directory(bucket.path().to_path_buf()),
        role: Role::Writer,
        cache_bytes: 8 << 20,
    };
    let (store, filesystem) =
        owl_server::open_writer(&directory.path().join("db.owl"), 64 << 20, &objects, false).unwrap();
    let gate = LeaseGate::default();
    let lease = Duration::from_secs(2);
    let held = WriterLease::new(filesystem, "http://one:7878", lease, gate.clone());
    let served = serve(directory, store, Options { lease: gate.clone(), ..Options::default() });
    let mut client = Client::new(&served);
    let (insert, read) = (client.insert(), client.prepare("accounts.select { .id }"));
    held.renew().unwrap();
    let a: (u32, &[Param]) = (insert, &[Text("a"), Whole(1)]);
    assert_eq!(client.send(TRANSACTION, &[a]).0, OK);

    std::thread::sleep(lease + Duration::from_millis(100));
    assert!(gate.refusal().is_some());
    let written = served.store.committed_lsn();
    // A single statement is a batch of one without its count.
    let one = |id, params: &[Param]| batch(&[(id, params)]).split_off(2);
    let asked = [
        ("read", 0x03, one(read, &[])),
        ("batch of reads", 0x04, batch(&[(read, &[])])),
        ("write", 0x05, one(insert, &[Text("b"), Whole(1)])),
        ("batch of writes", BATCH_WRITE, batch(&[(insert, &[Text("c"), Whole(1)])])),
        ("transaction", TRANSACTION, batch(&[(insert, &[Text("d"), Whole(1)])])),
    ];
    let wrong: Vec<String> = asked
        .iter()
        .filter_map(|(what, op, body)| {
            let before = served.store.committed_lsn();
            let (answer, message) = client.ask(*op, body);
            let refused = answer == REFUSED && String::from_utf8_lossy(&message).contains("lease");
            let wrote = served.store.committed_lsn() != before;
            (!refused || wrote).then(|| format!("{what}: refused {refused}, wrote {wrote}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(served.store.committed_lsn(), written);

    // Renewed, it goes on, on the same connection.
    held.renew().unwrap();
    assert_eq!(client.ask(0x05, &one(insert, &[Text("b"), Whole(1)])).0, 0x83);
    assert_eq!(balances(&served, &["a", "b", "c", "d"]), are(&[("a", 1), ("b", 1)]));
}
