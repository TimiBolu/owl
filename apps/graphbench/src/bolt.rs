//! As much of Neo4j's Bolt protocol as the benchmark needs, over a plain
//! socket. The community's Rust client asks the server to reset a connection
//! before each query, and in a transaction sends a query and the request for
//! its rows one after the other: either is a second round trip, which would
//! be half the time of a small read.

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value as Json};
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;

const HELLO: u8 = 0x01;
const RESET: u8 = 0x0F;
const RUN: u8 = 0x10;
const PULL: u8 = 0x3F;
const LOGON: u8 = 0x6A;
const SUCCESS: u8 = 0x70;
const RECORD: u8 = 0x71;
const IGNORED: u8 = 0x7E;
const FAILURE: u8 = 0x7F;

/// A length, in the shortest of the forms its kind has.
fn put_length(into: &mut Vec<u8>, length: usize, tiny: u8, longer: [u8; 3]) {
    match length {
        0..=15 => into.push(tiny | length as u8),
        16..=0xFF => into.extend([longer[0], length as u8]),
        0x100..=0xFFFF => {
            into.push(longer[1]);
            into.extend((length as u16).to_be_bytes());
        }
        _ => {
            into.push(longer[2]);
            into.extend((length as u32).to_be_bytes());
        }
    }
}

fn put_text(into: &mut Vec<u8>, text: &str) {
    put_length(into, text.len(), 0x80, [0xD0, 0xD1, 0xD2]);
    into.extend(text.as_bytes());
}

fn put(into: &mut Vec<u8>, value: &Json) -> Result<()> {
    match value {
        Json::Null => into.push(0xC0),
        Json::Bool(held) => into.push(if *held { 0xC3 } else { 0xC2 }),
        Json::Number(number) => match number.as_i64().context("only whole numbers are sent")? {
            small @ -16..=127 => into.push(small as i8 as u8),
            number => {
                into.push(0xCB);
                into.extend(number.to_be_bytes());
            }
        },
        Json::String(text) => put_text(into, text),
        Json::Array(items) => {
            put_length(into, items.len(), 0x90, [0xD4, 0xD5, 0xD6]);
            for item in items {
                put(into, item)?;
            }
        }
        Json::Object(fields) => {
            put_length(into, fields.len(), 0xA0, [0xD8, 0xD9, 0xDA]);
            for (name, value) in fields {
                put_text(into, name);
                put(into, value)?;
            }
        }
    }
    Ok(())
}

/// The start of `from`, which moves past it.
fn take<'a>(from: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    ensure!(from.len() >= length, "a message ends too soon");
    let (taken, rest) = from.split_at(length);
    *from = rest;
    Ok(taken)
}

fn whole(from: &mut &[u8], bytes: usize) -> Result<usize> {
    Ok(take(from, bytes)?.iter().fold(0, |sum, byte| sum << 8 | usize::from(*byte)))
}

fn get(from: &mut &[u8]) -> Result<Json> {
    let marker = take(from, 1)?[0];
    let low = usize::from(marker & 0x0F);
    let text = |from: &mut &[u8], length| Ok(Json::String(std::str::from_utf8(take(from, length)?)?.to_string()));
    let list = |from: &mut &[u8], length| (0..length).map(|_| get(from)).collect::<Result<_>>().map(Json::Array);
    let map = |from: &mut &[u8], length| {
        let mut fields = Map::new();
        for _ in 0..length {
            let Json::String(name) = get(from)? else { bail!("a field whose name is not text") };
            fields.insert(name, get(from)?);
        }
        Ok(Json::Object(fields))
    };
    match marker {
        0x00..=0x7F | 0xF0..=0xFF => Ok(json!(marker as i8)),
        0x80..=0x8F => text(from, low),
        0x90..=0x9F => list(from, low),
        0xA0..=0xAF => map(from, low),
        0xC0 => Ok(Json::Null),
        0xC1 => Ok(json!(f64::from_be_bytes(take(from, 8)?.try_into()?))),
        0xC2 | 0xC3 => Ok(Json::Bool(marker == 0xC3)),
        0xC8 => Ok(json!(take(from, 1)?[0] as i8)),
        0xC9 => Ok(json!(i16::from_be_bytes(take(from, 2)?.try_into()?))),
        0xCA => Ok(json!(i32::from_be_bytes(take(from, 4)?.try_into()?))),
        0xCB => Ok(json!(i64::from_be_bytes(take(from, 8)?.try_into()?))),
        0xD0..=0xD2 => {
            let length = whole(from, 1 << (marker - 0xD0))?;
            text(from, length)
        }
        0xD4..=0xD6 => {
            let length = whole(from, 1 << (marker - 0xD4))?;
            list(from, length)
        }
        0xD8..=0xDA => {
            let length = whole(from, 1 << (marker - 0xD8))?;
            map(from, length)
        }
        other => bail!("a value of kind {other:#x}, which is not read here"),
    }
}

/// Add a message to `into`, in chunks, with an empty one to end it.
fn put_message(into: &mut Vec<u8>, kind: u8, parts: &[Json]) -> Result<()> {
    let mut message = vec![0xB0 | parts.len() as u8, kind];
    for part in parts {
        put(&mut message, part)?;
    }
    for chunk in message.chunks(0xFFFF) {
        into.extend((chunk.len() as u16).to_be_bytes());
        into.extend(chunk);
    }
    into.extend([0, 0]);
    Ok(())
}

pub struct Bolt {
    stream: BufReader<TcpStream>,
}

/// The rows of an answer, not decoded yet.
pub struct Answer {
    names: Vec<u8>,
    records: Vec<Vec<u8>>,
}

impl Bolt {
    pub fn connect(address: &str) -> Result<Self> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        // Version 5.4 or, of the four offers, nothing else.
        stream.write_all(&[0x60, 0x60, 0xB0, 0x17, 0, 0, 4, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])?;
        let mut version = [0; 4];
        stream.read_exact(&mut version)?;
        ensure!(version == [0, 0, 4, 5], "Neo4j offers Bolt {version:?}, not 5.4");
        let mut bolt = Self { stream: BufReader::with_capacity(1 << 16, stream) };
        let mut hello = Vec::new();
        put_message(&mut hello, HELLO, &[json!({ "user_agent": "bench/1", "bolt_agent": { "product": "bench/1" } })])?;
        put_message(&mut hello, LOGON, &[json!({ "scheme": "none" })])?;
        bolt.stream.get_mut().write_all(&hello)?;
        bolt.succeeded()?;
        bolt.succeeded()?;
        Ok(bolt)
    }

    fn message(&mut self) -> Result<Vec<u8>> {
        let mut message = Vec::new();
        loop {
            let mut length = [0; 2];
            self.stream.read_exact(&mut length)?;
            match usize::from(u16::from_be_bytes(length)) {
                // Between messages, an empty chunk only keeps the line open.
                0 if message.is_empty() => {}
                0 => return Ok(message),
                length => {
                    let from = message.len();
                    message.resize(from + length, 0);
                    self.stream.read_exact(&mut message[from..])?;
                }
            }
        }
    }

    /// Read what must be a success, and give what it holds.
    fn succeeded(&mut self) -> Result<Vec<u8>> {
        let mut message = self.message()?;
        ensure!(message.len() > 2, "an empty message");
        let holds = message.split_off(2);
        match message[1] {
            SUCCESS => Ok(holds),
            FAILURE => bail!("Neo4j refused: {}", get(&mut holds.as_slice())?),
            other => bail!("a message of kind {other:#x} where a success was expected"),
        }
    }

    /// Make the connection usable again after an error.
    pub fn reset(&mut self) -> Result<()> {
        let mut sent = Vec::new();
        put_message(&mut sent, RESET, &[])?;
        self.stream.get_mut().write_all(&sent)?;
        // What was sent after the message that failed is answered as ignored.
        loop {
            match self.message()?.get(1) {
                Some(&IGNORED) => {}
                Some(&SUCCESS) => return Ok(()),
                other => bail!("a message of kind {other:?} in answer to a reset"),
            }
        }
    }

    /// Run a query in a transaction of its own and wait for all its rows. The
    /// query and the request for its rows go together. After an error the
    /// connection is of no use until it is reset.
    pub fn run(&mut self, cypher: &str, parameters: &Json, writes: bool) -> Result<Answer> {
        let mut sent = Vec::with_capacity(512);
        let mode = if writes { "w" } else { "r" };
        put_message(&mut sent, RUN, &[json!(cypher), parameters.clone(), json!({ "mode": mode, "db": "neo4j" })])?;
        put_message(&mut sent, PULL, &[json!({ "n": -1 })])?;
        self.stream.get_mut().write_all(&sent)?;
        let names = self.succeeded()?;
        let mut records = Vec::new();
        loop {
            let message = self.message()?;
            match message.get(1) {
                Some(&RECORD) => records.push(message),
                Some(&SUCCESS) => return Ok(Answer { names, records }),
                Some(&FAILURE) => bail!("Neo4j refused: {}", get(&mut &message[2..])?),
                other => bail!("a message of kind {other:?} among the rows"),
            }
        }
    }
}

impl Answer {
    pub fn rows(&self) -> Result<Vec<Json>> {
        let held = get(&mut self.names.as_slice())?;
        let names = held["fields"].as_array().context("an answer without field names")?;
        self.records
            .iter()
            .map(|record| {
                let Json::Array(values) = get(&mut &record[2..])? else { bail!("a row that is not a list") };
                let name = |name: &Json| name.as_str().unwrap_or_default().to_string();
                Ok(Json::Object(names.iter().map(name).zip(values).collect()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_read_back_as_it_was_written() {
        let many: Vec<i64> = (0..70_000).collect();
        let long = "é".repeat(40_000);
        for value in [
            json!(null),
            json!([true, false, 0, 127, 128, -16, -17, -128, 32_768, i64::MAX, i64::MIN]),
            json!({ "short": "Ada", "sixteen": "x".repeat(16), "300": "y".repeat(300), "long": long }),
            json!(many),
            json!({ "rows": [[1, "a", []], [2, "b", {}]] }),
        ] {
            let mut bytes = Vec::new();
            put(&mut bytes, &value).unwrap();
            let mut left = bytes.as_slice();
            assert_eq!(get(&mut left).unwrap(), value);
            assert!(left.is_empty());
        }
        assert!(get(&mut [0xD0, 5, b'a'].as_slice()).is_err());
    }
}
