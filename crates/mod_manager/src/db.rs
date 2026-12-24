use crate::error::{Error, Result};
use rusqlite::{Connection, types::Value};
use std::path::Path;

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path, readonly: bool) -> Result<Self> {
        crate::fs::reject_links(path)?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sibling = path.as_os_str().to_os_string();
            sibling.push(suffix);
            crate::fs::reject_links(Path::new(&sibling))?;
        }
        let conn = Connection::open(path)?;
        conn.busy_handler(Some(|attempt| {
            if attempt >= 1000 {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            true
        }))?;
        conn.execute_batch("PRAGMA foreign_keys=ON")?;
        if readonly {
            conn.execute_batch("PRAGMA query_only=ON")?;
        }
        Ok(Self { conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn into_connection(self) -> Connection {
        self.conn
    }

    /// Commits on Ok, rolls back on Err.
    pub fn transaction<T>(
        &mut self,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self.conn.transaction()?;
        let value = body(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Like `transaction`, but takes the write lock up front (`BEGIN IMMEDIATE`).
    pub fn immediate<T>(
        &mut self,
        body: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let value = body(&tx)?;
        tx.commit()?;
        Ok(value)
    }
}

/// Native writers open with this: inside `Db::immediate` the transaction already exists.
pub fn begin_immediate(conn: &Connection) -> Result<()> {
    if conn.is_autocommit() {
        conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    Ok(())
}

/// Generic `SELECT *` reader; typed readers replace it per table.
pub fn records(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<serde_json::Value>> {
    let mut statement = conn.prepare(sql)?;
    let names: Vec<_> = statement
        .column_names()
        .iter()
        .map(|name| name.to_string())
        .collect();
    let mut rows = statement.query(params)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let mut fields = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get::<_, Value>(index)? {
                Value::Null => serde_json::Value::Null,
                Value::Integer(v) => serde_json::json!(v),
                Value::Real(v) => serde_json::json!(v),
                Value::Text(v) => serde_json::json!(v),
                Value::Blob(_) => {
                    return Err(Error::invalid("Unexpected binary library metadata."));
                }
            };
            fields.insert(name.clone(), value);
        }
        result.push(serde_json::Value::Object(fields));
    }
    Ok(result)
}
