//! Brings the index up to date with the files.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior, params};

use crate::config::Config;
use crate::db;
use crate::error::{Error, Result};
use crate::note::{self, ParsedFile};
use crate::parallel;
use crate::text::nfc;
use crate::vault::{self, Entry, Kind, Scan};

const NS_PER_SECOND: i64 = 1_000_000_000;
/// Covers file systems that store modification times in steps of up to 2 seconds.
const RACY_WINDOW_NS: i64 = 2 * NS_PER_SECOND;

#[derive(Debug, PartialEq, Eq)]
pub struct Stats {
    /// Files that were indexed. Includes files that were read again only because they were
    /// modified just before the last refresh.
    pub changed: usize,
    pub removed: usize,
    pub rebuilt: bool,
}

/// Opens the index with `db::open` and returns the connection for further reads.
///
/// `force` rebuilds the index even when it is current. Only then, an error that a damaged
/// file can cause, from any step including opening, deletes `index.db`, `index.db-wal`, and
/// `index.db-shm`, and the refresh is retried once.
///
/// Known limit: these deletions are not atomic. A process that opens the index between two
/// of them can damage the new index, and another `force` run repairs it.
pub fn refresh(root: &Path, config: &Config, force: bool) -> Result<(Connection, Stats)> {
    match open_and_update(root, config, force) {
        Err(error) if force && can_be_damage(&error) => {
            delete_index(root)?;
            open_and_update(root, config, force)
        }
        // A full disk is far more likely than a damaged header that looks like one.
        Err(error) if can_be_damage(&error) && sqlite_code(&error) != Some(ErrorCode::DiskFull) => {
            Err(Error::Index(format!(
                "the index at {} is damaged or not usable: {error}; run `fzk index --force` to rebuild it",
                db::index_path(root).display()
            )))
        }
        result => result,
    }
}

/// The time since the last refresh.
pub fn age(conn: &Connection) -> Result<Duration> {
    let refreshed_at: i64 = conn.query_row(
        "SELECT value FROM meta WHERE key = 'refreshed_at'",
        [],
        |row| row.get(0),
    )?;
    let refreshed_at = UNIX_EPOCH + Duration::from_secs(refreshed_at.try_into().unwrap_or(0));
    // The clock can have been set back since then.
    Ok(SystemTime::now()
        .duration_since(refreshed_at)
        .unwrap_or_default())
}

/// Whether a damaged index file can cause `error`. Some damaged header fields make SQLite
/// report a read-only file, a full disk, or a generic error (`Unknown`) instead of damage.
/// Those can also have other causes, but the index is a cache, so replacing it is safe.
fn can_be_damage(error: &Error) -> bool {
    matches!(
        sqlite_code(error),
        Some(
            ErrorCode::DatabaseCorrupt
                | ErrorCode::NotADatabase
                | ErrorCode::ReadOnly
                | ErrorCode::DiskFull
                | ErrorCode::Unknown
        )
    )
}

fn sqlite_code(error: &Error) -> Option<ErrorCode> {
    match error {
        Error::Sql(error) => error.sqlite_error_code(),
        _ => None,
    }
}

fn delete_index(root: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut path = db::index_path(root).into_os_string();
        path.push(suffix);
        match fs::remove_file(&path) {
            Err(source) if source.kind() != io::ErrorKind::NotFound => {
                return Err(Error::Io {
                    path: path.into(),
                    source,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn open_and_update(root: &Path, config: &Config, force: bool) -> Result<(Connection, Stats)> {
    let mut conn = db::open(root)?;
    let stats = match rebuild_if_needed(&mut conn, root, config, force)? {
        Some(stats) => stats,
        None => {
            let walk = Walk::start(&conn, root, config)?;
            update(&mut conn, root, config, walk)?
        }
    };
    Ok((conn, stats))
}

fn rebuild_if_needed(
    conn: &mut Connection,
    root: &Path,
    config: &Config,
    force: bool,
) -> Result<Option<Stats>> {
    // Each check uses one transaction, so that a rebuild by another process cannot come in
    // between its queries.
    if !force && has_current_tables(&*conn.transaction()?, config)? {
        return Ok(None);
    }
    let transaction = write_transaction(conn)?;
    // Another process may have built the index while this one waited for the lock.
    if !force && has_current_tables(&transaction, config)? {
        return Ok(None);
    }
    let stats = rebuild(&transaction, root, config)?;
    transaction.commit()?;
    Ok(Some(stats))
}

fn write_transaction(conn: &mut Connection) -> Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy) => {
                Error::Index("another fzk process is updating the index".to_string())
            }
            _ => Error::Sql(error),
        })
}

/// Reads each file right after its folder is listed, which is much faster for a large vault
/// than a scan and then a second pass over the files. Must run in a write transaction, which
/// the caller commits only on success.
fn rebuild(conn: &Connection, root: &Path, config: &Config) -> Result<Stats> {
    drop_tables(conn)?;
    db::create_tables(conn, config)?;
    let insert_file = insert_file_sql(config);
    let started_ns = vault::now_ns();
    let mut changed = 0;
    vault::for_each_file(
        root,
        config,
        |entry| {
            let parsed = read_file(root, config, &entry)?;
            Ok((entry, parsed))
        },
        |(entry, parsed)| {
            if let Some(parsed) = parsed {
                insert(conn, &insert_file, &entry, started_ns, parsed)?;
                changed += 1;
            }
            Ok(())
        },
    )?;
    db::create_indexes(conn)?;
    db::mark_current(conn, config)?;
    set_refreshed_at(conn, started_ns)?;
    Ok(Stats {
        changed,
        removed: 0,
        rebuilt: true,
    })
}

/// A scan, and the state of the index before it.
struct Walk {
    data_version: i64,
    scan: Scan,
}

impl Walk {
    fn start(conn: &Connection, root: &Path, config: &Config) -> Result<Walk> {
        Ok(Walk {
            data_version: data_version(conn)?,
            scan: vault::scan(root, config)?,
        })
    }
}

/// Differs from an earlier value on the same connection when another connection has
/// committed in between.
fn data_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "data_version", |row| row.get(0))?)
}

fn update(conn: &mut Connection, root: &Path, config: &Config, walk: Walk) -> Result<Stats> {
    let Walk { data_version, scan } = walk;
    // One read transaction, so that a rebuild by another process cannot come in between.
    let snapshot = conn.transaction()?;
    let plan = if has_current_tables(&snapshot, config)? {
        Some(Plan::new(&snapshot, &scan)?)
    } else {
        None
    };
    snapshot.commit()?;
    if plan.as_ref().is_some_and(Plan::is_empty) {
        try_set_refreshed_at(conn, scan.started_ns)?;
        return Ok(Stats {
            changed: 0,
            removed: 0,
            rebuilt: false,
        });
    }

    let transaction = write_transaction(conn)?;
    let stats = match plan {
        Some(plan) if self::data_version(&transaction)? == data_version => {
            plan.apply(&transaction, root, config, scan.started_ns)?
        }
        // Another process has committed, and it may have used another configuration or seen
        // newer files than `scan` did.
        _ if !has_current_tables(&transaction, config)? => rebuild(&transaction, root, config)?,
        _ => {
            let scan = vault::scan(root, config)?;
            Plan::new(&transaction, &scan)?.apply(&transaction, root, config, scan.started_ns)?
        }
    };
    transaction.commit()?;
    Ok(stats)
}

/// Skips the update instead of waiting for another writer.
fn try_set_refreshed_at(conn: &Connection, started_ns: i64) -> Result<()> {
    let timeout_ms: u32 = conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    conn.busy_timeout(Duration::ZERO)?;
    let result = set_refreshed_at(conn, started_ns);
    conn.busy_timeout(Duration::from_millis(timeout_ms.into()))?;
    match result {
        Err(error) if sqlite_code(&error) == Some(ErrorCode::DatabaseBusy) => Ok(()),
        result => result,
    }
}

/// The index shows the files as they were when the scan started.
fn set_refreshed_at(conn: &Connection, started_ns: i64) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('refreshed_at', ?)",
        [started_ns / NS_PER_SECOND],
    )?;
    Ok(())
}

/// What makes a current index match a scan.
struct Plan<'a> {
    /// Ids of the removed files and of the old versions of changed files.
    stale_ids: Vec<i64>,
    removed: usize,
    files: Vec<FileToIndex<'a>>,
}

#[derive(Clone, Copy)]
struct FileToIndex<'a> {
    entry: &'a Entry,
    was_indexed: bool,
}

impl<'a> Plan<'a> {
    fn new(conn: &Connection, scan: &'a Scan) -> Result<Plan<'a>> {
        let mut unindexed: HashMap<&str, &Entry> = scan
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry))
            .collect();
        let mut plan = Plan {
            stale_ids: Vec::new(),
            removed: 0,
            files: Vec::new(),
        };
        let mut statement =
            conn.prepare("SELECT id, path, kind, mtime_ns, ctime_ns, size, recheck FROM file")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            let entry = unindexed.remove(path);
            if let Some(entry) = entry {
                let is_same_kind = row.get::<_, i64>(2)? == entry.kind as i64;
                // Only the name of an attachment matters.
                let is_same_content = entry.kind == Kind::Attachment
                    || (row.get::<_, i64>(3)? == entry.mtime_ns
                        && row.get::<_, i64>(4)? == entry.ctime_ns
                        && row.get::<_, i64>(5)? == entry.size
                        && !row.get::<_, bool>(6)?);
                if is_same_kind && is_same_content {
                    continue;
                }
                plan.files.push(FileToIndex {
                    entry,
                    was_indexed: true,
                });
            } else {
                plan.removed += 1;
            }
            plan.stale_ids.push(row.get(0)?);
        }
        plan.files
            .extend(unindexed.into_values().map(|entry| FileToIndex {
                entry,
                was_indexed: false,
            }));
        Ok(plan)
    }

    fn is_empty(&self) -> bool {
        self.stale_ids.is_empty() && self.files.is_empty()
    }

    /// Must run in a write transaction, which the caller commits only on success.
    fn apply(
        &self,
        conn: &Connection,
        root: &Path,
        config: &Config,
        started_ns: i64,
    ) -> Result<Stats> {
        delete_files(conn, &self.stale_ids)?;
        let mut stats = Stats {
            changed: 0,
            removed: self.removed,
            rebuilt: false,
        };
        let insert_file = insert_file_sql(config);
        parallel::for_each(
            &self.files,
            |file| (*file, read_file(root, config, file.entry)),
            |(file, parsed)| {
                match parsed? {
                    Some(parsed) => {
                        insert(conn, &insert_file, file.entry, started_ns, parsed)?;
                        stats.changed += 1;
                    }
                    None if file.was_indexed => stats.removed += 1,
                    None => {}
                }
                Ok(())
            },
        )?;

        set_refreshed_at(conn, started_ns)?;
        Ok(stats)
    }
}

fn has_current_tables(conn: &Connection, config: &Config) -> Result<bool> {
    // `is_current` fails without `meta`, but a rebuild repairs that. `Connection::table_exists`
    // does not see a table that another connection has just created.
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'meta')",
        [],
        |row| row.get(0),
    )?;
    Ok(has_meta && db::is_current(conn, config)?)
}

/// Drops the tables of any schema version.
fn drop_tables(conn: &Connection) -> Result<()> {
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in names {
        // A virtual table drops its own helper tables, which are in `names` too.
        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS \"{}\"",
            name.replace('"', "\"\"")
        ))?;
    }
    Ok(())
}

fn delete_files(conn: &Connection, ids: &[i64]) -> Result<()> {
    for sql in [
        "DELETE FROM file WHERE id = ?",
        "DELETE FROM list_item WHERE note = ?",
        "DELETE FROM link WHERE src = ?",
        "DELETE FROM problem WHERE note = ?",
    ] {
        let mut statement = conn.prepare_cached(sql)?;
        for id in ids {
            statement.execute([id])?;
        }
    }
    Ok(())
}

/// `None` when the file no longer exists.
fn read_file(root: &Path, config: &Config, entry: &Entry) -> Result<Option<ParsedFile>> {
    let bytes = if entry.kind == Kind::Attachment {
        Vec::new()
    } else {
        let path = root.join(&entry.path);
        match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if has_vanished(&error) => return Ok(None),
            Err(source) => return Err(Error::Io { path, source }),
        }
    };
    Ok(Some(note::parse(
        &entry.path,
        entry.kind,
        &bytes,
        &config.fields,
    )))
}

/// Whether the file, or a directory above it, was removed or replaced after the scan.
fn has_vanished(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
    )
}

fn insert_file_sql(config: &Config) -> String {
    let field_columns: String = (0..config.fields.len())
        .map(|index| format!(", f{index}"))
        .collect();
    let field_values = ", ?".repeat(config.fields.len());
    format!(
        "INSERT INTO file (path, mtime_ns, ctime_ns, size, recheck, kind, key, path_nfc, fm{field_columns}) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?{field_values})"
    )
}

fn insert(
    conn: &Connection,
    insert_file: &str,
    entry: &Entry,
    started_ns: i64,
    parsed: ParsedFile,
) -> Result<()> {
    let path_nfc = nfc(&entry.path);
    // Changes to an attachment are not tracked, so its times and size would become outdated.
    let (mtime_ns, ctime_ns, size, recheck) = if entry.kind == Kind::Attachment {
        (0, 0, 0, false)
    } else {
        (
            entry.mtime_ns,
            entry.ctime_ns,
            entry.size,
            is_racy(entry.mtime_ns, started_ns),
        )
    };
    let mut statement = conn.prepare_cached(insert_file)?;
    statement.raw_bind_parameter(1, &entry.path)?;
    statement.raw_bind_parameter(2, mtime_ns)?;
    statement.raw_bind_parameter(3, ctime_ns)?;
    statement.raw_bind_parameter(4, size)?;
    statement.raw_bind_parameter(5, recheck)?;
    statement.raw_bind_parameter(6, entry.kind as i64)?;
    statement.raw_bind_parameter(7, key_of(&path_nfc))?;
    statement.raw_bind_parameter(8, &path_nfc)?;
    statement.raw_bind_parameter(9, parsed.fm_json)?;
    for (index, column) in (10..).zip(parsed.columns) {
        statement.raw_bind_parameter(index, column.map(Value::from))?;
    }
    statement.raw_execute()?;
    let id = conn.last_insert_rowid();

    let mut statement =
        conn.prepare_cached("INSERT INTO list_item (note, field, value) VALUES (?, ?, ?)")?;
    for (field, value) in parsed.items {
        statement.execute(params![id, field as i64, Value::from(value)])?;
    }
    let mut statement = conn.prepare_cached(db::INSERT_LINK)?;
    for link in parsed.links {
        statement.execute(params![id, link.line, link.target, link.by_path])?;
    }
    let mut statement = conn
        .prepare_cached("INSERT INTO problem (note, line, field, message) VALUES (?, ?, ?, ?)")?;
    for problem in parsed.problems {
        statement.execute(params![id, problem.line, problem.field, problem.message])?;
    }
    Ok(())
}

/// Whether a later edit could leave the same modification time as the one in the scan. The
/// change time is not considered: it matters only when a program restores the modification
/// time, and that would also have to happen within one clock step of the file system.
fn is_racy(mtime_ns: i64, started_ns: i64) -> bool {
    mtime_ns >= started_ns - RACY_WINDOW_NS
}

/// The name that `text::link_key` gives for a wikilink to the file.
fn key_of(path_nfc: &str) -> &str {
    let name = path_nfc.rsplit('/').next().unwrap_or(path_nfc);
    name.strip_suffix(".md").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use std::fs::{File, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Barrier, mpsc};
    use std::thread;
    use std::time::Instant;

    use super::*;

    const CONFIG: &str = r#"
        exclude = ["README.md"]
        [frontmatter.types]
        count = 'number'
        date = 'date("YYYY", "YYYY-MM-DD")'
        tags = 'list(string)'
        title = 'string'
    "#;
    /// Two days after the epoch, which is long before every scan.
    const OLD: Duration = Duration::from_secs(172_800);
    const NFC_NAME: &str = "한글";
    const NFD_NAME: &str = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}";
    const NOTHING_CHANGED: Stats = Stats {
        changed: 0,
        removed: 0,
        rebuilt: false,
    };

    /// A vault that is removed on drop, also when a test fails.
    struct TempVault(PathBuf);

    impl TempVault {
        fn empty() -> TempVault {
            static COUNT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "fzk-index-{}-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed),
                now().as_nanos(),
            ));
            fs::create_dir(&path).unwrap();
            TempVault(path)
        }

        /// A vault with every kind of row.
        fn sample() -> TempVault {
            let vault = TempVault::empty();
            vault.write(
                "notes/a.md",
                "---\ntitle: A\ndate: 2026-12-01\ntags: [topic/go, x]\ncount: 3\n---\n\
                 [[b]] [[missing]] ![[pic.png]] [m](c.md)\n",
            );
            vault.write(
                "notes/b.md",
                "---\ntitle: B\ndate: never\ntags: [x]\n---\n[[a]]\n",
            );
            vault.write("notes/c.md", "---\ntitle: [\n---\n[[a]]\n[[b]]\n");
            vault.write("README.md", "---\ntitle: R\n---\n[[a]]\n");
            vault.write("img/pic.png", "png");
            vault
        }

        /// Writes a file with a new modification time that is not racy.
        fn write(&self, path: &str, content: &str) {
            static STEP: AtomicU64 = AtomicU64::new(1);
            let step = Duration::from_secs(STEP.fetch_add(1, Ordering::Relaxed));
            self.write_at(path, content, OLD + step);
        }

        fn write_at(&self, path: &str, content: &str, modified: Duration) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(UNIX_EPOCH + modified).unwrap();
        }

        fn rename(&self, from: &str, to: &str) {
            let to = self.0.join(to);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::rename(self.0.join(from), to).unwrap();
        }

        fn remove(&self, path: &str) {
            fs::remove_file(self.0.join(path)).unwrap();
        }

        fn refresh(&self, config: &str) -> (Connection, Stats) {
            refresh(&self.0, &parse(config), false).unwrap()
        }

        fn rebuild(&self, config: &str) -> Connection {
            let (conn, stats) = refresh(&self.0, &parse(config), true).unwrap();
            assert!(stats.rebuilt);
            conn
        }

        /// The first half of a refresh.
        fn walk(&self, config: &str) -> (Connection, Walk) {
            let conn = db::open(&self.0).unwrap();
            let walk = Walk::start(&conn, &self.0, &parse(config)).unwrap();
            (conn, walk)
        }

        /// The second half of a refresh.
        fn finish(&self, conn: &mut Connection, walk: Walk, config: &str) -> Stats {
            update(conn, &self.0, &parse(config), walk).unwrap()
        }

        /// Checks that the index has the content of a fresh build.
        fn assert_like_fresh(&self, conn: &Connection, config: &str, context: &str) {
            let incremental = content(conn);
            assert_eq!(incremental, content(&self.rebuild(config)), "{context}");
        }
    }

    impl Drop for TempVault {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    fn now() -> Duration {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
    }

    fn stats(changed: usize, removed: usize, rebuilt: bool) -> Stats {
        Stats {
            changed,
            removed,
            rebuilt,
        }
    }

    fn rows(conn: &Connection, sql: &str) -> Vec<String> {
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        let mut rows: Vec<String> = statement
            .query_map([], |row| {
                let values: Vec<String> = (0..columns)
                    .map(|index| {
                        Ok(match row.get(index)? {
                            Value::Null => "NULL".to_string(),
                            Value::Integer(int) => int.to_string(),
                            Value::Real(real) => format!("{real:?}"),
                            Value::Text(text) => text,
                            Value::Blob(blob) => format!("{blob:?}"),
                        })
                    })
                    .collect::<rusqlite::Result<_>>()?;
                Ok(values.join("|"))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        rows.sort_unstable();
        rows
    }

    /// Everything in the index except row ids, `recheck`, and `refreshed_at`. Child rows
    /// have the path of their file, or `NULL` when it has no row.
    fn content(conn: &Connection) -> Vec<Vec<String>> {
        let file_columns = rows(
            conn,
            "SELECT name FROM pragma_table_info('file') WHERE name NOT IN ('id', 'recheck')",
        )
        .join(", ");
        let content = [
            &format!("SELECT {file_columns} FROM file"),
            "SELECT path, field, value, typeof(value)
             FROM list_item LEFT JOIN file ON file.id = note",
            "SELECT path, line, target, by_path, from_other_note
             FROM link LEFT JOIN file ON file.id = src",
            "SELECT path, line, field, message FROM problem LEFT JOIN file ON file.id = note",
            "SELECT * FROM meta WHERE key <> 'refreshed_at'",
            "SELECT name, sql FROM sqlite_schema",
            "SELECT user_version FROM pragma_user_version",
        ]
        .map(|sql| rows(conn, sql));
        assert_eq!(rows(conn, "PRAGMA integrity_check"), ["ok"]);
        content.into()
    }

    /// Every row of every table except `meta`, with row ids.
    fn raw_tables(conn: &Connection) -> Vec<Vec<String>> {
        ["file", "list_item", "link", "problem"]
            .map(|table| rows(conn, &format!("SELECT rowid, * FROM {table}")))
            .into()
    }

    /// The index as another process sees it, without a refresh.
    fn stored(vault: &TempVault) -> Connection {
        db::open_existing(&vault.0).unwrap()
    }

    fn rechecked(conn: &Connection) -> Vec<String> {
        rows(conn, "SELECT path FROM file WHERE recheck = 1")
    }

    fn refreshed_at(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'refreshed_at'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn set_refreshed_at_to(vault: &TempVault, value: i64) {
        db::open(&vault.0)
            .unwrap()
            .execute(
                "UPDATE meta SET value = ? WHERE key = 'refreshed_at'",
                [value],
            )
            .unwrap();
    }

    // Content

    #[test]
    fn tables_hold_every_kind_of_file() {
        let vault = TempVault::empty();
        let nfd_note = format!("{NFD_NAME}.md");
        let nfd_image = format!("img/{NFD_NAME}.png");
        vault.write_at(
            &nfd_note,
            &format!(
                "---\ntitle: {NFD_NAME}\ndate: 2017\ntags: [b, a, b]\ncount: 1.5\n---\n\
                 [[{NFC_NAME}]]\n[x](sub/Read%20me.md)\n[[bad]]\n"
            ),
            OLD,
        );
        vault.write_at("sub/bad.md", "---\ncount: many\n---\n", OLD);
        vault.write_at("sub/Read me.md", "---\ntitle: R\n---\n[[bad]]\n", OLD);
        vault.write_at(&nfd_image, "png", OLD);
        let config = CONFIG.replace("README.md", "sub/Read me.md");
        let (conn, stats) = vault.refresh(&config);
        assert_eq!(stats, self::stats(4, 0, true));

        let mtime = OLD.as_nanos();
        let ctime_and_size = |path: &str| {
            let metadata = fs::metadata(vault.0.join(path)).unwrap();
            let ctime = metadata.ctime() * NS_PER_SECOND + metadata.ctime_nsec();
            format!("{ctime}|{}", metadata.len())
        };
        let mut files = [
            format!(
                "{nfd_note}|{mtime}|{}|0|0|{NFC_NAME}|{NFC_NAME}.md|{}|1.5|2017|3|{NFC_NAME}",
                ctime_and_size(&nfd_note),
                format_args!(
                    r#"{{"count":1.5,"date":"2017","tags":["b","a","b"],"title":"{NFC_NAME}"}}"#
                ),
            ),
            format!(
                "{nfd_image}|0|0|0|0|2|{NFC_NAME}.png|img/{NFC_NAME}.png|NULL|NULL|NULL|NULL|NULL"
            ),
            format!(
                "sub/Read me.md|{mtime}|{}|0|1|Read me|sub/Read me.md|NULL|NULL|NULL|NULL|NULL",
                ctime_and_size("sub/Read me.md")
            ),
            format!(
                "sub/bad.md|{mtime}|{}|0|0|bad|sub/bad.md|{{}}|NULL|NULL|NULL|NULL",
                ctime_and_size("sub/bad.md")
            ),
        ];
        files.sort_unstable();
        assert_eq!(
            rows(
                &conn,
                "SELECT path, mtime_ns, ctime_ns, size, recheck, kind, key, path_nfc, fm,
                        f0, f1, f2, f3
                 FROM file"
            ),
            files
        );
        assert_eq!(
            rows(
                &conn,
                "SELECT key, field, value FROM list_item JOIN file ON id = note"
            ),
            [format!("{NFC_NAME}|2|a"), format!("{NFC_NAME}|2|b")]
        );
        assert_eq!(
            rows(
                &conn,
                "SELECT key, line, target, by_path, from_other_note
                 FROM link JOIN file ON id = src"
            ),
            [
                "Read me|4|bad|0|0".to_string(),
                format!("{NFC_NAME}|7|{NFC_NAME}|0|0"),
                format!("{NFC_NAME}|8|sub/Read me.md|1|0"),
                format!("{NFC_NAME}|9|bad|0|1"),
            ]
        );
        assert_eq!(
            rows(
                &conn,
                "SELECT key, line, field, message FROM problem JOIN file ON id = note"
            ),
            ["bad|2|count|expected a number"]
        );
    }

    #[test]
    fn refresh_after_any_change_equals_a_fresh_build() {
        type Change = fn(&TempVault);
        let changes: [(&str, Change, &str, Stats); 15] = [
            (
                "add",
                |vault| {
                    vault.write("notes/missing.md", "---\ntags: [new]\n---\n[[a]]");
                    vault.write("img/new.png", "png");
                },
                CONFIG,
                stats(2, 0, false),
            ),
            (
                "edit",
                |vault| vault.write("notes/a.md", "---\ntitle: 7\ntags: [y]\n---\n[[c]]"),
                CONFIG,
                stats(1, 0, false),
            ),
            (
                "edit an excluded file",
                |vault| vault.write("README.md", "[[b]] [[c]]"),
                CONFIG,
                stats(1, 0, false),
            ),
            (
                "edit an attachment",
                |vault| vault.write("img/pic.png", "other"),
                CONFIG,
                stats(0, 0, false),
            ),
            (
                "fix a problem",
                |vault| vault.write("notes/c.md", "---\ntitle: C\n---\n"),
                CONFIG,
                stats(1, 0, false),
            ),
            (
                "delete",
                |vault| {
                    vault.remove("notes/a.md");
                    vault.remove("notes/c.md");
                    vault.remove("img/pic.png");
                },
                CONFIG,
                stats(0, 3, false),
            ),
            (
                "rename",
                |vault| vault.rename("notes/a.md", "notes/z.md"),
                CONFIG,
                stats(1, 1, false),
            ),
            (
                "rename to another normalization form",
                |vault| {
                    vault.write(&format!("{NFC_NAME}.md"), "[[a]]");
                    vault.refresh(CONFIG);
                    vault.rename(&format!("{NFC_NAME}.md"), &format!("{NFD_NAME}.md"));
                },
                CONFIG,
                stats(1, 1, false),
            ),
            (
                "move a directory",
                |vault| vault.rename("notes", "para/areas"),
                CONFIG,
                stats(3, 3, false),
            ),
            (
                "duplicate name",
                |vault| vault.write("other/a.md", "[[a]]"),
                CONFIG,
                stats(1, 0, false),
            ),
            (
                "replace a file with a directory",
                |vault| {
                    vault.remove("notes/a.md");
                    vault.write("notes/a.md/inner.md", "[[b]]");
                },
                CONFIG,
                stats(1, 1, false),
            ),
            (
                "note becomes an attachment",
                |vault| vault.rename("notes/a.md", "notes/a.txt"),
                CONFIG,
                stats(1, 1, false),
            ),
            (
                "exclude a note",
                |_| {},
                "exclude = ['notes/a.md', 'notes/c.md']",
                stats(5, 0, true),
            ),
            (
                "other field types",
                |vault| vault.remove("notes/b.md"),
                "[frontmatter.types]\ncount = 'string'\nzone = 'bool'",
                stats(4, 0, true),
            ),
            ("nothing", |_| {}, CONFIG, NOTHING_CHANGED),
        ];
        for (name, change, new_config, expected) in changes {
            let vault = TempVault::sample();
            assert_eq!(vault.refresh(CONFIG).1, stats(5, 0, true), "{name}");
            change(&vault);
            let (conn, stats) = vault.refresh(new_config);
            assert_eq!(stats, expected, "{name}");
            vault.assert_like_fresh(&conn, new_config, name);
        }
    }

    #[test]
    fn changed_kind_replaces_the_rows() {
        let vault = TempVault::sample();
        let (conn, _) = vault.refresh(CONFIG);
        let expected = content(&conn);
        conn.execute("UPDATE file SET kind = 1 WHERE path = 'notes/a.md'", [])
            .unwrap();
        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        assert_eq!(content(&conn), expected);
    }

    #[test]
    fn unchanged_vault_changes_only_the_refresh_time() {
        let vault = TempVault::sample();
        let before = raw_tables(&vault.refresh(CONFIG).0);
        set_refreshed_at_to(&vault, 0);
        let started = now().as_secs() as i64;

        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, NOTHING_CHANGED);
        assert_eq!(raw_tables(&conn), before);
        assert!((started..=started + 60).contains(&refreshed_at(&conn)));
    }

    #[test]
    fn age_counts_from_the_last_refresh() {
        let vault = TempVault::empty();
        let (conn, _) = vault.refresh(CONFIG);
        assert!(age(&conn).unwrap() < Duration::from_secs(60));

        let now = now().as_secs() as i64;
        set_refreshed_at_to(&vault, now - 3600);
        let age_of_old = age(&conn).unwrap().as_secs();
        assert!((3600..3660).contains(&age_of_old), "{age_of_old}");

        set_refreshed_at_to(&vault, now + 3600);
        assert_eq!(age(&conn).unwrap(), Duration::ZERO);
    }

    // Change time

    #[test]
    fn same_size_edit_with_a_restored_time_is_found() {
        let vault = TempVault::sample();
        vault.write_at("notes/a.md", "[[b]]", OLD);
        let (conn, _) = vault.refresh(CONFIG);
        assert_eq!(rechecked(&conn), [""; 0]);

        vault.write_at("notes/a.md", "[[c]]", OLD);
        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        vault.assert_like_fresh(&conn, CONFIG, "restored time");
        assert_eq!(vault.refresh(CONFIG).1, NOTHING_CHANGED);
    }

    #[test]
    fn metadata_change_reads_a_note_once_but_not_an_attachment() {
        let vault = TempVault::sample();
        vault.refresh(CONFIG);
        for path in ["notes/a.md", "img/pic.png"] {
            fs::set_permissions(vault.0.join(path), Permissions::from_mode(0o600)).unwrap();
        }
        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        vault.assert_like_fresh(&conn, CONFIG, "new permissions");
        assert_eq!(vault.refresh(CONFIG).1, NOTHING_CHANGED);
    }

    // Racy files

    #[test]
    fn racy_window_starts_two_seconds_before_the_scan() {
        let started = 100 * NS_PER_SECOND;
        assert!(!is_racy(98 * NS_PER_SECOND - 1, started));
        assert!(is_racy(98 * NS_PER_SECOND, started));
        assert!(is_racy(101 * NS_PER_SECOND, started));
    }

    #[test]
    fn same_size_edit_with_the_same_time_is_found_in_the_racy_window() {
        let vault = TempVault::sample();
        // In the future, so that the file stays racy however slowly the test runs.
        let modified = now() + Duration::from_secs(600);
        vault.write_at("notes/a.md", "[[b]]", modified);
        let (conn, _) = vault.refresh(CONFIG);
        assert_eq!(rechecked(&conn), ["notes/a.md"]);

        vault.write_at("notes/a.md", "[[c]]", modified);
        let (mut conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        assert_eq!(rechecked(&conn), ["notes/a.md"]);
        vault.assert_like_fresh(&conn, CONFIG, "same-size edit");

        let mut walk = Walk::start(&conn, &vault.0, &parse(CONFIG)).unwrap();
        walk.scan.started_ns += 700 * NS_PER_SECOND;
        let stats = vault.finish(&mut conn, walk, CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        assert_eq!(rechecked(&conn), [""; 0]);
        assert_eq!(vault.refresh(CONFIG).1, NOTHING_CHANGED);
    }

    // Failures

    #[test]
    fn edit_between_the_scan_and_the_read_is_found_by_the_next_refresh() {
        let vault = TempVault::sample();
        vault.refresh(CONFIG);
        vault.write_at("notes/a.md", "[[b]]\n", OLD * 2);
        let (mut conn, walk) = vault.walk(CONFIG);
        vault.write_at("notes/a.md", "[[b]] [[c]]\n", OLD * 3);
        assert_eq!(vault.finish(&mut conn, walk, CONFIG), stats(1, 0, false));
        let sql = "SELECT mtime_ns, size, recheck FROM file WHERE path = 'notes/a.md'";
        let scanned = format!("{}|6|0", (OLD * 2).as_nanos());
        assert_eq!(rows(&conn, sql), [scanned]);

        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(1, 0, false));
        vault.assert_like_fresh(&conn, CONFIG, "after the second refresh");
    }

    #[test]
    fn files_that_vanish_after_the_scan_count_as_removed() {
        let vault = TempVault::sample();
        vault.refresh(CONFIG);
        for path in ["notes/a.md", "notes/b.md", "notes/new.md", "notes/kept.md"] {
            vault.write(path, "[[c]]");
        }
        vault.write("gone/new.md", "");
        let (mut conn, walk) = vault.walk(CONFIG);
        vault.remove("notes/a.md");
        vault.remove("notes/new.md");
        vault.remove("notes/b.md");
        fs::create_dir(vault.0.join("notes/b.md")).unwrap();
        vault.remove("gone/new.md");
        fs::remove_dir(vault.0.join("gone")).unwrap();
        vault.write("gone", "");

        let stats = vault.finish(&mut conn, walk, CONFIG);
        assert_eq!(stats, self::stats(1, 2, false));
        vault.remove("gone");
        vault.assert_like_fresh(&conn, CONFIG, "vanished files");
    }

    #[test]
    fn unreadable_file_keeps_the_previous_index() {
        let vault = TempVault::sample();
        let (conn, _) = vault.refresh(CONFIG);
        let before = (raw_tables(&conn), content(&conn));
        for index in 0..50 {
            vault.write(&format!("new/{index}.md"), "---\ntags: [x]\n---\n[[a]]");
        }
        vault.write("notes/a.md", "edited");
        vault.remove("notes/b.md");
        let unreadable = vault.0.join("new/49.md");
        fs::set_permissions(&unreadable, Permissions::from_mode(0o000)).unwrap();

        for (config, force) in [(CONFIG, false), (CONFIG, true), ("", false)] {
            match refresh(&vault.0, &parse(config), force) {
                Err(Error::Io { path, .. }) => assert_eq!(path, unreadable),
                other => panic!("{other:?}"),
            }
            let conn = stored(&vault);
            assert_eq!((raw_tables(&conn), content(&conn)), before, "{force}");
        }

        fs::set_permissions(&unreadable, Permissions::from_mode(0o644)).unwrap();
        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(51, 1, false));
        vault.assert_like_fresh(&conn, CONFIG, "after the failure");
    }

    #[test]
    fn database_error_keeps_the_previous_index() {
        let vault = TempVault::sample();
        let (conn, _) = vault.refresh(CONFIG);
        conn.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON link WHEN new.target = 'last'
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
        let before = raw_tables(&conn);
        vault.write("notes/a.md", "[[b]] [[last]]");
        vault.remove("notes/b.md");
        let error = refresh(&vault.0, &parse(CONFIG), false).unwrap_err();
        assert!(error.to_string().contains("refused"), "{error}");
        assert_eq!(raw_tables(&stored(&vault)), before);
    }

    // Damaged and foreign indexes

    /// Overwrites the index and checks that SQLite reports `code` for it.
    fn damage(vault: &TempVault, code: ErrorCode) {
        let path = db::index_path(&vault.0);
        let mut bytes = fs::read(&path).unwrap();
        // The first page holds the header and the schema.
        let start = if code == ErrorCode::NotADatabase {
            0
        } else {
            4096
        };
        assert!(bytes.len() > 4096);
        bytes[start..].fill(0x5a);
        fs::write(&path, bytes).unwrap();

        let error = open_and_update(&vault.0, &parse(CONFIG), false).unwrap_err();
        assert_eq!(sqlite_code(&error), Some(code), "{error}");
    }

    #[test]
    fn damaged_index_is_replaced_only_with_force() {
        for code in [ErrorCode::NotADatabase, ErrorCode::DatabaseCorrupt] {
            let vault = TempVault::sample();
            let expected = content(&vault.refresh(CONFIG).0);
            damage(&vault, code);
            let index = db::index_path(&vault.0);
            let damaged = fs::read(&index).unwrap();

            match refresh(&vault.0, &parse(CONFIG), false) {
                Err(Error::Index(message)) => {
                    assert!(message.contains("`fzk index --force`"), "{message}");
                }
                other => panic!("{code:?}: {other:?}"),
            }
            assert_eq!(fs::read(&index).unwrap(), damaged, "{code:?}");

            let (conn, stats) = refresh(&vault.0, &parse(CONFIG), true).unwrap();
            assert_eq!(stats, self::stats(5, 0, true), "{code:?}");
            assert_eq!(content(&conn), expected, "{code:?}");
        }
    }

    #[test]
    fn deleting_the_index_removes_its_three_files_only() {
        let vault = TempVault::empty();
        delete_index(&vault.0).unwrap();
        for name in ["index.db", "index.db-wal", "index.db-shm", "other"] {
            vault.write(&format!(".fzk/{name}"), "");
        }
        delete_index(&vault.0).unwrap();
        let left: Vec<_> = fs::read_dir(vault.0.join(".fzk"))
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect();
        assert_eq!(left, ["other"]);
    }

    #[test]
    fn index_of_another_schema_is_rebuilt() {
        for (name, sql) in [
            (
                "newer version",
                "PRAGMA user_version = 99;
                 ALTER TABLE file ADD COLUMN extra;
                 CREATE TABLE \"odd \"\" name\" (x);
                 CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT);
                 INSERT INTO counted DEFAULT VALUES;
                 CREATE VIRTUAL TABLE search USING fts5(body);",
            ),
            (
                "older version without meta",
                "PRAGMA user_version = 0; DROP TABLE meta;",
            ),
            ("current version without meta", "DROP TABLE meta;"),
        ] {
            for force in [false, true] {
                let vault = TempVault::sample();
                let (conn, _) = vault.refresh(CONFIG);
                let expected = content(&conn);
                conn.execute_batch(sql).unwrap();
                drop(conn);
                let (conn, stats) = refresh(&vault.0, &parse(CONFIG), force).unwrap();
                assert_eq!(stats, self::stats(5, 0, true), "{name}");
                // SQLite does not allow dropping its own table.
                let mut rebuilt = content(&conn);
                rebuilt[5].retain(|table| !table.starts_with("sqlite_sequence"));
                assert_eq!(rebuilt, expected, "{name}");
            }
        }
    }

    // Concurrency

    #[test]
    fn walk_from_before_another_commit_is_not_applied() {
        let vault = TempVault::sample();
        vault.refresh(CONFIG);
        vault.write("notes/a.md", "[[b]] first");
        vault.write("notes/deleted.md", "");
        let (mut waiting, walk) = vault.walk(CONFIG);

        vault.write("notes/a.md", "[[c]] second");
        vault.write("notes/added.md", "[[a]]");
        vault.remove("notes/deleted.md");
        assert_eq!(vault.refresh(CONFIG).1, stats(2, 0, false));

        let stats = vault.finish(&mut waiting, walk, CONFIG);
        assert_eq!(stats, NOTHING_CHANGED);
        vault.assert_like_fresh(&waiting, CONFIG, "stale walk");
    }

    #[test]
    fn rebuild_that_waits_for_the_lock_uses_the_index_built_meanwhile() {
        for force in [false, true] {
            let vault = TempVault::sample();
            let writer = db::open(&vault.0).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            thread::scope(|scope| {
                let waiting = scope.spawn(|| refresh(&vault.0, &parse(CONFIG), force).unwrap());
                // Enough to reach the lock. When it is not, the test still passes.
                thread::sleep(Duration::from_millis(300));
                assert!(!waiting.is_finished());
                rebuild(&writer, &vault.0, &parse(CONFIG)).unwrap();
                vault.write("notes/a.md", "[[c]] later");
                writer.execute_batch("COMMIT").unwrap();
                let (conn, stats) = waiting.join().unwrap();
                let expected = if force {
                    self::stats(5, 0, true)
                } else {
                    self::stats(1, 0, false)
                };
                assert_eq!(stats, expected);
                vault.assert_like_fresh(&conn, CONFIG, "after waiting");
            });
        }
    }

    /// More files than a job, the channel, and the workers hold together.
    #[test]
    fn rebuild_reads_every_file_of_a_large_folder() {
        const NOTES: usize = 12_000;
        let vault = TempVault::empty();
        fs::create_dir(vault.0.join("notes")).unwrap();
        for number in 0..NOTES {
            let content = format!("---\ntags: [x]\n---\n[[{}]]\n", (number + 1) % NOTES);
            fs::write(vault.0.join(format!("notes/{number}.md")), content).unwrap();
        }
        let (conn, stats) = vault.refresh(CONFIG);
        assert_eq!(stats, self::stats(NOTES, 0, true));
        let resolved = "SELECT count(DISTINCT n.id) FROM file n
             JOIN list_item i ON i.note = n.id
             JOIN link l ON l.src = n.id
             JOIN file t ON t.key = l.target
             WHERE CAST(t.key AS INTEGER) = (CAST(n.key AS INTEGER) + 1) % 12000";
        assert_eq!(rows(&conn, resolved), [NOTES.to_string()]);
    }

    #[test]
    fn second_process_on_a_new_vault_does_not_rebuild_again() {
        let vault = TempVault::sample();
        let (mut waiting, walk) = vault.walk(CONFIG);
        vault.write("notes/b.md", "edited");
        vault.refresh(CONFIG);
        let stats = vault.finish(&mut waiting, walk, CONFIG);
        assert_eq!(stats, NOTHING_CHANGED);
        vault.assert_like_fresh(&waiting, CONFIG, "new vault");
    }

    #[test]
    fn index_rebuilt_for_another_configuration_is_noticed() {
        let vault = TempVault::sample();
        vault.refresh(CONFIG);
        let (mut waiting, walk) = vault.walk(CONFIG);
        vault.refresh("");
        let stats = vault.finish(&mut waiting, walk, CONFIG);
        assert_eq!(stats, self::stats(5, 0, true));
        vault.assert_like_fresh(&waiting, CONFIG, "other configuration");
    }

    #[test]
    fn refresh_that_waits_for_the_lock_sees_later_changes() {
        let vault = TempVault::sample();
        let (writer, _) = vault.refresh(CONFIG);
        vault.write("notes/a.md", "[[b]] first");
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        thread::scope(|scope| {
            let waiting = scope.spawn(|| vault.refresh(CONFIG));
            // Enough to reach the lock. When it is not, the test still passes.
            thread::sleep(Duration::from_millis(300));
            assert!(!waiting.is_finished());
            vault.write("notes/a.md", "[[c]] second");
            vault.remove("notes/b.md");
            writer
                .execute_batch("UPDATE meta SET value = 0 WHERE key = 'refreshed_at'; COMMIT")
                .unwrap();
            let (conn, stats) = waiting.join().unwrap();
            assert_eq!(stats, self::stats(1, 1, false));
            vault.assert_like_fresh(&conn, CONFIG, "after waiting");
        });
    }

    #[test]
    fn simultaneous_refreshes_all_succeed() {
        const PROCESSES: usize = 4;
        for round in 0..10 {
            let vault = TempVault::sample();
            for is_new in [true, false] {
                if !is_new {
                    vault.write("notes/a.md", "[[c]]");
                    vault.remove("notes/b.md");
                }
                let barrier = Barrier::new(PROCESSES);
                let results: Vec<_> = thread::scope(|scope| {
                    let refreshes = [(); PROCESSES].map(|()| {
                        scope.spawn(|| {
                            barrier.wait();
                            vault.refresh(CONFIG)
                        })
                    });
                    refreshes.map(|refresh| refresh.join().unwrap()).into()
                });
                let effective: Vec<_> = results
                    .iter()
                    .map(|(_, stats)| stats)
                    .filter(|stats| **stats != NOTHING_CHANGED)
                    .collect();
                let expected = if is_new {
                    stats(5, 0, true)
                } else {
                    stats(1, 1, false)
                };
                assert_eq!(effective, [&expected], "round {round}");
                vault.assert_like_fresh(&results[0].0, CONFIG, "simultaneous");
            }
        }
    }

    #[test]
    fn lock_timeout_names_the_other_process() {
        let vault = TempVault::sample();
        let (writer, _) = vault.refresh(CONFIG);
        vault.write("notes/a.md", "edited");
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (mut conn, walk) = vault.walk(CONFIG);
        conn.busy_timeout(Duration::from_millis(20)).unwrap();
        let error = update(&mut conn, &vault.0, &parse(CONFIG), walk).unwrap_err();
        assert!(matches!(error, Error::Index(_)));
        assert_eq!(
            error.to_string(),
            "another fzk process is updating the index"
        );
    }

    #[test]
    fn unchanged_refresh_does_not_wait_for_a_writer() {
        let vault = TempVault::sample();
        let (writer, _) = vault.refresh(CONFIG);
        set_refreshed_at_to(&vault, 7);
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| sender.send(vault.refresh(CONFIG)).unwrap());
            let started = Instant::now();
            let result = receiver.recv_timeout(Duration::from_secs(20));
            writer.execute_batch("ROLLBACK").unwrap();
            let (conn, stats) = result.unwrap_or_else(|_| panic!("waited {:?}", started.elapsed()));
            assert_eq!(stats, NOTHING_CHANGED);
            assert_eq!(refreshed_at(&conn), 7);
            assert_eq!(rows(&conn, "PRAGMA busy_timeout"), ["60000"]);
        });
    }
}
