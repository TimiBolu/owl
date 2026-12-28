//! MongoDB, as the load test asks it: the same rows, with an order's line
//! items inside the order as Owl holds them, and the requests of the mix.

use crate::data::Dataset;
use anyhow::{anyhow, Context, Result};
use mongodb::bson::{doc, Bson, Document};
use mongodb::options::{ClientOptions, IndexOptions, WriteConcern};
use mongodb::{Client, Collection, Cursor, Database, IndexModel};
use serde_json::Value as Json;

const NAME: &str = "owl_check_storefront";
const BATCH: usize = 1000;

/// One client, and the runtime its driver runs on: everything it does is done
/// on the thread that asks.
pub struct Mongo {
    runtime: tokio::runtime::Runtime,
    database: Database,
}

impl Mongo {
    /// Connect with a string such as `mongodb://127.0.0.1:27017`. A write is
    /// acknowledged once it is in the journal on disk, as the others' are on
    /// disk when they answer.
    pub fn connect(uri: &str) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let database = runtime.block_on(async {
            let mut options = ClientOptions::parse(uri).await?;
            options.write_concern = Some(WriteConcern::builder().journal(true).build());
            Ok::<_, mongodb::error::Error>(Client::with_options(options)?.database(NAME))
        });
        Ok(Self { database: database.context("connecting to MongoDB")?, runtime })
    }

    fn collection(&self, name: &str) -> Collection<Document> {
        self.database.collection(name)
    }

    /// Make the database afresh from `data`, with the indexes the other
    /// engines have.
    pub fn load(&self, data: &Dataset) -> Result<()> {
        self.runtime.block_on(async { self.database.drop().await })?;
        self.insert("categories", data.categories.iter().map(|c| {
            doc! { "_id": &c.id, "name": &c.name, "parent": c.parent.clone() }
        }))?;
        self.insert("products", data.products.iter().map(|p| {
            doc! { "_id": &p.id, "name": &p.name, "category": &p.category, "price": p.price, "stock": p.stock }
        }))?;
        self.insert("customers", data.customers.iter().map(|c| {
            doc! { "_id": &c.id, "name": &c.name, "email": &c.email, "tier": c.tier,
                   "country": c.country, "joined": &c.joined, "city": &c.city, "zip": &c.zip }
        }))?;
        self.insert("orders", data.orders.iter().map(|o| {
            let items: Vec<Document> = o
                .items
                .iter()
                .map(|i| doc! { "product": &i.product, "qty": i.qty, "price": i.price })
                .collect();
            doc! { "_id": &o.id, "customer": &o.customer, "status": o.status, "placed": &o.placed,
                   "total": o.total, "items": items }
        }))?;
        self.insert("payments", data.payments.iter().map(|p| {
            doc! { "_id": &p.id, "order": &p.order, "method": p.method, "amount": p.amount, "paid_at": &p.paid_at }
        }))?;
        self.insert("reviews", data.reviews.iter().map(|r| {
            doc! { "_id": &r.id, "product": &r.product, "customer": &r.customer, "rating": r.rating,
                   "body": &r.body, "written": &r.written }
        }))?;
        self.insert("tickets", data.tickets.iter().map(|t| {
            doc! { "_id": &t.id, "customer": &t.customer, "order": t.order.clone(), "status": t.status,
                   "priority": t.priority, "opened": &t.opened }
        }))?;

        self.index("customers", doc! { "email": 1 }, true)?;
        for (collection, keys) in [
            ("customers", doc! { "country": 1 }),
            ("customers", doc! { "tier": 1 }),
            ("categories", doc! { "parent": 1 }),
            ("products", doc! { "category": 1 }),
            ("orders", doc! { "customer": 1 }),
            // In the order the recent list is sorted: MongoDB would otherwise
            // sort every paid order for each request.
            ("orders", doc! { "status": 1, "placed": -1, "_id": 1 }),
            ("orders", doc! { "status": 1, "customer": 1 }),
            ("orders", doc! { "placed": 1 }),
            ("orders", doc! { "items.product": 1 }),
            ("payments", doc! { "order": 1 }),
            ("payments", doc! { "paid_at": 1 }),
            ("reviews", doc! { "product": 1 }),
            ("reviews", doc! { "customer": 1 }),
            ("tickets", doc! { "customer": 1 }),
            ("tickets", doc! { "order": 1 }),
        ] {
            self.index(collection, keys, false)?;
        }
        Ok(())
    }

    fn insert(&self, name: &str, documents: impl Iterator<Item = Document>) -> Result<()> {
        let documents: Vec<Document> = documents.collect();
        for batch in documents.chunks(BATCH) {
            self.runtime.block_on(async { self.collection(name).insert_many(batch).await })?;
        }
        Ok(())
    }

    fn index(&self, name: &str, keys: Document, unique: bool) -> Result<()> {
        let model = IndexModel::builder()
            .keys(keys)
            .options(IndexOptions::builder().unique(unique).build())
            .build();
        self.runtime.block_on(async { self.collection(name).create_index(model).await })?;
        Ok(())
    }

    /// The answer to one of the three reads of the mix.
    async fn read(&self, statement: usize, params: &[&str]) -> Result<Cursor<Document>> {
        let orders = self.collection("orders");
        let newest = doc! { "placed": -1, "_id": 1 };
        Ok(match statement {
            0 => {
                let name_of_item = doc! { "$let": {
                    "vars": { "found": { "$first": { "$filter": {
                        "input": "$products", "as": "p",
                        "cond": { "$eq": ["$$p._id", "$$i.product"] },
                    } } } },
                    "in": "$$found.name",
                } };
                orders
                    .aggregate([
                        doc! { "$match": { "_id": params[0] } },
                        doc! { "$lookup": { "from": "customers", "localField": "customer",
                                            "foreignField": "_id", "as": "buyer" } },
                        doc! { "$unwind": "$buyer" },
                        doc! { "$lookup": { "from": "products", "localField": "items.product",
                                            "foreignField": "_id", "as": "products" } },
                        doc! { "$project": {
                            "status": 1, "total": 1,
                            "customer": "$buyer.name", "country": "$buyer.country",
                            "items": { "$map": { "input": "$items", "as": "i", "in": {
                                "product": name_of_item, "qty": "$$i.qty", "price": "$$i.price",
                            } } },
                        } },
                    ])
                    .await?
            }
            1 => {
                orders
                    .find(doc! { "customer": params[0] })
                    .sort(newest)
                    .limit(10)
                    .projection(doc! { "placed": 1, "status": 1, "total": 1 })
                    .await?
            }
            2 => {
                orders
                    .find(doc! { "status": "paid" })
                    .sort(newest)
                    .limit(20)
                    .projection(doc! { "placed": 1, "total": 1 })
                    .await?
            }
            other => return Err(anyhow!("no read {other}")),
        })
    }

    /// Ask for one request of the mix, and decode none of the rows.
    pub fn run(&self, statement: usize, write: bool, params: &[&str]) -> Result<()> {
        self.runtime.block_on(async {
            if write {
                let changed = self
                    .collection("orders")
                    .update_one(doc! { "_id": params[0] }, doc! { "$set": { "status": params[1] } })
                    .await?;
                anyhow::ensure!(changed.modified_count == 1, "updated {}", changed.modified_count);
            } else {
                let mut rows = self.read(statement, params).await?;
                while rows.advance().await? {}
            }
            Ok(())
        })
    }

    /// The rows of a read, as JSON, its `_id` under the name the others use.
    pub fn answer(&self, statement: usize, params: &[&str]) -> Result<Vec<Json>> {
        self.runtime.block_on(async {
            let mut rows = self.read(statement, params).await?;
            let mut answer = Vec::new();
            while rows.advance().await? {
                let mut row = rows.deserialize_current()?;
                if let Some(id) = row.remove("_id") {
                    row.insert("id", id);
                }
                answer.push(Bson::Document(row).into_relaxed_extjson());
            }
            Ok(answer)
        })
    }

    /// The server's process, and what bears on a timing.
    pub fn server(&self) -> Result<(u32, String)> {
        let ask = |command: Document| self.runtime.block_on(async { self.database.run_command(command).await });
        let status = ask(doc! { "serverStatus": 1 })?;
        let process = status.get_i64("pid").context("serverStatus names no pid")?;
        let version = status.get_str("version").unwrap_or("unknown").to_string();
        Ok((u32::try_from(process)?, format!("version {version}, default cache, writes journaled")))
    }
}
