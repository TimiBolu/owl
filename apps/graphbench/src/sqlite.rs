//! SQLite, in this process: no server and no network between.

use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::systems::{Rows, System};
use crate::writes::{Change, Client, State, MIXED};
use anyhow::{bail, ensure, Result};
use rusqlite::{params, types::ValueRef, Connection};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, Once};
use std::time::Duration;

/// Open a connection as an application that wants speed sets one up.
fn open(path: &Path, synchronous: &str) -> Result<Connection> {
    static QUIET: Once = Once::new();
    QUIET.call_once(|| {
        // Its count of the memory in use takes one lock for every thread, and
        // its manual advises against keeping it.
        // SAFETY: called once, before the first connection is opened.
        let set = unsafe { rusqlite::ffi::sqlite3_config(rusqlite::ffi::SQLITE_CONFIG_MEMSTATUS, 0) };
        assert_eq!(set, rusqlite::ffi::SQLITE_OK);
    });
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::from_secs(60))?;
    // Changes go back to the file four times less often than is usual. Ten
    // times less made writes some 10% quicker and many readers slower.
    // The file is read where the system holds it, which every connection
    // shares, so that each needs little memory of its own.
    connection.execute_batch(&format!(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = {synchronous}; PRAGMA foreign_keys = ON;
         PRAGMA mmap_size = 2147418112; PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY;
         PRAGMA wal_autocheckpoint = 4000"
    ))?;
    connection.set_prepared_statement_cache_capacity(64);
    Ok(connection)
}

pub struct SqliteFile {
    connection: Connection,
    path: PathBuf,
}

impl SqliteFile {
    pub fn load(folder: &Path, graph: &Graph) -> Result<Self> {
        let path = folder.join("graph.sqlite");
        let mut connection = open(&path, "FULL")?;
        connection.execute_batch(include_str!("../schema.sqlite.sql"))?;
        let load = connection.transaction()?;
        {
            let mut add = load.prepare("INSERT INTO people VALUES (?1, ?2, ?3)")?;
            for person in 1..=graph.people {
                add.execute(params![person, name(person), joined(person)])?;
            }
            // In the order of the key, which leaves its pages full.
            let mut follows: Vec<_> = graph.follows.iter().map(|f| (f.follower, f.followed, f.at)).collect();
            follows.sort_unstable();
            let mut add = load.prepare("INSERT INTO follows VALUES (?1, ?2, ?3)")?;
            for follow in follows {
                add.execute(follow)?;
            }
        }
        load.commit()?;
        connection.execute_batch(include_str!("../indexes.sqlite.sql"))?;
        connection.execute_batch("ANALYZE; PRAGMA wal_checkpoint(TRUNCATE)")?;
        // A connection of its own, so that it plans by the statistics.
        Ok(Self { connection: open(&path, "FULL")?, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take every row of an answer, showing each to `see`.
fn each_row(
    connection: &Connection,
    sql: &str,
    people: &[u32],
    mut see: impl FnMut(&rusqlite::Row, usize) -> Result<()>,
) -> Result<()> {
    let mut statement = connection.prepare_cached(sql)?;
    let columns = statement.column_count();
    let mut rows = statement.query(rusqlite::params_from_iter(people))?;
    while let Some(row) = rows.next()? {
        see(row, columns)?;
    }
    Ok(())
}

impl System for SqliteFile {
    fn name(&self) -> &'static str {
        "SQLite"
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        read.sqlite
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        each_row(&self.connection, READS[read].sqlite[form].1, people, fetched)
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        let mut answer = Rows::new();
        each_row(&self.connection, READS[read].sqlite[form].1, people, |row, columns| {
            let text = |at| {
                Ok(match row.get_ref(at)? {
                    ValueRef::Integer(whole) => whole.to_string(),
                    ValueRef::Text(text) => String::from_utf8(text.to_vec())?,
                    other => bail!("a column of {other:?}"),
                })
            };
            answer.push((0..columns).map(text).collect::<Result<_>>()?);
            Ok(())
        })?;
        Ok(answer)
    }
}

/// Fetch each value, as a client that waits for its answer has it.
fn fetched(row: &rusqlite::Row, columns: usize) -> Result<()> {
    for at in 0..columns {
        std::hint::black_box(row.get_ref(at)?);
    }
    Ok(())
}

/// SQLite lets one connection write at a time, and one that finds another
/// writing sleeps and tries again. An application does better to take turns,
/// in the order they were asked for: whoever has just written would otherwise
/// have the next turn too, and others none.
struct Turns {
    /// The next number to give out, and the one whose turn it is.
    numbers: Mutex<(u64, u64)>,
    changed: Condvar,
}

static TURNS: Turns = Turns { numbers: Mutex::new((0, 0)), changed: Condvar::new() };

/// A turn to write, over when this is dropped.
struct Turn;

impl Turn {
    fn wait() -> Self {
        let mut numbers = TURNS.numbers.lock().expect("no holder panics");
        let mine = numbers.0;
        numbers.0 += 1;
        while numbers.1 != mine {
            numbers = TURNS.changed.wait(numbers).expect("no holder panics");
        }
        Self
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        TURNS.numbers.lock().expect("no holder panics").1 += 1;
        TURNS.changed.notify_all();
    }
}

pub struct SqliteClient(Connection);

impl SqliteClient {
    pub fn connect(path: &Path, relaxed: bool) -> Result<Self> {
        Ok(Self(open(path, if relaxed { "NORMAL" } else { "FULL" })?))
    }
}

fn make(connection: &Connection, change: &Change) -> Result<()> {
    let sql = [
        include_str!("../queries/follow.sqlite.sql"),
        include_str!("../queries/unfollow.sqlite.sql"),
        include_str!("../queries/rename.sqlite.sql"),
    ];
    let mut statement = connection.prepare_cached(sql[change.kind()])?;
    let made = match change {
        Change::Follow { follower, followed, at } => statement.execute(params![follower, followed, at]),
        Change::Unfollow { follower, followed } => statement.execute(params![follower, followed]),
        Change::Rename { person, name } => statement.execute(params![person, name]),
    }?;
    ensure!(made == 1, "{made} rows changed, not one");
    Ok(())
}

impl Client for SqliteClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        // The hops are quickest asked by set.
        const FORMS: [usize; MIXED] = [0, 0, 0, 2];
        each_row(&self.0, READS[read].sqlite[FORMS[read]].1, &[person], fetched)
    }

    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let _turn = Turn::wait();
        if let [change] = changes {
            make(&self.0, change)?;
            return Ok(0);
        }
        // Nothing is sent anywhere, so a statement for each costs little.
        let commit = self.0.transaction()?;
        for change in changes {
            make(&commit, change)?;
        }
        commit.commit()?;
        Ok(0)
    }

    fn state(&mut self) -> Result<State> {
        let mut state = State::default();
        let follows = "SELECT follower, followed, at FROM follows";
        each_row(&self.0, follows, &[], |row, _| {
            state.follows.push((row.get(0)?, row.get(1)?, row.get(2)?));
            Ok(())
        })?;
        let people = "SELECT id, name, (SELECT count(*) FROM follows WHERE followed = people.id) FROM people";
        each_row(&self.0, people, &[], |row, _| {
            state.people.push((row.get(0)?, row.get(1)?, row.get(2)?));
            Ok(())
        })?;
        Ok(state)
    }
}
