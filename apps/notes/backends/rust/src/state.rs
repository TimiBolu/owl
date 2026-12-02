use std::future::Future;
use std::sync::Arc;

use owl_client::{Client, Queries, Transaction};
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

/// The Owl server: the only way a handler reaches the database. The
/// functions in `notesdb` run the app's named queries on `owl()`, or on
/// the transaction that `transaction` hands to the work.
pub struct Notes {
    owl: Client,
    /// `queries.oql` as it is written, kept only for the route that shows
    /// the page the queries by name. No query is run from it.
    queries: Queries,
}

impl Notes {
    /// The driver: what the functions in `notesdb` run a named query on,
    /// and the way to what is not a named query: health, the catalogue,
    /// backups, bulk inserts and the console.
    pub fn owl(&self) -> &Client {
        &self.owl
    }

    /// The named queries and their text, to show and not to run.
    pub fn queries(&self) -> &Queries {
        &self.queries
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
