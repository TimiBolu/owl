//! OwlDB Binary Wire Protocol v1 (`OWLB`)
//!
//! Length-prefixed little-endian frames over persistent TCP (`TCP_NODELAY`):
//!   Frame: [payload_len: u32 LE][op: u8][body: payload_len - 1 bytes]
//!
//! Request Opcodes:
//!   0x01 AUTH             [token_bytes]
//!   0x02 PREPARE          [oql_utf8]
//!   0x03 EXEC_READ        [stmt_id: u32][n_params: u16][param...]
//!   0x04 EXEC_BATCH_READ  [count: u16]([stmt_id: u32][n_params: u16][param...])*
//!   0x05 EXEC_WRITE       [stmt_id: u32][n_params: u16][param...]
//!   0x06 EXEC_BATCH_WRITE [count: u16]([stmt_id: u32][n_params: u16][param...])*
//!
//! Response Opcodes:
//!   0x80 OK               []
//!   0x81 ERR              [utf8_message]
//!   0x82 PREPARED         [stmt_id: u32]
//!   0x83 ROWS             [rows_json_bytes]
//!   0x84 BATCH_ROWS       [count: u16]([len: u32][rows_json_bytes])*
//!
//! Param Encoding (positional `$p1`, `$p2`, ...):
//!   0x00 Null
//!   0x01 Int64   [i64 LE]
//!   0x02 Float64 [f64 LE]
//!   0x03 Bool    [u8]
//!   0x04 String  [len: u32 LE][utf8_bytes]

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use owl_db::{bind_parameters, parse_oql, OQLQuery, Value};

use crate::{rows_to_json, Server};

const OP_AUTH: u8 = 0x01;
const OP_PREPARE: u8 = 0x02;
const OP_EXEC_READ: u8 = 0x03;
const OP_EXEC_BATCH_READ: u8 = 0x04;
const OP_EXEC_WRITE: u8 = 0x05;
const OP_EXEC_BATCH_WRITE: u8 = 0x06;

const RESP_OK: u8 = 0x80;
const RESP_ERR: u8 = 0x81;
const RESP_PREPARED: u8 = 0x82;
const RESP_ROWS: u8 = 0x83;
const RESP_BATCH_ROWS: u8 = 0x84;

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn spawn_listener(addr: SocketAddr, server: Server) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    std::thread::Builder::new()
        .name("owl-binary-accept".to_string())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let srv = server.clone();
                let _ = std::thread::Builder::new()
                    .name("owl-binary-conn".to_string())
                    .spawn(move || {
                        let _ = handle_conn(stream, srv);
                    });
            }
        })?;
    Ok(local)
}

fn read_u32_le(buf: &[u8], pos: &mut usize) -> Option<u32> {
    if *pos + 4 > buf.len() {
        return None;
    }
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().ok()?);
    *pos += 4;
    Some(v)
}

fn read_u16_le(buf: &[u8], pos: &mut usize) -> Option<u16> {
    if *pos + 2 > buf.len() {
        return None;
    }
    let v = u16::from_le_bytes(buf[*pos..*pos + 2].try_into().ok()?);
    *pos += 2;
    Some(v)
}

fn read_i64_le(buf: &[u8], pos: &mut usize) -> Option<i64> {
    if *pos + 8 > buf.len() {
        return None;
    }
    let v = i64::from_le_bytes(buf[*pos..*pos + 8].try_into().ok()?);
    *pos += 8;
    Some(v)
}

fn read_f64_le(buf: &[u8], pos: &mut usize) -> Option<f64> {
    if *pos + 8 > buf.len() {
        return None;
    }
    let v = f64::from_le_bytes(buf[*pos..*pos + 8].try_into().ok()?);
    *pos += 8;
    Some(v)
}

fn decode_params(buf: &[u8], pos: &mut usize) -> Result<HashMap<String, Value>, String> {
    let n = read_u16_le(buf, pos).ok_or_else(|| "truncated param count".to_string())? as usize;
    let mut params = HashMap::with_capacity(n);
    for i in 0..n {
        if *pos >= buf.len() {
            return Err("truncated param tag".to_string());
        }
        let tag = buf[*pos];
        *pos += 1;
        let val = match tag {
            0 => Value::Null,
            1 => Value::Integer(read_i64_le(buf, pos).ok_or("truncated i64 param")?),
            2 => Value::Float(read_f64_le(buf, pos).ok_or("truncated f64 param")?),
            3 => {
                if *pos >= buf.len() {
                    return Err("truncated bool param".to_string());
                }
                let b = buf[*pos] != 0;
                *pos += 1;
                Value::Boolean(b)
            }
            4 => {
                let slen = read_u32_le(buf, pos).ok_or("truncated string len")? as usize;
                if *pos + slen > buf.len() {
                    return Err("truncated string bytes".to_string());
                }
                let s = std::str::from_utf8(&buf[*pos..*pos + slen])
                    .map_err(|_| "invalid utf8 string param")?
                    .to_string();
                *pos += slen;
                Value::String(s.into())
            }
            _ => return Err(format!("unknown param tag {tag}")),
        };
        params.insert(format!("p{}", i + 1), val);
    }
    Ok(params)
}

fn write_frame<W: Write>(w: &mut W, op: u8, body: &[u8]) -> io::Result<()> {
    let len = (1 + body.len()) as u32;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&[op])?;
    if !body.is_empty() {
        w.write_all(body)?;
    }
    w.flush()
}

fn write_err<W: Write>(w: &mut W, msg: &str) -> io::Result<()> {
    write_frame(w, RESP_ERR, msg.as_bytes())
}

fn handle_conn(stream: TcpStream, server: Server) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, stream.try_clone()?);
    let mut writer = BufWriter::with_capacity(64 * 1024, stream);
    let mut authed = server.options.token.is_none();
    let mut stmts: Vec<OQLQuery> = Vec::with_capacity(32);
    let mut frame_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut out_buf: Vec<u8> = Vec::with_capacity(8192);
    let budget = server.options.budget;

    loop {
        let mut len_bytes = [0u8; 4];
        if let Err(e) = reader.read_exact(&mut len_bytes) {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                return Ok(());
            }
            return Err(e);
        }
        let frame_len = u32::from_le_bytes(len_bytes) as usize;
        if frame_len == 0 || frame_len > MAX_FRAME_BYTES {
            return write_err(&mut writer, "invalid frame length");
        }
        frame_buf.resize(frame_len, 0);
        reader.read_exact(&mut frame_buf)?;
        let op = frame_buf[0];
        let body = &frame_buf[1..];

        if op == OP_AUTH {
            match &server.options.token {
                None => {
                    authed = true;
                    write_frame(&mut writer, RESP_OK, &[])?;
                }
                Some(expected) => {
                    if body == expected.as_bytes() {
                        authed = true;
                        write_frame(&mut writer, RESP_OK, &[])?;
                    } else {
                        write_err(&mut writer, "unauthorized")?;
                    }
                }
            }
            continue;
        }

        if !authed {
            write_err(&mut writer, "authentication required")?;
            continue;
        }

        match op {
            OP_PREPARE => {
                let Ok(text) = std::str::from_utf8(body) else {
                    write_err(&mut writer, "invalid utf8 in PREPARE")?;
                    continue;
                };
                match parse_oql(text) {
                    Ok(parsed) => {
                        let id = stmts.len() as u32;
                        stmts.push(parsed);
                        write_frame(&mut writer, RESP_PREPARED, &id.to_le_bytes())?;
                    }
                    Err(e) => {
                        write_err(&mut writer, &e.to_string())?;
                    }
                }
            }

            OP_EXEC_READ => {
                let mut pos = 0usize;
                let Some(stmt_id) = read_u32_le(body, &mut pos) else {
                    write_err(&mut writer, "missing stmt_id")?;
                    continue;
                };
                let Some(parsed) = stmts.get(stmt_id as usize) else {
                    write_err(&mut writer, "unknown stmt_id")?;
                    continue;
                };
                let params = match decode_params(body, &mut pos) {
                    Ok(p) => p,
                    Err(e) => {
                        write_err(&mut writer, &e)?;
                        continue;
                    }
                };
                let bound = match bind_parameters(parsed, &params) {
                    Ok(b) => b,
                    Err(e) => {
                        write_err(&mut writer, &e.to_string())?;
                        continue;
                    }
                };
                let executor = server.executor();
                match server.read(&executor, &bound, budget) {
                    Ok(rows) => match rows_to_json(&executor, &rows) {
                        Ok(json_rows) => {
                            out_buf.clear();
                            let _ = serde_json::to_writer(&mut out_buf, &json_rows);
                            write_frame(&mut writer, RESP_ROWS, &out_buf)?;
                        }
                        Err(e) => write_err(&mut writer, &e.message)?,
                    },
                    Err(e) => write_err(&mut writer, &e.message)?,
                }
            }

            OP_EXEC_BATCH_READ => {
                let mut pos = 0usize;
                let Some(count) = read_u16_le(body, &mut pos) else {
                    write_err(&mut writer, "missing batch count")?;
                    continue;
                };
                let executor = server.executor();
                out_buf.clear();
                out_buf.extend_from_slice(&count.to_le_bytes());
                let mut err_msg: Option<String> = None;
                let mut item_json: Vec<u8> = Vec::with_capacity(256);

                let mut bound_reads: Vec<OQLQuery> = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let Some(stmt_id) = read_u32_le(body, &mut pos) else {
                        err_msg = Some("missing stmt_id in batch".to_string());
                        break;
                    };
                    let Some(parsed) = stmts.get(stmt_id as usize) else {
                        err_msg = Some("unknown stmt_id in batch".to_string());
                        break;
                    };
                    let params = match decode_params(body, &mut pos) {
                        Ok(p) => p,
                        Err(e) => {
                            err_msg = Some(e);
                            break;
                        }
                    };
                    match bind_parameters(parsed, &params) {
                        Ok(b) => bound_reads.push(b),
                        Err(e) => {
                            err_msg = Some(e.to_string());
                            break;
                        }
                    }
                }
                if err_msg.is_none() {
                    let store = server.store.get();
                    match store.begin_transaction() {
                        Ok(tx_id) => {
                            match store.bind_transaction(tx_id) {
                                Ok(_bound) => {
                                    for b in &bound_reads {
                                        match owl_db::with_budget(budget, || executor.execute_query(b)) {
                                            Ok(rows) => match rows_to_json(&executor, &rows) {
                                                Ok(json_rows) => {
                                                    item_json.clear();
                                                    let _ = serde_json::to_writer(&mut item_json, &json_rows);
                                                    out_buf.extend_from_slice(&(item_json.len() as u32).to_le_bytes());
                                                    out_buf.extend_from_slice(&item_json);
                                                }
                                                Err(e) => {
                                                    err_msg = Some(e.message);
                                                    break;
                                                }
                                            },
                                            Err(e) => {
                                                err_msg = Some(crate::Failure::of_statement(e, &executor).message);
                                                break;
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    err_msg = Some(e.to_string());
                                }
                            }
                            let _ = store.rollback_transaction(tx_id);
                            if err_msg.is_none() {
                                if let Err(e) = server.settled() {
                                    err_msg = Some(e.message);
                                }
                            }
                        }
                        Err(e) => {
                            err_msg = Some(e.to_string());
                        }
                    }
                }
                if let Some(e) = err_msg {
                    write_err(&mut writer, &e)?;
                } else {
                    write_frame(&mut writer, RESP_BATCH_ROWS, &out_buf)?;
                }
            }

            OP_EXEC_WRITE => {
                let mut pos = 0usize;
                let Some(stmt_id) = read_u32_le(body, &mut pos) else {
                    write_err(&mut writer, "missing stmt_id")?;
                    continue;
                };
                let Some(parsed) = stmts.get(stmt_id as usize) else {
                    write_err(&mut writer, "unknown stmt_id")?;
                    continue;
                };
                let params = match decode_params(body, &mut pos) {
                    Ok(p) => p,
                    Err(e) => {
                        write_err(&mut writer, &e)?;
                        continue;
                    }
                };
                let bound = match bind_parameters(parsed, &params) {
                    Ok(b) => b,
                    Err(e) => {
                        write_err(&mut writer, &e.to_string())?;
                        continue;
                    }
                };
                let executor = server.executor();
                let res = server.within(None, || {
                    let rows = owl_db::with_budget(budget, || executor.execute_query(&bound))
                        .map_err(|e| crate::Failure::of_statement(e, &executor))?;
                    rows_to_json(&executor, &rows)
                });
                match res {
                    Ok(json_rows) => {
                        out_buf.clear();
                        let _ = serde_json::to_writer(&mut out_buf, &json_rows);
                        write_frame(&mut writer, RESP_ROWS, &out_buf)?;
                    }
                    Err(e) => write_err(&mut writer, &e.message)?,
                }
            }

            OP_EXEC_BATCH_WRITE => {
                let mut pos = 0usize;
                let Some(count) = read_u16_le(body, &mut pos) else {
                    write_err(&mut writer, "missing batch count")?;
                    continue;
                };
                let mut bound_batch: Vec<OQLQuery> = Vec::with_capacity(count as usize);
                let mut parse_err: Option<String> = None;
                for _ in 0..count {
                    let Some(stmt_id) = read_u32_le(body, &mut pos) else {
                        parse_err = Some("missing stmt_id in write batch".to_string());
                        break;
                    };
                    let Some(parsed) = stmts.get(stmt_id as usize) else {
                        parse_err = Some("unknown stmt_id in write batch".to_string());
                        break;
                    };
                    let params = match decode_params(body, &mut pos) {
                        Ok(p) => p,
                        Err(e) => {
                            parse_err = Some(e);
                            break;
                        }
                    };
                    match bind_parameters(parsed, &params) {
                        Ok(b) => bound_batch.push(b),
                        Err(e) => {
                            parse_err = Some(e.to_string());
                            break;
                        }
                    }
                }
                if let Some(e) = parse_err {
                    write_err(&mut writer, &e)?;
                    continue;
                }
                let executor = server.executor();
                let res = server.within(None, || {
                    for b in &bound_batch {
                        let _ = owl_db::with_budget(budget, || executor.execute_query(b))
                            .map_err(|e| crate::Failure::of_statement(e, &executor))?;
                    }
                    Ok(())
                });
                match res {
                    Ok(()) => write_frame(&mut writer, RESP_OK, &[])?,
                    Err(e) => write_err(&mut writer, &e.message)?,
                }
            }

            _ => {
                write_err(&mut writer, &format!("unknown opcode 0x{op:02x}"))?;
            }
        }
    }
}
