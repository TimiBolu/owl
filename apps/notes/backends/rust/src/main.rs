//! The notes backend in Rust, on axum.
//!
//! It keeps nothing itself: every request becomes one or more of the named
//! queries in `apps/notes/queries.oql`, sent to an Owl server through the
//! Owl driver with their values as parameters. Each query is a function
//! in `notesdb.rs`, written by owlgen from that file. The routes are the
//! same in all four backends; `apps/notes/README.md` lists them.
//!
//! It talks to Owl over the network on purpose, as the other three do,
//! though a Rust program could link Owl in.
//!
//! Run it with `cargo run -p notes-rust`. It reads `PORT` (8714),
//! `OWL_URL`, `OWL_TOKEN` and `NOTES_APP` from the environment; see
//! `config.rs`.

mod config;
mod embedding;
mod error;
mod extract;
mod ids;
mod input;
mod notesdb;
#[cfg(test)]
mod notesdb_tests;
mod routes;
mod state;
mod static_files;

use std::time::Duration;

use config::Config;
use state::AppState;

pub const BACKEND: &str = "rust";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env();
    let address = format!("127.0.0.1:{}", config.port);
    let owl_url = config.owl_url.clone();
    let state = AppState::new(config)?;
    // Ask Owl whether the queries still fit its schema, and say so now if
    // they do not: a field renamed in the schema is then read in this log,
    // and not found by whoever makes the first request that needs it. The
    // backend starts all the same, and without Owl there is no one to ask.
    let unchecked = match tokio::time::timeout(Duration::from_secs(10), notesdb::verify(state.notes().owl())).await {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(_) => Some("Owl did not answer in ten seconds".to_string()),
    };
    if let Some(why) = unchecked {
        eprintln!("notes ({BACKEND}): the queries were not checked against Owl's schema: {why}");
    }
    let listener = tokio::net::TcpListener::bind(&address).await?;
    println!("notes ({BACKEND}) on http://{address}, asking Owl at {owl_url}");
    axum::serve(listener, routes::router(state)).with_graceful_shutdown(stop_asked_for()).await?;
    Ok(())
}

/// Ends when the process is told to stop, so that requests under way are
/// answered first.
async fn stop_asked_for() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a handler for the terminate signal can be set");
        tokio::select! {
            _ = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}
