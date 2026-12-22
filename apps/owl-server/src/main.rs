use anyhow::{anyhow, Context, Result};
use clap::Parser;
use owl_db::storage::RustStore;
use owl_db::storage_engine::S3Config;
use owl_server::{
    checkpoint_if_written, router, LeaseGate, ObjectOptions, Objects, Options, PointerSource, Reader, Role, Standby,
    WriterLease,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Serve an Owl database over HTTP.
#[derive(Parser)]
#[command(name = "owl-server", version)]
struct Arguments {
    /// The database file. Created if it does not exist.
    #[arg(long, env = "OWL_DATA", default_value = "owl.db")]
    data: PathBuf,
    /// The address to listen on.
    #[arg(long, env = "OWL_LISTEN", default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
    /// Optional binary wire-protocol TCP address (e.g. 127.0.0.1:7879).
    #[arg(long, env = "OWL_BINARY_LISTEN")]
    binary_listen: Option<SocketAddr>,
    /// Require this bearer token on every request but the health check.
    #[arg(long, env = "OWL_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// The most the database may grow to, in GiB.
    #[arg(long, default_value_t = 64)]
    max_gib: usize,
    /// Hold at most this many documents decoded in memory. Rows beyond it
    /// are kept as their records and decoded when read: less memory,
    /// slower scans. Without it every row stays decoded.
    #[arg(long, env = "OWL_DECODED_DOCUMENTS")]
    decoded_documents: Option<usize>,
    /// Where `POST /v1/backups` writes backups. Without it none are taken.
    #[arg(long, env = "OWL_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    /// Before serving, restore this backup as the database at --data,
    /// which must not exist yet.
    #[arg(long)]
    restore_from: Option<PathBuf>,
    /// Roll back a transaction left untouched for this many seconds.
    #[arg(long, default_value_t = 60)]
    transaction_idle_seconds: u64,
    /// Keep the answer to a write sent with an Idempotency-Key for this
    /// many hours, so that the same key sent again is not a second write.
    #[arg(long, default_value_t = 24)]
    idempotency_hours: u64,
    /// Stop any statement sent to /v1/query once it has run this many
    /// milliseconds. A request may ask for less.
    #[arg(long)]
    query_ms: Option<u64>,
    /// Stop any statement sent to /v1/query once it holds more rows than
    /// this at one time.
    #[arg(long)]
    query_rows: Option<usize>,
    /// The same two for a statement a language model sends through /mcp.
    #[arg(long, default_value_t = 5000)]
    assistant_ms: u64,
    #[arg(long, default_value_t = 100_000)]
    assistant_rows: usize,

    /// Keep the database's parts in this S3 bucket as well as on disk.
    /// The access key and secret are read from AWS_ACCESS_KEY_ID and
    /// AWS_SECRET_ACCESS_KEY.
    #[arg(long, env = "OWL_S3_BUCKET")]
    s3_bucket: Option<String>,
    /// The bucket's region.
    #[arg(long, env = "OWL_S3_REGION", default_value = "us-east-1")]
    s3_region: String,
    /// The host to reach the bucket at, with its port if it has one, for
    /// a server that speaks S3 and is not AWS. The bucket then goes in
    /// the path.
    #[arg(long, env = "OWL_S3_ENDPOINT")]
    s3_endpoint: Option<String>,
    /// Reach --s3-endpoint over plain HTTP, not TLS.
    #[arg(long)]
    s3_insecure: bool,
    /// What every key begins with in the bucket.
    #[arg(long, env = "OWL_S3_PREFIX", default_value = "")]
    s3_prefix: String,
    #[arg(long, env = "AWS_ACCESS_KEY_ID", hide = true, hide_env_values = true)]
    s3_access_key: Option<String>,
    #[arg(long, env = "AWS_SECRET_ACCESS_KEY", hide = true, hide_env_values = true)]
    s3_secret_key: Option<String>,
    /// Keep the database's parts in this directory, one file an object,
    /// as an object store. For a mounted bucket, or to try it out.
    #[arg(long, env = "OWL_OBJECTS_DIR", conflicts_with = "s3_bucket")]
    objects_dir: Option<PathBuf>,
    /// With an object store: serve what was last published there, taking
    /// no writes. --data is where this server keeps its copy.
    #[arg(long)]
    read_only: bool,
    /// With an object store: become the database's writer, starting from
    /// what was last published, in place of the server that was. Any
    /// files of the database at --data are replaced.
    #[arg(long, conflicts_with = "read_only")]
    take_over: bool,
    /// The most the local cache of parts read from the object store may
    /// hold, in MiB.
    #[arg(long, default_value_t = 256)]
    object_cache_mib: u64,
    /// Make a checkpoint this often, in seconds, when anything has been
    /// written since the last. With an object store a checkpoint is when
    /// readers see new data, so this bounds how far behind they can be.
    /// Without it checkpoints are made by size alone.
    #[arg(long, env = "OWL_CHECKPOINT_SECONDS")]
    checkpoint_seconds: Option<u64>,
    /// With --read-only: look for a newer publication this often, in
    /// seconds, and serve it when there is one. Without it the server
    /// shows what was published when it started.
    #[arg(long, env = "OWL_REFRESH_SECONDS")]
    refresh_seconds: Option<u64>,
    /// Serve more databases than the one at --data: each a file
    /// `name.owl` in this directory, under /v1/db/{name}/. One is opened
    /// by the first request for it and closed when left quiet.
    #[arg(long, env = "OWL_DATABASES_DIR")]
    databases_dir: Option<PathBuf>,
    /// Close a database under --databases-dir that no request has touched
    /// for this many seconds.
    #[arg(long, default_value_t = 300)]
    database_idle_seconds: u64,
    /// Keep at most this many of them open. Opening one more closes the
    /// one left quiet longest.
    #[arg(long, default_value_t = 64)]
    open_databases: usize,
    /// Let each of them do at most this many requests at one time.
    #[arg(long)]
    database_requests: Option<usize>,
    /// Let each of them hold at most this much memory in decoded rows,
    /// in MiB.
    #[arg(long)]
    database_memory_mib: Option<usize>,
    /// Let all of them together hold at most this much memory in decoded
    /// rows, in MiB. No one of them is given more, and the quietest are
    /// closed when together they hold more.
    #[arg(long)]
    databases_memory_mib: Option<usize>,
    /// A token for one of them, as name=token. It opens that database and
    /// no other; --token opens them all. May be given more than once.
    #[arg(long = "database-token", value_name = "NAME=TOKEN", hide_env_values = true)]
    database_tokens: Vec<String>,
    /// With an object store, on a writer: keep a lease of this many
    /// seconds on the database, renewed in its pointer a few times in
    /// each. A writer that cannot renew within its lease stops answering,
    /// and one that finds another writer has the database exits. On a
    /// --standby: the least the writer must be silent before it is
    /// replaced, which is otherwise twice the lease the writer keeps.
    #[arg(long, env = "OWL_LEASE_SECONDS")]
    lease_seconds: Option<u64>,
    /// The address clients reach this server at, kept in the pointer
    /// while this server is the writer, for GET /v1/writer on any server
    /// of the database to give out.
    #[arg(long, env = "OWL_ADVERTISE")]
    advertise: Option<String>,
    /// With an object store: serve what was last published, as
    /// --read-only does, and take the database over when its writer has
    /// been silent for twice its lease. Use it with --replicate-wal on
    /// both servers, so that nothing the writer acknowledged is lost.
    #[arg(long, conflicts_with_all = ["take_over", "read_only"])]
    standby: bool,
    /// With an object store: replicate committed WAL frames off-node before
    /// acknowledging durability, and let --read-only replicas catch up live
    /// from WAL chunks between checkpoints.
    #[arg(long, env = "OWL_REPLICATE_WAL")]
    replicate_wal: bool,
}

impl Arguments {
    /// The object store asked for, if one was.
    fn objects(&self) -> Result<Option<ObjectOptions>> {
        let objects = match (&self.s3_bucket, &self.objects_dir) {
            (Some(bucket), _) => {
                let key = |value: &Option<String>, name: &str| {
                    value.clone().ok_or_else(|| anyhow!("--s3-bucket needs {name} in the environment"))
                };
                let mut config = S3Config::aws(
                    bucket,
                    &self.s3_region,
                    &key(&self.s3_access_key, "AWS_ACCESS_KEY_ID")?,
                    &key(&self.s3_secret_key, "AWS_SECRET_ACCESS_KEY")?,
                );
                config.prefix = self.s3_prefix.clone();
                if let Some(endpoint) = &self.s3_endpoint {
                    config.endpoint = endpoint.clone();
                    config.path_style = true;
                }
                if self.s3_insecure && self.s3_endpoint.is_none() {
                    return Err(anyhow!("--s3-insecure is for --s3-endpoint; AWS is reached over TLS"));
                }
                Objects::S3 {
                    config,
                    secure: !self.s3_insecure,
                }
            }
            (None, Some(directory)) => Objects::Directory(directory.clone()),
            (None, None) => {
                if self.read_only || self.take_over || self.standby || self.lease_seconds.is_some() {
                    return Err(anyhow!(
                        "--read-only, --take-over, --standby and --lease-seconds need --s3-bucket or --objects-dir"
                    ));
                }
                return Ok(None);
            }
        };
        Ok(Some(ObjectOptions {
            objects,
            role: match (self.read_only || self.standby, self.take_over) {
                (true, _) => Role::Reader,
                (_, true) => Role::TakeOver,
                _ => Role::Writer,
            },
            cache_bytes: self.object_cache_mib << 20,
        }))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments = Arguments::parse();
    if arguments.token.is_none() && !arguments.listen.ip().is_loopback() {
        return Err(anyhow!(
            "refusing to listen on {} without --token: anyone who can reach it could read and \
             write the database",
            arguments.listen
        ));
    }
    let max_size = arguments
        .max_gib
        .checked_mul(1 << 30)
        .ok_or_else(|| anyhow!("--max-gib is too large"))?;
    let objects = arguments.objects()?;
    if objects.is_some() && arguments.restore_from.is_some() {
        return Err(anyhow!("--restore-from is not for a database kept in an object store"));
    }
    if arguments.refresh_seconds.is_some() && !(arguments.read_only || arguments.standby) {
        return Err(anyhow!("--refresh-seconds is for --read-only or --standby"));
    }
    let gate = LeaseGate::default();
    let advertise = arguments.advertise.clone().unwrap_or_default();
    let mut reader = None;
    let mut lease = None;
    let store = match (&objects, &arguments.restore_from) {
        (Some(objects), _) => {
            let store = match objects.role {
                Role::Reader => {
                    let (mut opened, store) =
                        Reader::open(&arguments.data, max_size, objects).map_err(|error| anyhow!(error))?;
                    if arguments.replicate_wal {
                        let _ = opened.catch_up(&store);
                    }
                    reader = Some(opened);
                    store
                }
                _ => {
                    let (store, filesystem) =
                        owl_server::open_writer(&arguments.data, max_size, objects, arguments.replicate_wal)
                            .map_err(|error| anyhow!(error))?;
                    if let Some(seconds) = arguments.lease_seconds {
                        let held = WriterLease::new(
                            filesystem,
                            &advertise,
                            Duration::from_secs(seconds.max(1)),
                            gate.clone(),
                        );
                        // Before the first request: a writer that cannot
                        // say it is alive does not start as one.
                        held.renew().map_err(|error| anyhow!(error))?;
                        lease = Some(held);
                    }
                    store
                }
            };
            println!(
                "{} {} at commit {}, with its parts in an object store",
                match objects.role {
                    Role::Writer => "writing",
                    Role::TakeOver => "took over",
                    Role::Reader => "reading a publication of",
                },
                arguments.data.display(),
                store.committed_lsn()
            );
            store
        }
        (None, Some(backup)) => {
            let store = RustStore::restore(backup, &arguments.data, max_size)
                .with_context(|| format!("restore {}", backup.display()))?;
            println!(
                "restored {} as {} at commit {}",
                backup.display(),
                arguments.data.display(),
                store.committed_lsn()
            );
            Arc::new(store)
        }
        (None, None) => Arc::new(
            RustStore::new(&arguments.data, max_size)
                .with_context(|| format!("open Owl database {}", arguments.data.display()))?,
        ),
    };
    let more = match &arguments.databases_dir {
        None if !arguments.database_tokens.is_empty() => {
            return Err(anyhow!("--database-token is for the databases of --databases-dir"));
        }
        None => None,
        Some(directory) => {
            let mut tokens = std::collections::HashMap::new();
            for given in &arguments.database_tokens {
                match given.split_once('=') {
                    Some((name, token)) if owl_server::databases::is_name(name) && !token.is_empty() => {
                        tokens.insert(name.to_string(), token.to_string());
                    }
                    _ => return Err(anyhow!("--database-token takes name=token")),
                }
            }
            Some(owl_server::databases::DatabasesOptions {
                directory: directory.clone(),
                max_size_bytes: max_size,
                idle: Duration::from_secs(arguments.database_idle_seconds.max(1)),
                most_open: arguments.open_databases.max(1),
                most_requests: arguments.database_requests,
                decoded_bytes: arguments.database_memory_mib.map(|mib| mib << 20),
                tokens,
                shared_decoded_bytes: arguments.databases_memory_mib.map(|mib| mib << 20),
                // Where the server's own database is kept, so are they.
                objects: objects.as_ref().map(|objects| owl_server::databases::InObjects {
                    options: objects.clone(),
                    replicate_wal: arguments.replicate_wal,
                    taken: arguments.data.file_name().and_then(|name| name.to_str()).map(str::to_string),
                }),
                refresh: arguments.refresh_seconds.map(|seconds| Duration::from_secs(seconds.max(1))),
            })
        }
    };
    let (app, janitor) = router(
        store.clone(),
        Options {
            token: arguments.token,
            transaction_idle: Duration::from_secs(arguments.transaction_idle_seconds.max(1)),
            backup_directory: arguments.backup_dir,
            budget: owl_db::Budget {
                time: arguments.query_ms.map(Duration::from_millis),
                rows: arguments.query_rows,
            },
            assistant_budget: owl_db::Budget {
                time: Some(Duration::from_millis(arguments.assistant_ms.max(1))),
                rows: Some(arguments.assistant_rows.max(1)),
            },
            request_memory: Duration::from_secs(arguments.idempotency_hours.max(1) * 60 * 60),
            lease: gate.clone(),
            pointer: match &objects {
                Some(objects) => Some(PointerSource::new(&arguments.data, objects).map_err(|error| anyhow!(error))?),
                None => None,
            },
        },
    );
    let databases = more.map(|more| owl_server::databases::Databases::new(more, janitor.options()));
    let app = match &databases {
        Some(databases) => {
            tokio::spawn(databases.clone().run());
            app.merge(databases.routes())
        }
        None => app,
    };
    let slot = janitor.store();
    if let Some(bin_addr) = arguments.binary_listen {
        let bound = janitor
            .spawn_binary_listener(bin_addr)
            .with_context(|| format!("binary listen on {bin_addr}"))?;
        println!("owl-server binary wire protocol ready at tcp://{bound}");
    }
    tokio::spawn(janitor.run());
    if let Some(seconds) = arguments.checkpoint_seconds.filter(|_| reader.is_none()) {
        checkpoint_on_a_timer(slot.clone(), seconds);
    }
    if let Some(lease) = lease {
        renew_on_a_timer(lease, gate.clone());
    }
    // Set once a standby has taken the database over, under the lock a
    // refresh holds while it changes the store being served: after it, no
    // publication fetched as a reader replaces the writer's store.
    let taken_over = Arc::new(std::sync::Mutex::new(false));
    if arguments.standby {
        let objects = objects.clone().expect("--standby has an object store");
        let patience = Duration::from_secs(arguments.lease_seconds.unwrap_or(10).max(1) * 2);
        let mut standby = Standby::new(&arguments.data, &objects, patience).map_err(|error| anyhow!(error))?;
        let (slot, gate, taken_over) = (slot.clone(), gate.clone(), taken_over.clone());
        let others = databases.clone();
        let (data, advertise, decoded) = (arguments.data.clone(), advertise.clone(), arguments.decoded_documents);
        let (replicate_wal, checkpoint_seconds) = (arguments.replicate_wal, arguments.checkpoint_seconds);
        let lease_seconds = arguments.lease_seconds.unwrap_or(10).max(1);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs((lease_seconds / 3).max(1)));
            loop {
                tick.tick().await;
                let looked = tokio::task::spawn_blocking(move || {
                    let stopped = standby.writer_stopped(std::time::Instant::now());
                    (standby, stopped)
                })
                .await;
                let Ok((returned, stopped)) = looked else { break };
                standby = returned;
                match stopped {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        eprintln!("standby: {error}");
                        continue;
                    }
                }
                println!("the writer has been silent past its lease: taking the database over");
                let options = owl_server::ObjectOptions { role: Role::TakeOver, ..objects.clone() };
                let (data_now, gate_now, advertise_now) = (data.clone(), gate.clone(), advertise.clone());
                let (slot_now, taken_now, others_now) = (slot.clone(), taken_over.clone(), others.clone());
                let took = tokio::task::spawn_blocking(move || {
                    let (store, filesystem) = owl_server::open_writer(&data_now, max_size, &options, replicate_wal)?;
                    if let Some(budget) = decoded {
                        let _ = store.set_decoded_budget(Some(budget));
                    }
                    let commit = store.committed_lsn();
                    // The database is served for writing before the
                    // pointer gives this server's address: a client sent
                    // here by it is never told the database is a copy.
                    {
                        let mut taken = taken_now.lock().expect("take-over flag");
                        slot_now.replace(store);
                        *taken = true;
                    }
                    // Its other databases are this server's to write
                    // too, each taken over when first asked for.
                    if let Some(others) = &others_now {
                        others.take_over();
                    }
                    let lease =
                        WriterLease::new(filesystem, &advertise_now, Duration::from_secs(lease_seconds), gate_now);
                    // The database is this server's whether or not this
                    // renewal is taken: the timer tries again.
                    if let Err(error) = lease.renew() {
                        eprintln!("renewing the lease after the take-over failed: {error}");
                    }
                    Ok::<_, String>((commit, lease))
                })
                .await;
                match took {
                    Ok(Ok((commit, lease))) => {
                        println!("took over {} at commit {commit}: this server is its writer", data.display());
                        renew_on_a_timer(lease, gate.clone());
                        if let Some(seconds) = checkpoint_seconds {
                            checkpoint_on_a_timer(slot.clone(), seconds);
                        }
                        break;
                    }
                    // Another standby may have been first, or the object
                    // store did not answer. Go on standing by: the
                    // pointer moved if someone took it.
                    Ok(Err(error)) => eprintln!("take-over failed: {error}"),
                    Err(_) => break,
                }
            }
        });
    }
    if let (Some(seconds), Some(mut reader)) = (arguments.refresh_seconds, reader) {
        let decoded = arguments.decoded_documents;
        let slot_for_refresh = slot.clone();
        let taken_for_refresh = taken_over.clone();
        let live_wal = arguments.replicate_wal;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(seconds.max(1)));
            tick.tick().await;
            loop {
                tick.tick().await;
                // A standby that has taken over reads no more: it writes.
                if *taken_for_refresh.lock().expect("take-over flag") {
                    break;
                }
                let current = slot_for_refresh.get();
                let refreshed = tokio::task::spawn_blocking(move || {
                    let outcome = if live_wal {
                        reader.refresh_live(&current)
                    } else {
                        reader.refresh()
                    };
                    (reader, outcome)
                })
                .await;
                let Ok((returned, outcome)) = refreshed else { break };
                reader = returned;
                match outcome {
                    Ok(Some(store)) => {
                        if let Some(budget) = decoded {
                            let _ = store.set_decoded_budget(Some(budget));
                        }
                        let taken = taken_for_refresh.lock().expect("take-over flag");
                        if *taken {
                            break;
                        }
                        println!("now serving publication {}", reader.published());
                        slot_for_refresh.replace(store);
                    }
                    Ok(None) => {}
                    // The publication being served is still served.
                    Err(error) => eprintln!("refresh failed: {error}"),
                }
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(arguments.listen)
        .await
        .with_context(|| format!("listen on {}", arguments.listen))?;
    if let Some(budget) = arguments.decoded_documents {
        store
            .set_decoded_budget(Some(budget))
            .context("apply --decoded-documents")?;
    }
    println!(
        "owl-server is ready at http://{} serving {}",
        listener.local_addr()?,
        arguments.data.display()
    );
    axum::serve(listener, app)
        // Answers are small; holding one back to batch it only adds latency.
        .tcp_nodelay(true)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    if let Some(databases) = &databases {
        databases.close_all().await;
    }
    store.wait_for_maintenance()?;
    Ok(())
}

/// Make a checkpoint every so many seconds, when anything was written.
fn checkpoint_on_a_timer(slot: owl_server::StoreSlot, seconds: u64) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(seconds.max(1)));
        tick.tick().await;
        loop {
            tick.tick().await;
            let store = slot.get();
            // A checkpoint is disk work, and must not hold up requests.
            match tokio::task::spawn_blocking(move || checkpoint_if_written(&store)).await {
                Ok(Err(error)) => eprintln!("timed checkpoint failed: {error}"),
                Ok(Ok(_)) | Err(_) => {}
            }
        }
    });
}

/// Renew a writer's lease three times in each. A writer told that
/// another has the database has nothing left to do: it exits, for
/// whatever runs it to start it again as a standby.
fn renew_on_a_timer(lease: WriterLease, gate: LeaseGate) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval((lease.length() / 3).max(Duration::from_millis(200)));
        tick.tick().await;
        loop {
            tick.tick().await;
            let renewing = lease.clone();
            let renewed = tokio::task::spawn_blocking(move || renewing.renew()).await;
            if gate.lost() {
                eprintln!("another server has taken the database over: this one is stopping");
                std::process::exit(3);
            }
            if let Ok(Err(error)) = renewed {
                eprintln!("{error}");
            }
        }
    });
}
