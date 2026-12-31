//! Times queries as an application would see them: over localhost, against a
//! running `owl-server` and a running PostgreSQL, with one client.
//!
//! Four figures for a query. Owl by HTTP, as its drivers ask; Owl by its
//! binary protocol, prepared; PostgreSQL, prepared, answering one JSON array
//! as Owl does; and PostgreSQL, prepared, answering rows the client does not
//! decode, which is the least it can cost.

use crate::engines::{first_difference, Postgres};
use anyhow::{anyhow, bail, Result};
use serde_json::Value as Json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Case<'a> {
    pub name: &'a str,
    pub oql: &'a str,
    pub sql: &'a str,
}

/// The server, stopped when this is dropped.
pub struct Server {
    pub(crate) process: Child,
    pub http: String,
    pub binary: std::net::SocketAddr,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn free_address() -> Result<std::net::SocketAddr> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?)
}

/// Start the `owl-server` built beside this program on the database at `data`.
pub fn serve(data: &Path) -> Result<Server> {
    let program = std::env::current_exe()?.with_file_name("owl-server");
    if !program.exists() {
        bail!("build the server first: cargo build --release -p owl-server");
    }
    let (http, binary) = (free_address()?, free_address()?);
    let process = Command::new(program)
        .arg("--data")
        .arg(data)
        .args(["--listen", &http.to_string(), "--binary-listen", &binary.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let server = Server { process, http: format!("http://{http}"), binary };
    let deadline = Instant::now() + Duration::from_secs(120);
    while TcpStream::connect(http).is_err() || TcpStream::connect(binary).is_err() {
        if Instant::now() > deadline {
            bail!("owl-server did not come up");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(server)
}

/// A parameter as the binary protocol carries it.
pub enum Param<'a> {
    Text(&'a str),
    Whole(i64),
}

fn put_statement(body: &mut Vec<u8>, statement: u32, params: &[Param]) {
    body.extend_from_slice(&statement.to_le_bytes());
    body.extend_from_slice(&(params.len() as u16).to_le_bytes());
    for param in params {
        match param {
            Param::Whole(number) => {
                body.push(1);
                body.extend_from_slice(&number.to_le_bytes());
            }
            Param::Text(text) => {
                body.push(4);
                body.extend_from_slice(&(text.len() as u32).to_le_bytes());
                body.extend_from_slice(text.as_bytes());
            }
        }
    }
}

/// A connection speaking Owl's binary protocol.
pub struct Binary(pub TcpStream);

impl Binary {
    fn ask(&mut self, op: u8, body: &[u8]) -> Result<(u8, Vec<u8>)> {
        let mut frame = Vec::with_capacity(5 + body.len());
        frame.extend_from_slice(&(1 + body.len() as u32).to_le_bytes());
        frame.push(op);
        frame.extend_from_slice(body);
        self.0.write_all(&frame)?;
        let mut header = [0; 5];
        self.0.read_exact(&mut header)?;
        let length = u32::from_le_bytes(header[..4].try_into()?) as usize;
        let mut answer = vec![0; length - 1];
        self.0.read_exact(&mut answer)?;
        if header[4] == 0x81 {
            bail!("{}", String::from_utf8_lossy(&answer));
        }
        Ok((header[4], answer))
    }

    pub fn prepare(&mut self, oql: &str) -> Result<u32> {
        let (_, answer) = self.ask(0x02, oql.as_bytes())?;
        Ok(u32::from_le_bytes(answer[..4].try_into()?))
    }

    /// Run a statement with parameters that are strings, and leave the
    /// answer as it arrived.
    pub fn send(&mut self, op: u8, statement: u32, params: &[&str]) -> Result<Vec<u8>> {
        let params: Vec<Param> = params.iter().map(|param| Param::Text(param)).collect();
        let mut body = Vec::new();
        put_statement(&mut body, statement, &params);
        Ok(self.ask(op, &body)?.1)
    }

    /// Run a statement that writes, as a commit of its own.
    pub fn write(&mut self, statement: u32, params: &[Param]) -> Result<()> {
        let mut body = Vec::new();
        put_statement(&mut body, statement, params);
        self.ask(0x05, &body).map(|_| ())
    }

    /// Run several statements that write, as one commit.
    pub fn write_together(&mut self, statements: &[(u32, Vec<Param>)]) -> Result<()> {
        let mut body = u16::try_from(statements.len())?.to_le_bytes().to_vec();
        for (statement, params) in statements {
            put_statement(&mut body, *statement, params);
        }
        self.ask(0x07, &body).map(|_| ())
    }

    fn run(&mut self, statement: u32) -> Result<Vec<Json>> {
        let mut body = statement.to_le_bytes().to_vec();
        body.extend_from_slice(&0u16.to_le_bytes());
        let (_, answer) = self.ask(0x03, &body)?;
        Ok(serde_json::from_slice(&answer)?)
    }
}

/// The server writes an instant as `..+00:00` where the text the other
/// engine holds ends in `Z`. They are the same instant.
pub(crate) fn with_zulu(value: &mut Json) {
    match value {
        Json::String(text) => {
            let instant = text.len() >= 25 && text.as_bytes()[10] == b'T';
            if let Some(start) = text.strip_suffix("+00:00").filter(|_| instant) {
                *text = format!("{start}Z");
            }
        }
        Json::Array(items) => items.iter_mut().for_each(with_zulu),
        Json::Object(fields) => fields.values_mut().for_each(with_zulu),
        _ => {}
    }
}

/// The median of `samples` timed runs after one untimed, in milliseconds.
fn median(samples: usize, mut run: impl FnMut() -> Result<()>) -> Result<f64> {
    run()?;
    let mut timings = Vec::with_capacity(samples);
    for _ in 0..samples.max(1) {
        let started = Instant::now();
        run()?;
        timings.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    timings.sort_by(f64::total_cmp);
    Ok(timings[timings.len() / 2])
}

/// Serve the database at `data` and time each case on it and on `postgres`,
/// which already holds the same rows.
pub fn measure(data: &Path, postgres: &Postgres, cases: &[Case], samples: usize) -> Result<()> {
    let server = serve(data)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let http = owl_client::Client::builder(&server.http).build();
    let stream = TcpStream::connect(server.binary)?;
    stream.set_nodelay(true)?;
    let mut binary = Binary(stream);

    println!("PostgreSQL: {}\n", postgres.settings()?);
    println!(
        "{:<34} {:>9} {:>9} {:>9} {:>9} {:>7}",
        "query", "Owl HTTP", "Owl bin", "PG json", "PG rows", "ratio"
    );
    let (mut slower, mut failed) = (0, 0);
    let mut totals = [0.0; 4];
    for case in cases {
        let outcome = (|| -> Result<[f64; 4]> {
            let ask_http = || -> Result<Vec<Json>> {
                Ok(runtime.block_on(http.query::<Json>(case.oql, serde_json::json!({})))?)
            };
            let statement = binary.prepare(case.oql)?;
            let prepared = postgres.prepare(case.sql)?;
            // Time nothing that answers differently.
            let expected = postgres.run_json(&prepared)?;
            for (how, mut answer) in [("HTTP", ask_http()?), ("binary", binary.run(statement)?)] {
                answer.iter_mut().for_each(with_zulu);
                if let Some(difference) = first_difference(&answer, &expected) {
                    return Err(anyhow!("by {how}: {}", difference.replace("SQLite", "PostgreSQL")));
                }
            }
            Ok([
                median(samples, || ask_http().map(|_| ()))?,
                median(samples, || binary.run(statement).map(|_| ()))?,
                median(samples, || postgres.run_json(&prepared).map(|_| ()))?,
                median(samples, || postgres.run_rows(&prepared))?,
            ])
        })();
        match outcome {
            Ok(times) => {
                // Against whichever way PostgreSQL answered sooner.
                let ratio = times[1] / times[2].min(times[3]).max(1e-6);
                slower += usize::from((ratio * 10.0).round() > 10.0);
                totals.iter_mut().zip(times).for_each(|(total, time)| *total += time);
                println!(
                    "{:<34} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {ratio:>6.1}x",
                    case.name, times[0], times[1], times[2], times[3]
                );
            }
            Err(problem) => {
                failed += 1;
                println!("{:<34} FAILED {problem:#}", case.name);
            }
        }
    }
    println!(
        "\n{:<34} {:>9.1} {:>9.1} {:>9.1} {:>9.1}",
        "total", totals[0], totals[1], totals[2], totals[3]
    );
    println!("Owl's binary protocol is slower than PostgreSQL on {slower} of {}.", cases.len() - failed);
    if failed > 0 {
        bail!("{failed} queries failed");
    }
    Ok(())
}
