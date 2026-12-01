use std::future::Future;
use std::sync::Arc;

use owl_client::{Client, Queries, Transaction};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tower_http::services::ServeDir;

use crate::config::Config;
use crate::error::ApiError;

/// What every handler is given. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    shared: Arc<Shared>,
}

struct Shared {
    config: Config,
    notes: Notes,
    page: ServeDir,
}

impl AppState {
    pub fn new(config: Config) -> Result<Self, owl_client::Error> {
        let notes = Notes {
            owl: Client::builder(&config.owl_url).token(&config.owl_token).build(),
            queries: Queries::load(config.queries_file())?,
        };
        let page = ServeDir::new(config.page_dir());
        Ok(AppState { shared: Arc::new(Shared { config, notes, page }) })
    }

    pub fn config(&self) -> &Config {
        &self.shared.config
    }

    pub fn notes(&self) -> &Notes {
        &self.shared.notes
    }

    /// The service that answers with the built page's files.
    pub fn page(&self) -> ServeDir {
        self.shared.page.clone()
    }
}

/// The Owl server and the app's named queries: the only way a handler
/// reaches the database.
pub struct Notes {
    owl: Client,
    queries: Queries,
}

impl Notes {
    /// The driver, for what is not a named query: health, the catalogue,
    /// backups, bulk inserts and the console.
    pub fn owl(&self) -> &Client {
        &self.owl
    }

    pub fn queries(&self) -> &Queries {
        &self.queries
    }

    /// Run a named query with its parameters, and give its rows.
    pub async fn run<T: DeserializeOwned>(&self, name: &str, params: Value) -> Result<Vec<T>, ApiError> {
        Ok(self.owl.query(self.queries.get(name)?, params).await?)
    }

    /// Run a named query that gives one row or none.
    pub async fn one<T: DeserializeOwned>(&self, name: &str, params: Value) -> Result<Option<T>, ApiError> {
        Ok(self.run(name, params).await?.into_iter().next())
    }

    /// Run a named query inside a transaction.
    pub async fn run_in<T: DeserializeOwned>(
        &self,
        tx: &Transaction,
        name: &str,
        params: Value,
    ) -> Result<Vec<T>, ApiError> {
        Ok(tx.query(self.queries.get(name)?, params).await?)
    }

    /// Run a named query that gives one row or none, inside a transaction.
    pub async fn one_in<T: DeserializeOwned>(
        &self,
        tx: &Transaction,
        name: &str,
        params: Value,
    ) -> Result<Option<T>, ApiError> {
        Ok(self.run_in(tx, name, params).await?.into_iter().next())
    }

    /// Do the work in one transaction. The driver commits it, and does the
    /// whole of it again when the commit loses to someone else's.
    pub async fn transaction<T, F, Fut>(&self, work: F) -> Result<T, ApiError>
    where
        F: FnMut(Transaction) -> Fut,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        self.owl.transaction(work).await
    }
}
