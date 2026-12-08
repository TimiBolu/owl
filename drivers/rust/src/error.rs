use std::path::PathBuf;

use serde_json::Value;

/// What can go wrong with a call.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The server answered with a failure. The fields are the server's
    /// own, unchanged.
    #[error("owl: {message} ({code})")]
    Server {
        /// The HTTP status of the answer.
        status: u16,
        /// What kind of failure it is: `conflict`, `rejected`,
        /// `parse_error`, `invalid_request`, `read_only`, `over_budget`,
        /// `no_such_transaction`, `stale_replica`, `lease_lapsed`,
        /// `in_use`, `unauthorized`, `not_found` or `internal`.
        code: String,
        /// The server's account of it.
        message: String,
        /// The same failure as data, when it is one of a statement: where
        /// it is and which names do exist.
        problem: Option<Box<Value>>,
    },

    /// No answer came: the server is not there, the connection broke, or
    /// the request ran out of time. A statement or insert outside a
    /// transaction, or a commit, has by then been sent again as often as
    /// [`crate::Builder::write_retries`] allows; it may or may not have
    /// been applied. A query marked read only was sent once. `url` is the
    /// server that did not answer. When another server named a new writer,
    /// a request that writes nothing, or a write with a key, was sent
    /// there instead and this is not returned. A request with no key that
    /// may write was not, and the next request goes there.
    #[error("the Owl server at {url} did not answer: {reason}")]
    Unreachable { url: String, reason: String },

    /// The parameters or documents could not be written as JSON, or the
    /// parameters are not a set of names and values.
    #[error("owl: encode request: {0}")]
    Encode(#[source] serde_json::Error),

    /// The server's answer could not be read into the type asked for.
    #[error("owl: decode response: {0}")]
    Decode(#[source] serde_json::Error),

    /// A commit on a transaction that was already committed or rolled back.
    #[error("owl: the transaction is already over")]
    TransactionOver,

    /// A statement that gives one row at most gave none. From
    /// [`crate::one`] and the functions owlgen writes.
    #[error("owl: the statement gave no row")]
    NoRow,

    /// The queries a program was written for no longer fit the schema of
    /// the server it has reached. Each line names a query and says what
    /// changed. From [`crate::verify`].
    #[error("owl: the queries no longer fit the schema; run owlgen again:\n  {}", .0.join("\n  "))]
    QueriesChanged(Vec<String>),

    /// A named query that the queries file does not hold.
    #[error("owl: there is no query named {0}")]
    UnknownQuery(String),

    /// The queries file could not be read.
    #[error("owl: read {}: {source}", path.display())]
    ReadQueries {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl Error {
    /// Whether this is a commit refused because another commit changed a
    /// document the transaction wrote. Nothing was applied, and running
    /// the transaction again from the start is the remedy.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Error::Server { code, .. } if code == "conflict")
    }

    /// Whether the server has not reached the commit the query asked for
    /// with [`crate::QueryOptions::min_lsn`]: a replica still behind the
    /// writer. Nothing ran. Asking again a moment later, or asking the
    /// writer, is the remedy.
    pub fn is_stale(&self) -> bool {
        matches!(self, Error::Server { code, .. } if code == "stale_replica")
    }

    /// Whether the server could not be reached at all.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Error::Unreachable { .. })
    }

    /// The HTTP status, when the server answered.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Server { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The server's code for the failure. A failure that did not come from
    /// the server has a code of the driver's own: `owl_unreachable`,
    /// `encode_error`, `decode_error`, `transaction_over`, `no_row`,
    /// `queries_changed`, `unknown_query` or `queries_unreadable`.
    pub fn code(&self) -> &str {
        match self {
            Error::Server { code, .. } => code,
            Error::Unreachable { .. } => "owl_unreachable",
            Error::Encode(_) => "encode_error",
            Error::Decode(_) => "decode_error",
            Error::TransactionOver => "transaction_over",
            Error::NoRow => "no_row",
            Error::QueriesChanged(_) => "queries_changed",
            Error::UnknownQuery(_) => "unknown_query",
            Error::ReadQueries { .. } => "queries_unreadable",
        }
    }

    /// The failure as data, when the server gave it so.
    pub fn problem(&self) -> Option<&Value> {
        match self {
            Error::Server { problem, .. } => problem.as_deref(),
            _ => None,
        }
    }

    /// The code of the server's problem for a statement it refused:
    /// `not_unique`, `still_referenced`, `missing_reference`,
    /// `check_failed`, `type_mismatch`, `unknown_name` and the rest. Empty
    /// when the failure is not such a refusal.
    pub fn problem_code(&self) -> &str {
        self.problem().and_then(|problem| problem["code"].as_str()).unwrap_or("")
    }

    /// Whether this is a write refused because a value that must be unique
    /// is already there.
    pub fn is_not_unique(&self) -> bool {
        self.problem_code() == "not_unique"
    }

    /// Whether this is a write refused because it refers to a row that is
    /// not there.
    pub fn is_missing_reference(&self) -> bool {
        self.problem_code() == "missing_reference"
    }

    /// Whether this is a delete refused because other rows still refer to
    /// the row.
    pub fn is_still_referenced(&self) -> bool {
        self.problem_code() == "still_referenced"
    }

    /// Whether this is a write refused by a schema's check.
    pub fn is_check_failed(&self) -> bool {
        self.problem_code() == "check_failed"
    }

    /// Whether a statement that gives one row at most gave none.
    pub fn is_no_row(&self) -> bool {
        matches!(self, Error::NoRow)
    }
}
