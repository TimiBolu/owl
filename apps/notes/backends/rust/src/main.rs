//! The notes backend in Rust, on axum.
//!
//! It keeps nothing itself: every request becomes one or more of the named
//! queries in `apps/notes/queries.oql`, sent to an Owl server through the
//! Owl driver with their values as parameters. The routes are the same in
//! all four backends; `apps/notes/README.md` lists them.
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
mod routes;
mod state;
mod static_files;

use config::Config;
use state::AppState;

pub const BACKEND: &str = "rust";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env();
    let address = format!("127.0.0.1:{}", config.port);
    let owl_url = config.owl_url.clone();
    let state = AppState::new(config)?;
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
