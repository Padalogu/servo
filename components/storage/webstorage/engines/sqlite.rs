/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::PathBuf;
use std::sync::Arc;

use log::error;
use rusqlite::Connection;
use servo_base::threadpool::ThreadPool;

use crate::shared::{DB_IN_MEMORY_INIT_PRAGMAS, DB_IN_MEMORY_PRAGMAS, DB_INIT_PRAGMAS, DB_PRAGMAS};
use crate::webstorage::OriginEntry;
use crate::webstorage::engines::WebStorageEngine;

pub struct SqliteEngine {
    connection: Connection,
    is_persistent: bool,
}

impl SqliteEngine {
    pub fn new(db_dir: &Option<PathBuf>, _pool: Arc<ThreadPool>) -> rusqlite::Result<Self> {
        let is_persistent = db_dir.is_some();
        let connection = match db_dir {
            Some(path) => {
                let path = path.join("webstorage.sqlite");
                Self::init_db(Some(&path))?
            },
            None => Self::init_db(None)?,
        };
        Ok(SqliteEngine {
            connection,
            is_persistent,
        })
    }

    pub fn init_db(db_path: Option<&PathBuf>) -> rusqlite::Result<Connection> {
        let connection = if let Some(path) = db_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let conn = Connection::open(path)?;
            for pragma in DB_INIT_PRAGMAS.iter() {
                let _ = conn.execute(pragma, []);
            }
            for pragma in DB_PRAGMAS.iter() {
                let _ = conn.execute(pragma, []);
            }
            conn
        } else {
            // TODO We probably don't need an in memory implementation at all.
            // WebStorageEnvironment already keeps all key value pairs in memory via its data field.
            // A future refactoring could avoid creating a WebStorageEngine entirely when config_dir is None.
            let conn = Connection::open_in_memory()?;
            for pragma in DB_IN_MEMORY_INIT_PRAGMAS.iter() {
                let _ = conn.execute(pragma, []);
            }
            for pragma in DB_IN_MEMORY_PRAGMAS.iter() {
                let _ = conn.execute(pragma, []);
            }
            conn
        };
        connection.execute("CREATE TABLE IF NOT EXISTS data (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT, value TEXT);", [])?;
        connection.execute(
            "CREATE INDEX IF NOT EXISTS idx_data_key ON data(key);",
            [],
        )?;
        Ok(connection)
    }
}

impl WebStorageEngine for SqliteEngine {
    type Error = rusqlite::Error;

    fn load(&self) -> Result<OriginEntry, Self::Error> {
        let mut stmt = self.connection.prepare("SELECT key, value FROM data;")?;
        let rows = stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((key, value))
        })?;

        let mut map = OriginEntry::default();
        for row in rows {
            let (key, value) = row?;
            map.insert(key, value);
        }
        Ok(map)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        if !self.is_persistent {
            return Ok(());
        }
        let mut stmt = self.connection.prepare_cached("DELETE FROM data;")?;
        stmt.execute([])?;
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), Self::Error> {
        if !self.is_persistent {
            return Ok(());
        }
        let mut stmt = self
            .connection
            .prepare_cached("DELETE FROM data WHERE key = ?;")?;
        stmt.execute([key])?;
        Ok(())
    }

    fn insert_new(&mut self, key: &str, value: &str) -> Result<(), Self::Error> {
        if !self.is_persistent {
            return Ok(());
        }
        let mut stmt = self
            .connection
            .prepare_cached("INSERT INTO data (key, value) VALUES (?, ?)")?;
        stmt.execute([key, value])?;
        Ok(())
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), Self::Error> {
        if !self.is_persistent {
            return Ok(());
        }
        // update or insert
        //
        // TODO: Replace this with an UPSERT once the schema guarantees a
        // UNIQUE/PRIMARY KEY constraint on `key`.
        let rows = {
            let mut update = self
                .connection
                .prepare_cached("UPDATE data SET value = ? WHERE key = ?")?;
            update.execute([value, key])?
        };
        if rows == 0 {
            let mut insert = self
                .connection
                .prepare_cached("INSERT INTO data (key, value) VALUES (?, ?)")?;
            insert.execute([key, value])?;
        }
        Ok(())
    }

    fn save(&mut self, data: &OriginEntry) {
        if !self.is_persistent {
            return;
        }
        fn save_inner(conn: &mut Connection, data: &OriginEntry) -> rusqlite::Result<()> {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM data;", [])?;
            let mut stmt = tx.prepare("INSERT INTO data (key, value) VALUES (?, ?);")?;
            for (key, value) in data.inner() {
                stmt.execute(rusqlite::params![key, value])?;
            }
            drop(stmt);
            tx.commit()?;
            Ok(())
        }
        if let Err(e) = save_inner(&mut self.connection, data) {
            error!("localstorage save error: {:?}", e);
        }
    }
}
