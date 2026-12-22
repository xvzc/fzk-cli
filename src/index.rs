//! Brings the index up to date with the files.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;

#[derive(Debug, PartialEq, Eq)]
pub struct Stats {
    pub changed: usize,
    pub removed: usize,
    pub rebuilt: bool,
}

/// Opens the index with `db::open` and returns the connection for further reads.
///
/// `force` rebuilds the index even when it is current. Only then, `SQLITE_CORRUPT` or
/// `SQLITE_NOTADB` from any step, including opening, deletes `index.db`, `index.db-wal`,
/// and `index.db-shm`, and the refresh is retried once.
#[expect(unused_variables)]
pub fn refresh(root: &Path, config: &Config, force: bool) -> Result<(Connection, Stats)> {
    todo!()
}

/// The time since the last refresh.
#[expect(unused_variables)]
pub fn age(conn: &Connection) -> Result<Duration> {
    todo!()
}
