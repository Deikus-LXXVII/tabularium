use crate::db;
use crate::pyjson;
use anyhow::Result;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::Connection;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::Path;

pub fn open_index(root: &Path) -> Result<Connection> {
    let con = db::open_rw(&root.join("index.sqlite"))?;
    con.execute_batch(
        "create table if not exists files(store text, relpath text, size int, mtime_ns int, kept int,
                                          primary key(store, relpath));
         create table if not exists db_state(name text primary key, stamp text, full_at real);
         create table if not exists marks(db text, tbl text, mark, primary key(db, tbl));
         create table if not exists runs(started real, seconds real, stats text);
         create table if not exists db_stats(name text primary key, row_count int, version_count int, updated_at real);
         create table if not exists remote_files(relpath text primary key, remote_path text, size int, uploaded_at real);
         create table if not exists db_sync_coverage(db text primary key, genesis int, dirty int, dirty_reason text, updated_at real);",
    )?;
    Ok(con)
}

pub fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    ZlibDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

pub fn read_row(blob: &[u8]) -> Result<Value> {
    Ok(serde_json::from_slice(&zlib_decompress(blob)?)?)
}

pub fn sync_line(table: &str, key: &str, sha: &str, seen_at: &str, row_json: &str) -> String {
    format!(
        "{{\"tbl\":{},\"key\":{},\"sha\":{},\"seen_at\":{},\"row\":{}}}\n",
        pyjson::ascii_str(table),
        pyjson::ascii_str(key),
        pyjson::ascii_str(sha),
        pyjson::ascii_str(seen_at),
        row_json
    )
}
