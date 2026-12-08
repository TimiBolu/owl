use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::client::Sent;
use crate::{Client, Error, QueryOptions};

/// An open transaction. What it writes is seen by nobody else until it
/// commits.
///
/// It is a handle and can be cloned, so that it can be moved into an async
/// block. The clones are one transaction; run its statements one at a time.
#[derive(Clone, Debug)]
pub struct Transaction {
    client: Client,
    id: u64,
    over: Arc<AtomicBool>,
}

impl Transaction {
    pub(crate) fn new(client: Client, id: u64) -> Self {
        Transaction { client, id, over: Arc::new(AtomicBool::new(false)) }
    }

    /// The server's number for this transaction.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Run one statement inside the transaction. See [`Client::query`].
    pub async fn query<T: DeserializeOwned>(&self, text: &str, params: impl Serialize) -> Result<Vec<T>, Error> {
        self.client.run_query(Some(self.id), text, params, QueryOptions::default()).await
    }

    /// Run one statement inside the transaction, within limits. See
    /// [`Client::query_with`].
    pub async fn query_with<T: DeserializeOwned>(
        &self,
        text: &str,
        params: impl Serialize,
        options: QueryOptions,
    ) -> Result<Vec<T>, Error> {
        self.client.run_query(Some(self.id), text, params, options).await
    }

    /// Add documents inside the transaction. See [`Client::insert`].
    pub async fn insert(&self, collection: &str, documents: impl Serialize) -> Result<Vec<String>, Error> {
        self.client.run_insert(Some(self.id), collection, documents).await
    }

    /// Apply everything the transaction wrote, or nothing. Either way the
    /// transaction is over. If [`Error::is_conflict`] holds for the error,
    /// run the work again in a new transaction.
    ///
    /// A commit to which no answer came is sent again, as
    /// [`crate::Builder::write_retries`] describes, and is made once
    /// however often it arrives. If it is then answered
    /// `no_such_transaction`, the commit was not made and nothing was
    /// applied: the server had already let the transaction go. The remedy
    /// is the same, to run the work again in a new transaction.
    pub async fn commit(&self) -> Result<(), Error> {
        self.commit_once().await.0
    }

    /// The commit, and whether it was sent more than once.
    pub(crate) async fn commit_once(&self) -> (Result<(), Error>, bool) {
        if self.over.swap(true, Ordering::SeqCst) {
            return (Err(Error::TransactionOver), false);
        }
        let path = format!("/v1/transactions/{}/commit", self.id);
        let (answer, resent) = self.client.call_keyed::<Value>(&path, json!({}), Sent::HELD).await;
        (answer.map(|answer| self.client.note_lsn(answer["lsn"].as_u64())), resent)
    }

    /// Abandon the transaction. After a commit, or a second time, it does
    /// nothing.
    pub async fn rollback(&self) -> Result<(), Error> {
        if self.over.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let path = format!("/v1/transactions/{}/rollback", self.id);
        self.client.held::<Value>(Method::POST, &path, json!({})).await.map(|_| ())
    }
}
