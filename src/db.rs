use anyhow::Result;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

pub fn secure_sqlite_files(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::Permissions::from_mode(0o600);
    let _ = std::fs::set_permissions(path, mode.clone());
    let base = path.as_os_str();
    for suffix in ["-wal", "-shm"] {
        let mut sibling = base.to_os_string();
        sibling.push(suffix);
        let sibling_path = Path::new(&sibling);
        if sibling_path.exists() {
            let _ = std::fs::set_permissions(sibling_path, mode.clone());
        }
    }
}

pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

pub fn open_rw(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::storage::create_private_dir(parent)?;
    }
    if !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path);
    }
    let con = Connection::open(path)?;
    con.busy_timeout(BUSY_TIMEOUT)?;
    secure_sqlite_files(path);
    Ok(con)
}

pub fn open_ro(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let con = Connection::open_with_flags(path, flags)?;
    con.busy_timeout(BUSY_TIMEOUT)?;
    Ok(con)
}

pub fn get_meta(con: &Connection, key: &str) -> Result<Option<String>> {
    Ok(con
        .query_row("select value from meta where key=?", [key], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

pub fn set_meta(con: &Connection, key: &str, value: &str) -> Result<()> {
    con.execute("insert or replace into meta values(?,?)", [key, value])?;
    Ok(())
}

pub fn count(con: &Connection, sql: &str) -> Result<i64> {
    Ok(con.query_row(sql, [], |row| row.get(0))?)
}

pub fn table_exists(con: &Connection, name: &str) -> Result<bool> {
    Ok(con
        .query_row("select 1 from sqlite_master where type='table' and name=?", [name], |_| Ok(()))
        .optional()?
        .is_some())
}

pub fn column_names(con: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = con.prepare(&format!("pragma table_info(\"{}\")", table.replace('"', "\"\"")))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

pub fn ensure_columns(con: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    let present = column_names(con, table)?;
    for (column, column_type) in columns {
        if !present.iter().any(|name| name == column) {
            con.execute(&format!("alter table \"{}\" add column {column} {column_type}", table.replace('"', "\"\"")), [])?;
        }
    }
    Ok(())
}

pub fn to_sql(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => match number.as_i64() {
            Some(int) => SqlValue::Integer(int),
            None => number.as_f64().map(SqlValue::Real).unwrap_or(SqlValue::Null),
        },
        Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(crate::pyjson::compact(other)),
    }
}

pub fn ref_to_json(value: ValueRef) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(int) => Value::from(int),
        ValueRef::Real(real) => crate::pyjson::float_value(real),
        ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(blob) => Value::String(hex::encode(blob)),
    }
}

pub fn opt_text(value: ValueRef) -> Option<String> {
    match value {
        ValueRef::Null => None,
        ValueRef::Text(text) => Some(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Integer(int) => Some(int.to_string()),
        ValueRef::Real(real) => Some(crate::pyjson::float_repr(real)),
        ValueRef::Blob(blob) => Some(String::from_utf8_lossy(blob).into_owned()),
    }
}
