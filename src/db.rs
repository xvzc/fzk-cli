//! The index database: connection, schema, and shared SQL.

use std::path::Path;

use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;

pub const SCHEMA_VERSION: i64 = 1;

/// Whether the target of link `l` does not exist.
pub const BROKEN_LINK: &str = "\
((l.by_path = 0 AND NOT EXISTS (SELECT 1 FROM file t WHERE t.key = l.target))
 OR (l.by_path = 1 AND NOT EXISTS (SELECT 1 FROM file t WHERE t.path_nfc = l.target)))";

/// Whether note `n` has no wikilinks to or from other notes.
pub const ORPHAN: &str = "\
(n.id NOT IN (SELECT l.src FROM link l
     JOIN file s ON s.id = l.src
     JOIN file t ON t.key = l.target AND t.kind = 0
     WHERE l.by_path = 0 AND s.key <> l.target)
 AND n.key NOT IN (SELECT l.target FROM link l
     JOIN file s ON s.id = l.src AND s.kind = 0
     WHERE l.by_path = 0 AND s.key <> l.target))";

/// Opens the index for writing. Creates `.fzk/`, its `.gitignore`, and the database when
/// they are missing.
#[expect(unused_variables)]
pub fn open(root: &Path) -> Result<Connection> {
    todo!()
}

/// Opens the index for `--no-refresh`. Never creates `.fzk/` or `index.db`, and never
/// changes the index: when it is missing, returns an `Error::Index` that suggests
/// `fzk index`. SQLite may still create its `-wal` and `-shm` files. Do not open with
/// `immutable=1`, which would skip the locking that concurrent indexing needs.
#[expect(unused_variables)]
pub fn open_existing(root: &Path) -> Result<Connection> {
    todo!()
}

/// Whether the index has the current schema version and configuration fingerprint.
#[expect(unused_variables)]
pub fn is_current(conn: &Connection, config: &Config) -> Result<bool> {
    todo!()
}

#[expect(unused_variables)]
pub fn create_tables(conn: &Connection, config: &Config) -> Result<()> {
    todo!()
}

#[expect(unused_variables)]
pub fn create_indexes(conn: &Connection) -> Result<()> {
    todo!()
}
