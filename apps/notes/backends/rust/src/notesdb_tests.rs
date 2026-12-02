//! The generated queries against a real owl-server, started on a free port
//! over an empty database that holds `apps/notes/schema.oql`.
//!
//! The server binary is taken from `OWL_SERVER_BIN`, or from this
//! repository's target directory. Without one the tests pass having
//! checked nothing, and say so.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use owl_client::{owlgen, Client, Error};

use crate::notesdb::*;

/// A running server. It is stopped, and its database removed, on drop.
struct Server {
    process: Child,
    folder: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn app(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(file)
}

fn schema() -> String {
    std::fs::read_to_string(app("schema.oql")).expect("the schema is there")
}

/// A real Owl server on a new database that holds `schema`, or nothing
/// when there is no server binary.
async fn start(schema: &str) -> Option<(Server, Client)> {
    static STARTED: AtomicUsize = AtomicUsize::new(0);
    let binary = match std::env::var("OWL_SERVER_BIN") {
        Ok(path) => PathBuf::from(path),
        Err(_) => app("../../target/debug/owl-server"),
    };
    if !binary.is_file() {
        eprintln!("skipped: no owl-server binary; run `cargo build -p owl-server` or set OWL_SERVER_BIN");
        return None;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("its address").to_string();
    drop(listener);
    let folder = std::env::temp_dir()
        .join(format!("notesdb-test-{}-{}", std::process::id(), STARTED.fetch_add(1, Ordering::SeqCst)));
    std::fs::create_dir_all(&folder).expect("a folder for the database");
    // The token is given here, so that one in the environment is not used.
    const TOKEN: &str = "notesdb-test-token";
    let process = Command::new(binary)
        .arg("--data")
        .arg(folder.join("db.owl"))
        .args(["--listen", &address, "--token", TOKEN, "--max-gib", "1"])
        .stdout(Stdio::null())
        .spawn()
        .expect("owl-server starts");
    let server = Server { process, folder };
    let db = Client::builder(format!("http://{address}")).token(TOKEN).build();
    let deadline = Instant::now() + Duration::from_secs(15);
    while db.health().await.is_err() {
        assert!(Instant::now() < deadline, "owl-server did not come up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    db.script(schema).await.expect("the schema is accepted");
    Some((server, db))
}

#[tokio::test]
async fn the_queries_as_typed_functions() {
    let Some((_server, db)) = start(&schema()).await else { return };

    // The file was made for this schema.
    verify(&db).await.expect("the queries fit the schema");

    // Writes, with what each takes spelt out by the compiler.
    let ada = UserUpsertParams { id: "ada".into(), name: "Ada Obi".into(), email: "ada@notes.test".into() };
    let ada = user_upsert(&db, &ada).await.unwrap();
    assert!(ada.name == "Ada Obi" && ada.joined.starts_with("20"), "{ada:?}");
    let work = NotebookInsertParams { id: "work".into(), name: "Work".into(), owner: "ada".into(), parent: None };
    assert_eq!(notebook_insert(&db, &work).await.unwrap().parent, None);
    let owl = NotebookInsertParams { id: "owl".into(), name: "Owl".into(), parent: Some("work".into()), ..work.clone() };
    assert_eq!(notebook_insert(&db, &owl).await.unwrap().parent.as_deref(), Some("work"));
    let note = NoteInsertParams {
        id: "n1".into(),
        notebook: "owl".into(),
        author: "ada".into(),
        title: "Vector index design".into(),
        body: "Lists around centres.".into(),
        tags: vec!["database".into(), "vectors".into()],
        words: 3,
        checklist: vec![NoteInsertParamsChecklist { text: "measure recall".into(), done: true }],
        embedding: None,
    };
    assert_eq!(note_insert(&db, &note).await.unwrap().id, "n1");

    // A read: rows with fields of their own types. Filters left out are None.
    let all = NotesListParams { limit: 10, ..Default::default() };
    let notes = notes_list(&db, &all).await.unwrap();
    assert_eq!(notes.len(), 1);
    let first = &notes[0];
    assert!(
        first.title == "Vector index design"
            && first.author_name == "Ada Obi"
            && first.notebook_name == "Owl"
            && first.tags == ["database", "vectors"]
            && (first.done, first.todo, first.links) == (1, 1, 0)
            && !first.pinned
            && !first.updated.is_empty(),
        "{first:?}"
    );
    // The notebook filter takes in the notebooks below the one named.
    let below = NotesListParams { notebook: Some("work".into()), ..all.clone() };
    assert_eq!(notes_list(&db, &below).await.unwrap().len(), 1);
    let cooking = NotesListParams { tag: Some("cooking".into()), ..all.clone() };
    assert_eq!(notes_list(&db, &cooking).await.unwrap(), []);
    assert_eq!(seeded(&db).await.unwrap().count, 1);

    // A row with lists of objects inside it: one the schema declares, and
    // those of the selects inside the select.
    let whole = note_get(&db, &NoteGetParams { id: "n1".into() }).await.unwrap();
    assert_eq!(whole.checklist, [NoteGetRowChecklist { text: "measure recall".into(), done: true }]);
    // The walk gives the notebooks above the note's own.
    assert_eq!(whole.path, [NoteGetRowPath { id: "work".into(), name: "Work".into() }]);
    assert!(whole.links.is_empty() && whole.history.is_empty() && !whole.has_vector, "{whole:?}");

    // One row, or the error that says there is none.
    let text = note_text(&db, &NoteTextParams { id: "n1".into() }).await.unwrap();
    assert_eq!(text.body, "Lists around centres.");
    let nowhere = note_text(&db, &NoteTextParams { id: "nowhere".into() }).await.unwrap_err();
    assert!(matches!(nowhere, Error::NoRow), "{nowhere:?}");

    // The same function inside a transaction.
    db.transaction(|tx| async move {
        let pinned = note_pin(&tx, &NotePinParams { id: "n1".into() }).await?;
        assert!(pinned.pinned, "{pinned:?}");
        Ok::<_, Error>(())
    })
    .await
    .unwrap();
    assert!(notes_list(&db, &all).await.unwrap()[0].pinned);

    // The rows of a grouping have types as well.
    let mut tagged = tags(&db).await.unwrap();
    tagged.sort_by(|one, other| one.tag.cmp(&other.tag));
    assert_eq!(tagged, [TagsRow { tag: "database".into(), n: 1 }, TagsRow { tag: "vectors".into(), n: 1 }]);

    // What Owl refuses, by kind.
    let eve = UserUpsertParams { id: "eve".into(), name: "Eve".into(), email: "ada@notes.test".into() };
    let twice = user_upsert(&db, &eve).await.unwrap_err();
    assert!(twice.is_not_unique(), "a second user with the same email: {twice:?}");
    let lost = NotebookInsertParams { id: "lost".into(), name: "Lost".into(), owner: "nobody".into(), parent: None };
    let no_one = notebook_insert(&db, &lost).await.unwrap_err();
    assert!(no_one.is_missing_reference(), "a notebook owned by no one: {no_one:?}");
    let held = notebook_delete(&db, &NotebookDeleteParams { id: "owl".into() }).await.unwrap_err();
    assert!(held.is_still_referenced(), "deleting a notebook that holds a note: {held:?}");
    let short = note_insert(&db, &NoteInsertParams { id: "n2".into(), words: -1, ..note.clone() }).await.unwrap_err();
    assert!(short.is_check_failed(), "a note of fewer than no words: {short:?}");
}

#[tokio::test]
async fn verify_says_when_the_schema_has_moved_on() {
    let schema = schema();
    let moved = schema.replacen("  name: String,\n  email: String unique,", "  full_name: String,\n  email: String unique,", 1);
    assert_ne!(moved, schema, "the schema was not changed for the test");
    let Some((_server, db)) = start(&moved).await else { return };
    let said = verify(&db).await.expect_err("a renamed field passed verify").to_string();
    for name in ["users", "user_upsert", "run owlgen again"] {
        assert!(said.contains(name), "verify does not mention {name}:\n{said}");
    }
}

/// So that the file cannot fall behind the queries or the schema without
/// a test saying so.
#[tokio::test]
async fn the_file_is_what_owlgen_writes_now() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !Command::new("rustfmt").arg("--version").output().is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: no rustfmt to write the code as the file has it");
        return;
    }
    let Some((_server, db)) = start(&schema()).await else { return };
    let source = std::fs::read_to_string(app("queries.oql")).expect("the queries are there");
    let code = owlgen::generate(&db, &source, "queries.oql").await.expect("the schema accepts the queries");
    assert!(
        owlgen::rustfmt(&code, &src) == include_str!("notesdb.rs"),
        "src/notesdb.rs is not what owlgen writes for queries.oql and schema.oql now: \
         run owlgen again, as this backend's README says"
    );
}
