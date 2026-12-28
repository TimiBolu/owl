//! A client for owl-server.
//!
//! A [`Client`] is cheap to clone and safe to share between tasks. It holds
//! a pool of connections and the number of the last commit it has seen:
//! every call is one HTTP request, or the same one sent again.
//!
//! ```no_run
//! use owl_client::Client;
//! use serde::Deserialize;
//! use serde_json::json;
//!
//! #[derive(Deserialize)]
//! struct Order {
//!     id: String,
//!     total: f64,
//! }
//!
//! # async fn example() -> Result<(), owl_client::Error> {
//! let db = Client::builder("http://127.0.0.1:7878").token("secret").build();
//!
//! let orders: Vec<Order> = db
//!     .query(
//!         "orders.where { .customer == $who && .total >= $least }",
//!         json!({ "who": "c1", "least": 100 }),
//!     )
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! Values belong in parameters. A parameter is never read as OQL, whatever
//! it contains.
//!
//! A statement run on the client is its own commit and is atomic by itself:
//! `update { stock: .stock - 1 }` from two callers takes two off. To make
//! several statements one step, use [`Client::transaction`], which runs a
//! closure and commits what it did, running it again if another commit got
//! there first.
//!
//! Rows are decoded with serde into whatever type the caller names. Naming
//! [`Row`] or [`serde_json::Value`] gives each row as the server sent it,
//! with its fields in the order the statement asked for them.

mod client;
mod error;
mod plain;
pub mod owlgen;
mod queries;
mod transaction;
mod typed;

pub use client::{Builder, Client, Database, QueryOptions, ScriptReport};
pub use error::Error;
pub use queries::{load_queries, Queries};
pub use transaction::Transaction;
pub use typed::{many, one, verify, Checked, Querier, Typed};

/// One result row as the server sent it: field names to values, in the
/// order the statement asked for them.
pub type Row = serde_json::Map<String, serde_json::Value>;
