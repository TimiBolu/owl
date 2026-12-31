//! MongoDB, with the graph kept in one of two ways:
//!
//! - lists: a person holds a list of whom they follow, each with a copy of
//!   their name, in the order they came to. A list of the newest is one
//!   request for one document, and a change of name changes every copy.
//! - follows: a follow is a document of its own, and holds no name.
//!
//! The first is the quicker to read and the second to write. Lists without
//! names, and follows with them, were tried too and came between.
//!
//! A read is asked in one request that the server works out, or in a few,
//! with the application keeping count between them, as is usual with MongoDB.

use crate::graph::{joined, name, Graph};
use crate::reads::{Form, Read, READS};
use crate::started::Started;
use crate::systems::{Rows, System, BATCH};
use crate::writes::{Change, Client, State, MIXED};
use anyhow::{bail, ensure, Context, Result};
use mongodb::bson::{doc, Bson, Document, RawBsonRef, RawDocument, RawDocumentBuf};
use mongodb::options::{Acknowledgment, ClientOptions, WriteConcern};
use mongodb::{Collection, Cursor, Database, IndexModel};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq)]
pub enum Model {
    Lists,
    Follows,
}

impl Model {
    pub fn title(self) -> &'static str {
        match self {
            Model::Lists => "MongoDB lists",
            Model::Follows => "MongoDB follows",
        }
    }

    fn lists(self) -> bool {
        self == Model::Lists
    }

    /// The collection of people.
    fn people(self) -> &'static str {
        if self.lists() { "listed" } else { "people" }
    }

    /// The collection that says who follows whom, which with lists is people.
    fn follows(self) -> &'static str {
        if self.lists() { "listed" } else { "follows" }
    }
}

struct Mongo {
    /// All the driver does is done on the thread that asks.
    runtime: tokio::runtime::Runtime,
    database: Database,
}

/// A follow's own id, by which nobody follows another twice and by which it
/// is found again. It saves the index that would otherwise see to that.
fn pair(follower: u32, followed: u32) -> i64 {
    i64::from(follower) << 32 | i64::from(followed)
}

fn whole(value: RawBsonRef) -> Result<i64> {
    match value {
        RawBsonRef::Int32(whole) => Ok(i64::from(whole)),
        RawBsonRef::Int64(whole) => Ok(whole),
        other => bail!("{other:?} is not a whole number"),
    }
}

fn field(row: &RawDocument, name: &str) -> Result<i64> {
    whole(row.get(name)?.with_context(|| format!("a document without {name}"))?)
}

fn id(row: &RawDocument, name: &str) -> Result<i32> {
    Ok(i32::try_from(field(row, name)?)?)
}

/// Show each whole number that a row's `list` holds under `name`.
fn listed(row: &RawDocument, name: &str, mut see: impl FnMut(i32)) -> Result<()> {
    for item in row.get_array("following")? {
        let RawBsonRef::Document(item) = item? else { bail!("a follow that is no document") };
        see(id(item, name)?);
    }
    Ok(())
}

impl Mongo {
    /// With `journal`, a write is acknowledged once it is on disk. Without, it
    /// is on disk within a tenth of a second.
    fn connect(journal: bool) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let database = runtime.block_on(async {
            let mut options = ClientOptions::parse("mongodb://127.0.0.1:57017/?directConnection=true").await?;
            options.write_concern = Some(WriteConcern::builder().w(Acknowledgment::Nodes(1)).journal(journal).build());
            Ok::<_, mongodb::error::Error>(mongodb::Client::with_options(options)?.database("graph"))
        })?;
        Ok(Self { runtime, database })
    }

    fn of(&self, name: &str) -> Collection<RawDocumentBuf> {
        self.database.collection(name)
    }

    async fn each(
        &self,
        mut rows: Cursor<RawDocumentBuf>,
        mut see: impl FnMut(&RawDocument) -> Result<()>,
    ) -> Result<()> {
        while rows.advance().await? {
            see(rows.current())?;
        }
        Ok(())
    }

    async fn find(&self, name: &str, filter: Document, shown: Document) -> Result<Cursor<RawDocumentBuf>> {
        // Without a size the first hundred come alone, and cost another trip.
        Ok(self.of(name).find(filter).projection(shown).batch_size(100_000).await?)
    }

    async fn pipeline(&self, name: &str, stages: Vec<Document>) -> Result<Cursor<RawDocumentBuf>> {
        Ok(self.of(name).aggregate(stages).batch_size(100_000).with_type::<RawDocumentBuf>().await?)
    }

    /// The one number a pipeline gives under `n`, none of which is none.
    async fn number(&self, name: &str, stages: Vec<Document>) -> Result<i64> {
        let mut number = 0;
        self.each(self.pipeline(name, stages).await?, |row| {
            number = field(row, "n")?;
            Ok(())
        })
        .await?;
        Ok(number)
    }

    /// Everybody whom one of `people` follows, each once or oftener.
    async fn followed(&self, model: Model, people: &[i32], mut see: impl FnMut(i32)) -> Result<()> {
        let among = |people: &[i32]| match people {
            [one] => Bson::Int32(*one),
            many => Bson::Document(doc! { "$in": many }),
        };
        match model {
            Model::Lists => {
                let rows = self.find(model.people(), doc! { "_id": among(people) }, doc! { "_id": 0, "following.id": 1 }).await?;
                self.each(rows, |row| listed(row, "id", &mut see)).await
            }
            Model::Follows if people.len() == 1 => {
                let rows = self.find(model.follows(), doc! { "follower": people[0] }, doc! { "_id": 0, "followed": 1 }).await?;
                self.each(rows, |row| {
                    see(id(row, "followed")?);
                    Ok(())
                })
                .await
            }
            // Made distinct where they are, so that fewer are sent.
            Model::Follows => {
                let stages = vec![doc! { "$match": { "follower": among(people) } }, doc! { "$group": { "_id": "$followed" } }];
                self.each(self.pipeline(model.follows(), stages).await?, |row| {
                    see(id(row, "_id")?);
                    Ok(())
                })
                .await
            }
        }
    }

    /// Everybody who follows one of `people`.
    async fn followers(&self, model: Model, people: &[i32], mut see: impl FnMut(i32)) -> Result<()> {
        match model {
            Model::Lists => {
                let rows = self.find(model.people(), doc! { "following.id": { "$in": people } }, doc! { "_id": 1 }).await?;
                self.each(rows, |row| {
                    see(id(row, "_id")?);
                    Ok(())
                })
                .await
            }
            Model::Follows => {
                let stages =
                    vec![doc! { "$match": { "followed": { "$in": people } } }, doc! { "$group": { "_id": "$follower" } }];
                self.each(self.pipeline(model.follows(), stages).await?, |row| {
                    see(id(row, "_id")?);
                    Ok(())
                })
                .await
            }
        }
    }

    async fn mine(&self, model: Model, person: i32) -> Result<Vec<i32>> {
        let mut mine = Vec::new();
        self.followed(model, &[person], |one| mine.push(one)).await?;
        Ok(mine)
    }

    async fn within(&self, model: Model, person: i32, hops: usize) -> Result<usize> {
        let mut frontier = vec![person];
        let mut reached = HashSet::new();
        for _ in 0..hops {
            let mut next = Vec::new();
            self.followed(model, &frontier, |one| {
                if reached.insert(one) {
                    next.push(one);
                }
            })
            .await?;
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(reached.len())
    }

    /// From both ends, a step at a time from the end with fewer to ask about,
    /// until they meet.
    async fn steps_between(&self, model: Model, from: i32, to: i32) -> Result<Option<usize>> {
        let mut seen = [HashSet::from([from]), HashSet::from([to])];
        let mut frontier = [vec![from], vec![to]];
        for steps in 1..=6 {
            let side = usize::from(frontier[1].len() < frontier[0].len());
            let (mut next, mut met) = (Vec::new(), false);
            let (ours, theirs) = seen.split_at_mut(1);
            let (ours, theirs) = if side == 0 { (&mut ours[0], &theirs[0]) } else { (&mut theirs[0], &ours[0]) };
            let see = |one| {
                met |= theirs.contains(&one);
                if ours.insert(one) {
                    next.push(one);
                }
            };
            match side {
                0 => self.followed(model, &frontier[0], see).await?,
                _ => self.followers(model, &frontier[1], see).await?,
            }
            if met {
                return Ok(Some(steps));
            }
            if next.is_empty() {
                return Ok(None);
            }
            frontier[side] = next;
        }
        Ok(None)
    }

    /// What people are called now.
    async fn names(&self, model: Model, ids: Vec<i32>) -> Result<HashMap<i32, String>> {
        let mut names = HashMap::with_capacity(ids.len());
        let rows = self.find(model.people(), doc! { "_id": { "$in": ids } }, doc! { "name": 1 }).await?;
        self.each(rows, |row| {
            names.insert(id(row, "_id")?, row.get_str("name")?.to_string());
            Ok(())
        })
        .await?;
        Ok(names)
    }

    /// Writes to any collections as one request and one wait for the disk, in
    /// the order given. Gives how many documents were changed or removed.
    async fn bulk(&self, of: &[&str], operations: Vec<Document>, journal: bool) -> Result<i32> {
        let spaces: Vec<Document> = of.iter().map(|name| doc! { "ns": format!("graph.{name}") }).collect();
        let command = doc! { "bulkWrite": 1, "ops": operations, "nsInfo": spaces, "errorsOnly": true,
                             "writeConcern": { "w": 1, "j": journal } };
        let answer = self.database.client().database("admin").run_command(command).await?;
        ensure!(answer.get_i32("nErrors")? == 0, "{answer}");
        Ok(answer.get_i32("nModified")? + answer.get_i32("nInserted")? + answer.get_i32("nDeleted")?)
    }

    async fn read(&self, model: Model, form: &str, people: &[i32]) -> Result<Rows> {
        let person = people[0];
        let one = |number: String| Ok(vec![vec![number]]);
        let hops = match form.as_bytes()[1] {
            b'4' => 2,
            b'5' => 3,
            _ => 4,
        };
        let largest = [doc! { "$sort": { "by": -1, "_id": 1 } }, doc! { "$limit": 10 }];
        let grouped = |row: &RawDocument| anyhow::Ok(vec![id(row, "_id")?.to_string(), field(row, "by")?.to_string()]);
        let mut answer = Rows::new();
        match form {
            "r1" => {
                // A search by id alone, which the server has a short way for.
                let shown = doc! { "name": 1, "joined": 1 };
                if let Some(row) = self.of(model.people()).find_one(doc! { "_id": person }).projection(shown).await? {
                    let joined = field(&row, "joined")?.to_string();
                    answer.push(vec![id(&row, "_id")?.to_string(), row.get_str("name")?.to_string(), joined]);
                }
            }
            "r2" => {
                let mut show = |id: i32, name: &str, at: i64| answer.push(vec![id.to_string(), name.to_string(), at.to_string()]);
                if model.lists() {
                    // They came to the list in the order of time.
                    let shown = doc! { "_id": 0, "following": { "$slice": -10 }, "name": 0, "joined": 0 };
                    let row = self.of(model.people()).find_one(doc! { "_id": person }).projection(shown).await?;
                    for item in row.context("nobody of that id")?.get_array("following")? {
                        let RawBsonRef::Document(item) = item? else { bail!("a follow that is no document") };
                        show(id(item, "id")?, item.get_str("name")?, field(item, "at")?);
                    }
                    answer.reverse();
                } else {
                    let follows = self.of(model.follows());
                    let shown = doc! { "_id": 0, "followed": 1, "at": 1 };
                    let rows = follows.find(doc! { "follower": person }).sort(doc! { "at": -1 }).limit(10);
                    let mut newest = Vec::new();
                    self.each(rows.projection(shown).await?, |row| {
                        newest.push((id(row, "followed")?, field(row, "at")?));
                        Ok(())
                    })
                    .await?;
                    let names = self.names(model, newest.iter().map(|(id, _)| *id).collect()).await?;
                    for (id, at) in newest {
                        show(id, names.get(&id).context("nobody of that id")?, at);
                    }
                }
            }
            "r2 by the server" => {
                let mut stages = match model {
                    Model::Lists => vec![
                        doc! { "$match": { "_id": person } },
                        doc! { "$project": { "f": { "$reverseArray": { "$slice": ["$following", -10] } } } },
                        doc! { "$unwind": "$f" },
                        doc! { "$project": { "followed": "$f.id", "at": "$f.at" } },
                    ],
                    Model::Follows => vec![
                        doc! { "$match": { "follower": person } },
                        doc! { "$sort": { "at": -1 } },
                        doc! { "$limit": 10 },
                        doc! { "$project": { "_id": 0, "followed": 1, "at": 1 } },
                    ],
                };
                stages.push(doc! { "$lookup": { "from": model.people(), "localField": "followed", "foreignField": "_id",
                                                "pipeline": [{ "$project": { "_id": 0, "name": 1 } }], "as": "p" } });
                stages.push(doc! { "$unwind": "$p" });
                self.each(self.pipeline(model.follows(), stages).await?, |row| {
                    let name = row.get_document("p")?.get_str("name")?.to_string();
                    answer.push(vec![id(row, "followed")?.to_string(), name, field(row, "at")?.to_string()]);
                    Ok(())
                })
                .await?;
            }
            "r3" => {
                let (of, by) = (model.follows(), if model.lists() { "following.id" } else { "followed" });
                // The command counts keys, where an aggregation counts rows.
                let counted = self.database.run_command(doc! { "count": of, "query": { by: person } }).await?;
                return one(counted.get_i32("n")?.to_string());
            }
            "r4" | "r5" | "r6" => {
                return one(self.within(model, person, hops).await?.to_string());
            }
            "r4 by $graphLookup" | "r5 by $graphLookup" | "r6 by $graphLookup" if model.lists() => {
                let stages = vec![
                    doc! { "$match": { "_id": person } },
                    // Those a hop short, whose lists then hold the rest.
                    doc! { "$graphLookup": { "from": model.people(), "startWith": "$following.id",
                                             "connectFromField": "following.id", "connectToField": "_id",
                                             "maxDepth": hops as i32 - 2, "as": "r" } },
                    doc! { "$project": { "of": { "$concatArrays": [["$following.id"], "$r.following.id"] } } },
                    doc! { "$unwind": "$of" },
                    doc! { "$unwind": "$of" },
                    doc! { "$group": { "_id": "$of" } },
                    doc! { "$count": "n" },
                ];
                return one(self.number(model.people(), stages).await?.to_string());
            }
            "r4 by $graphLookup" | "r5 by $graphLookup" => {
                let stages = vec![
                    doc! { "$match": { "_id": person } },
                    doc! { "$graphLookup": { "from": model.follows(), "startWith": "$_id", "connectFromField": "followed",
                                             "connectToField": "follower", "maxDepth": hops as i32 - 1, "as": "r" } },
                    doc! { "$unwind": "$r" },
                    doc! { "$group": { "_id": "$r.followed" } },
                    doc! { "$count": "n" },
                ];
                return one(self.number(model.people(), stages).await?.to_string());
            }
            "r7" => {
                let mine = self.mine(model, person).await?;
                let (of, mut stages) = match model {
                    Model::Lists => (model.people(), vec![
                        doc! { "$match": { "_id": { "$in": mine } } },
                        doc! { "$project": { "_id": 0, "following.id": 1 } },
                        doc! { "$unwind": "$following" },
                        doc! { "$group": { "_id": "$following.id", "by": { "$sum": 1 } } },
                    ]),
                    Model::Follows => (model.follows(), vec![
                        doc! { "$match": { "follower": { "$in": mine } } },
                        doc! { "$group": { "_id": "$followed", "by": { "$sum": 1 } } },
                    ]),
                };
                stages.extend(largest);
                self.each(self.pipeline(of, stages).await?, |row| {
                    answer.push(grouped(row)?);
                    Ok(())
                })
                .await?;
            }
            "r7 counted here" => {
                let mine = self.mine(model, person).await?;
                let mut counts: HashMap<i32, i32> = HashMap::new();
                self.followed(model, &mine, |one| *counts.entry(one).or_default() += 1).await?;
                let mut counts: Vec<_> = counts.into_iter().map(|(id, by)| (-by, id)).collect();
                if counts.len() > 10 {
                    counts.select_nth_unstable(9);
                    counts.truncate(10);
                }
                counts.sort_unstable();
                answer = counts.into_iter().map(|(by, id)| vec![id.to_string(), (-by).to_string()]).collect();
            }
            "r7 by the server" => {
                let mut stages = vec![
                    doc! { "$match": { "follower": person } },
                    doc! { "$project": { "_id": 0, "followed": 1 } },
                    doc! { "$lookup": { "from": model.follows(), "localField": "followed", "foreignField": "follower", "as": "t" } },
                    doc! { "$unwind": "$t" },
                    doc! { "$group": { "_id": "$t.followed", "by": { "$sum": 1 } } },
                ];
                stages.extend(largest);
                self.each(self.pipeline(model.follows(), stages).await?, |row| {
                    answer.push(grouped(row)?);
                    Ok(())
                })
                .await?;
            }
            "r8" if model.lists() => {
                let mine = self.mine(model, person).await?;
                let stages = vec![
                    doc! { "$match": { "_id": { "$in": &mine } } },
                    doc! { "$group": { "_id": null,
                                       "n": { "$sum": { "$size": { "$setIntersection": ["$following.id", mine] } } } } },
                ];
                return one(self.number(model.people(), stages).await?.to_string());
            }
            "r8 counted here" => {
                let mine = self.mine(model, person).await?;
                let among: HashSet<i32> = mine.iter().copied().collect();
                let mut both = 0;
                self.followed(model, &mine, |one| both += usize::from(among.contains(&one))).await?;
                return one(both.to_string());
            }
            "r8" => {
                let mine = self.mine(model, person).await?;
                let both = doc! { "follower": { "$in": &mine }, "followed": { "$in": mine } };
                return one(self.number(model.follows(), vec![doc! { "$match": both }, doc! { "$count": "n" }]).await?.to_string());
            }
            "r9" => {
                let steps = self.steps_between(model, person, people[1]).await?;
                answer.extend(steps.map(|steps| vec![steps.to_string()]));
            }
            other => bail!("no form {other}"),
        }
        Ok(answer)
    }

    /// Make the graph afresh in one of the two ways.
    fn load(&self, model: Model, graph: &Graph) -> Result<()> {
        let mut people: Vec<Document> = (1..=graph.people)
            .map(|person| doc! { "_id": person as i32, "name": name(person), "joined": joined(person) })
            .collect();
        match model {
            Model::Lists => {
                let mut lists: Vec<Vec<Bson>> = vec![Vec::new(); graph.people as usize + 1];
                for follow in &graph.follows {
                    lists[follow.follower as usize].push(
                        doc! { "id": follow.followed as i32, "name": name(follow.followed), "at": follow.at }.into(),
                    );
                }
                for (person, list) in people.iter_mut().zip(lists.into_iter().skip(1)) {
                    person.insert("following", list);
                }
                self.insert(model.people(), people)?;
                // The person beside, so that a step back reads no document.
                self.index(model.people(), doc! { "following.id": 1, "_id": 1 })
            }
            Model::Follows => {
                self.insert(model.people(), people)?;
                let follow = |follow: &crate::graph::Follow| {
                    doc! { "_id": pair(follow.follower, follow.followed), "follower": follow.follower as i32,
                           "followed": follow.followed as i32, "at": follow.at }
                };
                self.insert(model.follows(), graph.follows.iter().map(follow).collect())?;
                // Each holds all that a step needs, so no follow is fetched for one.
                self.index(model.follows(), doc! { "follower": 1, "at": -1, "followed": 1 })?;
                self.index(model.follows(), doc! { "followed": 1, "follower": 1 })
            }
        }
    }

    fn insert(&self, name: &str, rows: Vec<Document>) -> Result<()> {
        let into: Collection<Document> = self.database.collection(name);
        for batch in rows.chunks(BATCH) {
            self.runtime.block_on(async { into.insert_many(batch).ordered(false).await })?;
        }
        Ok(())
    }

    fn index(&self, name: &str, keys: Document) -> Result<()> {
        let index = IndexModel::builder().keys(keys).build();
        self.runtime.block_on(async { self.of(name).create_index(index).await })?;
        Ok(())
    }
}

pub struct MongoServer {
    mongo: Mongo,
    model: Model,
    /// Stopped with the last of those that share it.
    _server: Rc<Started>,
}

impl MongoServer {
    pub fn start() -> Result<Rc<Started>> {
        Ok(Rc::new(Started::new("mongodb", &[])?))
    }

    /// Put the graph into a server already started, beside what it holds.
    pub fn load(server: &Rc<Started>, model: Model, graph: &Graph) -> Result<Self> {
        let mongo = Mongo::connect(true)?;
        mongo.load(model, graph)?;
        // On disk before anything is timed.
        mongo.runtime.block_on(async {
            mongo.database.client().database("admin").run_command(doc! { "fsync": 1 }).await
        })?;
        Ok(Self { mongo, model, _server: server.clone() })
    }
}

impl System for MongoServer {
    fn name(&self) -> &'static str {
        self.model.title()
    }

    fn forms(&self, read: &Read) -> &'static [Form] {
        if self.model.lists() { read.mongo_lists } else { read.mongo_follows }
    }

    fn ask(&mut self, read: usize, form: usize, people: &[u32]) -> Result<()> {
        self.answer(read, form, people).map(|_| ())
    }

    fn answer(&mut self, read: usize, form: usize, people: &[u32]) -> Result<Rows> {
        let people: Vec<i32> = people.iter().map(|person| *person as i32).collect();
        let form = self.forms(&READS[read])[form].0;
        self.mongo.runtime.block_on(self.mongo.read(self.model, form, &people))
    }
}

pub struct MongoClient {
    mongo: Mongo,
    model: Model,
    journal: bool,
}

impl MongoClient {
    pub fn connect(model: Model, relaxed: bool) -> Result<Self> {
        Ok(Self { mongo: Mongo::connect(!relaxed)?, model, journal: !relaxed })
    }

    async fn follow(&self, follows: &[(i32, i32, i64)]) -> Result<i32> {
        let (mongo, model) = (&self.mongo, self.model);
        if !model.lists() {
            let insert = |&(follower, followed, at): &(i32, i32, i64)| {
                doc! { "insert": 0, "document": { "_id": pair(follower as u32, followed as u32),
                                                  "follower": follower, "followed": followed, "at": at } }
            };
            return mongo.bulk(&[model.follows()], follows.iter().map(insert).collect(), self.journal).await;
        }
        let among = || follows.iter().map(|(_, followed, _)| *followed).collect::<Vec<_>>();
        let mut names = mongo.names(model, among()).await?;
        let push = |&(follower, followed, at): &(i32, i32, i64)| {
            let held = doc! { "id": followed, "name": names.get(&followed), "at": at };
            // Not twice: one who already follows them is not found.
            doc! { "update": 0, "filter": { "_id": follower, "following.id": { "$ne": followed } },
                   "updateMods": { "$push": { "following": held } }, "multi": false }
        };
        let made = mongo.bulk(&[model.follows()], follows.iter().map(push).collect(), self.journal).await?;
        // Whoever was given another name meanwhile may have been passed over
        // by that change, so look again until the names are the same.
        loop {
            let now = mongo.names(model, among()).await?;
            if now == names {
                return Ok(made);
            }
            let changed = follows.iter().filter(|(_, followed, _)| now.get(followed) != names.get(followed));
            let copies = changed.map(|&(follower, followed, _)| Self::copy(Some(follower), followed, &now[&followed]));
            let copies: Vec<Document> = copies.collect();
            mongo.bulk(&[model.follows()], copies, self.journal).await?;
            names = now;
        }
    }

    /// Set the copies of one person's name, in the list of one other or in
    /// everybody's.
    fn copy(follower: Option<i32>, followed: i32, name: &str) -> Document {
        let mut filter = doc! { "following.id": followed };
        if let Some(follower) = follower {
            filter.insert("_id", follower);
        }
        doc! { "update": 0, "filter": filter, "updateMods": { "$set": { "following.$[of].name": name } },
               "arrayFilters": [{ "of.id": followed }], "multi": follower.is_none() }
    }

    async fn unfollow(&self, pairs: &[(i32, i32)]) -> Result<i32> {
        let model = self.model;
        if model.lists() {
            let pull = |&(follower, followed): &(i32, i32)| {
                doc! { "update": 0, "filter": { "_id": follower }, "multi": false,
                       "updateMods": { "$pull": { "following": { "id": followed } } } }
            };
            return self.mongo.bulk(&[model.follows()], pairs.iter().map(pull).collect(), self.journal).await;
        }
        let pairs: Vec<i64> = pairs.iter().map(|(a, b)| pair(*a as u32, *b as u32)).collect();
        let from = self.mongo.of(model.follows());
        let removed = match pairs.as_slice() {
            [one] => from.delete_one(doc! { "_id": one }).await?,
            many => from.delete_many(doc! { "_id": { "$in": many } }).await?,
        };
        Ok(i32::try_from(removed.deleted_count)?)
    }

    async fn rename(&self, names: &[(i32, &str)]) -> Result<i32> {
        let model = self.model;
        // The person first: a new follow looks there for the name.
        let mut operations: Vec<Document> = names
            .iter()
            .map(|(person, name)| doc! { "update": 1, "filter": { "_id": person }, "updateMods": { "$set": { "name": name } }, "multi": false })
            .collect();
        if !model.lists() {
            return self.mongo.bulk(&[model.follows(), model.people()], operations, self.journal).await;
        }
        operations.extend(names.iter().map(|(person, name)| Self::copy(None, *person, name)));
        let made = self.mongo.bulk(&[model.follows(), model.people()], operations, self.journal).await?;
        ensure!(made as usize >= names.len(), "{made} names changed of {}", names.len());
        Ok(names.len() as i32)
    }
}

impl Client for MongoClient {
    fn read(&mut self, read: usize, person: u32) -> Result<()> {
        let forms: [&str; MIXED] = ["r1", "r2", "r3", "r4"];
        self.mongo.runtime.block_on(self.mongo.read(self.model, forms[read], &[person as i32])).map(|_| ())
    }

    /// Several changes are one request and one wait for the disk. Each
    /// document changes whole, but a crash may keep some of them and not
    /// others: a commit of them all needs a replica set, and costs more.
    fn write(&mut self, changes: &[Change]) -> Result<usize> {
        let (mut follows, mut gone, mut names) = (Vec::new(), Vec::new(), Vec::new());
        for change in changes {
            match change {
                Change::Follow { follower, followed, at } => follows.push((*follower as i32, *followed as i32, *at)),
                Change::Unfollow { follower, followed } => gone.push((*follower as i32, *followed as i32)),
                Change::Rename { person, name } => names.push((*person as i32, name.as_str())),
            }
        }
        let made = self.mongo.runtime.block_on(async {
            match changes[0] {
                Change::Follow { .. } => self.follow(&follows).await,
                Change::Unfollow { .. } => self.unfollow(&gone).await,
                Change::Rename { .. } => self.rename(&names).await,
            }
        })?;
        ensure!(made as usize == changes.len(), "{made} changes made of {}", changes.len());
        Ok(0)
    }

    fn state(&mut self) -> Result<State> {
        let mongo = &self.mongo;
        let mut state = State::default();
        let mut followers: HashMap<i32, i64> = HashMap::new();
        let mut copies: Vec<(i32, String)> = Vec::new();
        mongo.runtime.block_on(async {
            let lists = self.model.lists();
            // Counted through the index, as a check on it.
            let (of, by) = (self.model.follows(), if lists { "$following.id" } else { "$followed" });
            let mut stages = if lists { vec![doc! { "$unwind": "$following" }] } else { Vec::new() };
            stages.push(doc! { "$group": { "_id": by, "n": { "$sum": 1 } } });
            mongo
                .each(mongo.pipeline(of, stages).await?, |row| {
                    followers.insert(id(row, "_id")?, field(row, "n")?);
                    Ok(())
                })
                .await?;
            let people = mongo.find(self.model.people(), doc! {}, doc! {}).await?;
            mongo
                .each(people, |row| {
                    let person = id(row, "_id")?;
                    let n = followers.get(&person).copied().unwrap_or(0);
                    state.people.push((person as u32, row.get_str("name")?.to_string(), n));
                    if lists {
                        for item in row.get_array("following")? {
                            let RawBsonRef::Document(item) = item? else { bail!("a follow that is no document") };
                            state.follows.push((person as u32, id(item, "id")? as u32, field(item, "at")?));
                            copies.push((id(item, "id")?, item.get_str("name")?.to_string()));
                        }
                    }
                    Ok(())
                })
                .await?;
            if !lists {
                mongo
                    .each(mongo.find(self.model.follows(), doc! {}, doc! {}).await?, |row| {
                        state.follows.push((id(row, "follower")? as u32, id(row, "followed")? as u32, field(row, "at")?));
                        Ok(())
                    })
                    .await?;
            }
            anyhow::Ok(())
        })?;
        let names: HashMap<u32, &str> = state.people.iter().map(|(person, name, _)| (*person, name.as_str())).collect();
        for (person, copy) in &copies {
            let name = names.get(&(*person as u32)).copied();
            ensure!(name == Some(copy), "a copy of the name of {person} is {copy}, not {name:?}");
        }
        Ok(state)
    }
}
