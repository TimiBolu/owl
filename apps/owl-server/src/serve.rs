//! Serving HTTP with a thread to each connection, so that a request is run
//! by the thread that read it.
//!
//! Database work blocks, so on a runtime shared between connections it has
//! to be handed to another thread, and its answer handed back. A connection
//! with a thread and a runtime of its own has nobody to keep waiting but
//! itself, and HTTP/1 takes its requests one at a time, so the work is done
//! where it is.
//!
//! A thread and its runtime cost a few file descriptors and some memory,
//! idle or not, so only so many connections are given one. The others share
//! the server's runtime and hand their work over as before.

use std::cell::Cell;
use std::future::Future;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

/// The connections given a thread of their own, unless said otherwise.
/// Each takes about four file descriptors, and a process is commonly allowed
/// 1024 of them.
pub const CONNECTION_THREADS: usize = 128;

thread_local! {
    /// Set on a thread that serves one connection and nothing else.
    static OWN_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Run blocking `work`: here when this thread has only its own connection to
/// keep waiting, and otherwise off the async threads. A panic in it is the
/// error either way.
pub(crate) async fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    if OWN_THREAD.get() {
        catch_unwind(AssertUnwindSafe(work)).map_err(|_| "it panicked".to_string())
    } else {
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|error| error.to_string())
    }
}

/// Serve `app` on `listener` until `shutdown` finishes, then wait for the
/// requests under way. At most `threads` connections at a time have a
/// thread of their own.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    threads: usize,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let free = Arc::new(Semaphore::new(threads));
    // Sent once to stop, and closed when the last connection has let go of
    // its receiver.
    let (stop, stopping) = watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut shutdown => break,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                // A connection that died on the way in says nothing about
                // the next. Anything else, running out of descriptors among
                // them, is given a moment to pass.
                if !matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                ) {
                    eprintln!("accept a connection: {error}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                continue;
            }
        };
        // Answers are small; holding one back to batch it only adds latency.
        let _ = stream.set_nodelay(true);
        match free.clone().try_acquire_owned() {
            Ok(permit) => on_own_thread(stream, app.clone(), stopping.clone(), permit),
            Err(_) => {
                tokio::spawn(connection(stream, app.clone(), stopping.clone()));
            }
        }
    }
    drop(listener);
    drop(stopping);
    let _ = stop.send(true);
    stop.closed().await;
    Ok(())
}

/// Serve one connection on a thread started for it. If none can be had, the
/// connection is closed.
fn on_own_thread(
    stream: TcpStream,
    app: Router,
    stopping: watch::Receiver<bool>,
    permit: OwnedSemaphorePermit,
) {
    // The socket leaves the server's runtime to be waited on by its own.
    let Ok(stream) = stream.into_std() else {
        return;
    };
    let started = std::thread::Builder::new()
        .name("owl-http-conn".to_string())
        .spawn(move || {
            let _permit = permit;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                return;
            };
            OWN_THREAD.set(true);
            // The connection is a task of the runtime, not what it blocks
            // on: waking the latter signals the runtime's event file even
            // from its own thread, which cost two system calls a request.
            // The task runs on this thread all the same.
            runtime.block_on(async {
                let serve = async {
                    if let Ok(stream) = TcpStream::from_std(stream) {
                        connection(stream, app, stopping).await;
                    }
                };
                let _ = tokio::spawn(serve).await;
            });
        });
    if let Err(error) = started {
        eprintln!("start a thread for a connection: {error}");
    }
}

async fn connection(stream: TcpStream, app: Router, mut stopping: watch::Receiver<bool>) {
    let served = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app));
    tokio::pin!(served);
    // A connection that fails is the client's to make again.
    tokio::select! {
        _ = served.as_mut() => {}
        // The value waited for is let go of here: it cannot cross an await.
        () = async { let _ = stopping.wait_for(|stop| *stop).await; } => {
            served.as_mut().graceful_shutdown();
            let _ = served.await;
        }
    }
}
