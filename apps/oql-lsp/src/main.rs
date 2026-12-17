//! `oql-lsp`: a language server for OQL, spoken over standard input and output.
//!
//! It gives an editor diagnostics from the engine's own checks, semantic
//! highlighting, hover, completion, an outline, and, as inlay hints, the
//! shape of the rows each query gives.

mod analysis;
mod format;
mod lex;
mod server;

use serde_json::Value;
use std::io::{BufRead, Read as _, Write};

fn read_message(input: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if input.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    input.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write_message(output: &mut impl Write, message: &Value) {
    let body = message.to_string();
    let _ = write!(output, "Content-Length: {}\r\n\r\n{}", body.len(), body);
    let _ = output.flush();
}

/// `oql-lsp format [--check] FILE...`: lay out files, or `-` for standard input.
fn format_command(arguments: &[String]) -> i32 {
    let check = arguments.iter().any(|a| a == "--check");
    let files: Vec<&String> = arguments.iter().filter(|a| *a != "--check").collect();
    if files.is_empty() {
        eprintln!("usage: oql-lsp format [--check] FILE... (or - for standard input)");
        return 2;
    }
    let mut unformatted = 0;
    for file in files {
        if file == "-" {
            let mut source = String::new();
            let _ = std::io::stdin().read_to_string(&mut source);
            print!("{}", format::format_file(&source));
            continue;
        }
        let source = match std::fs::read_to_string(file) {
            Ok(source) => source,
            Err(error) => {
                eprintln!("{file}: {error}");
                return 2;
            }
        };
        let formatted = format::format_file(&source);
        if formatted == source {
            continue;
        }
        unformatted += 1;
        if check {
            println!("{file}");
        } else if let Err(error) = std::fs::write(file, formatted) {
            eprintln!("{file}: {error}");
            return 2;
        }
    }
    i32::from(check && unformatted > 0)
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.first().is_some_and(|a| a == "format") {
        std::process::exit(format_command(&arguments[1..]));
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    let mut server = server::Server::default();
    while let Some(message) = read_message(&mut input) {
        let (replies, exit) = server.handle(&message);
        for reply in replies {
            write_message(&mut output, &reply);
        }
        if exit {
            break;
        }
    }
}
