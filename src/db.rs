//! The index database: connection, schema, and shared SQL.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, params};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::field::{FieldType, Scalar};

pub const SCHEMA_VERSION: i64 = 2;

const BUSY_TIMEOUT: Duration = Duration::from_secs(60);
const WAL_RETRY_LIMIT: Duration = Duration::from_secs(5);
const WAL_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// Negative values are KiB, so this is 64 MiB.
const CACHE_SIZE: i64 = -65536;

/// Whether the target of link `l` does not exist.
pub const BROKEN_LINK: &str = "\
((l.by_path = 0 AND NOT EXISTS (SELECT 1 FROM file t WHERE t.key = l.target))
 OR (l.by_path = 1 AND NOT EXISTS (SELECT 1 FROM file t WHERE t.path_nfc = l.target)))";

/// Whether note `n` has no wikilinks to or from other notes.
pub const ORPHAN: &str = "\
(n.id NOT IN (SELECT l.src FROM link l
     JOIN file t ON t.key = l.target AND t.kind = 0
     WHERE l.from_other_note = 1)
 AND n.key NOT IN (SELECT l.target FROM link l WHERE l.from_other_note = 1))";

/// Adds a link of the file with id `?1`, which must already be in `file`: its line `?2`,
/// target `?3`, and `by_path` `?4`. Every insert into `link` must use this, because it is the
/// only place that computes `from_other_note`.
pub const INSERT_LINK: &str = "\
INSERT INTO link (src, line, target, by_path, from_other_note)
SELECT s.id, ?2, ?3, ?4, ?4 = 0 AND s.kind = 0 AND s.key <> ?3 FROM file s WHERE s.id = ?1";

pub fn index_path(root: &Path) -> PathBuf {
    root.join(".fzk").join("index.db")
}

/// Opens the index for writing. Creates `.fzk/`, its `.gitignore`, and the database when
/// they are missing.
pub fn open(root: &Path) -> Result<Connection> {
    create_index_dir(&root.join(".fzk"))?;
    let conn = Connection::open(index_path(root))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    switch_to_wal(&conn)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "cache_size", CACHE_SIZE)?;
    Ok(conn)
}

fn create_index_dir(dir: &Path) -> Result<()> {
    ignore_existing(fs::create_dir(dir)).map_err(|source| Error::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    let gitignore = dir.join(".gitignore");
    let written = File::create_new(&gitignore).and_then(|mut file| file.write_all(b"*\n"));
    ignore_existing(written).map_err(|source| Error::Io {
        path: gitignore,
        source,
    })
}

fn ignore_existing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// SQLite can report `SQLITE_BUSY` here without waiting for the busy timeout, when several
/// connections switch a new database at the same time.
fn switch_to_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + WAL_RETRY_LIMIT;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(error)
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                thread::sleep(WAL_RETRY_INTERVAL);
            }
            result => return Ok(result?),
        }
    }
}

/// Opens the index for `--no-refresh`. Never creates `.fzk/` or `index.db`, and never
/// changes the index: when it is missing, returns an `Error::Index` that suggests
/// `fzk index`. SQLite may still create its `-wal` and `-shm` files. Do not open with
/// `immutable=1`, which would skip the locking that concurrent indexing needs.
pub fn open_existing(root: &Path) -> Result<Connection> {
    let path = index_path(root);
    match path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            return Err(Error::Index(format!(
                "no index at {}; run `fzk index` to create it",
                path.display()
            )));
        }
        Err(source) => return Err(Error::Io { path, source }),
    }
    // Read-only, because closing the last writable connection moves the WAL into `index.db`.
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "cache_size", CACHE_SIZE)?;
    Ok(conn)
}

/// Whether the index has the current schema version and configuration fingerprint. A
/// reader must call this in the same read transaction as its queries, because another
/// process can rebuild the index with other fields in between.
pub fn is_current(conn: &Connection, config: &Config) -> Result<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    // Another version, including an empty database, may have no `meta` table.
    if version != SCHEMA_VERSION {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM meta WHERE key = 'fingerprint' AND value = ?)",
        [config.fingerprint()],
        |row| row.get(0),
    )?)
}

/// Records the schema version and configuration fingerprint that `is_current` compares.
/// Call it in the transaction that rebuilds the index.
pub fn mark_current(conn: &Connection, config: &Config) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('fingerprint', ?)",
        params![config.fingerprint()],
    )?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

/// Creates the tables in a database that has none. Column `f<i>` of `file` holds the field
/// at position `i` in `Config::fields`. `from_other_note` of `link` is 1 for a wikilink from a
/// note to a name other than its own, and saves `ORPHAN` a read of the wide `file` row of
/// every link.
pub fn create_tables(conn: &Connection, config: &Config) -> Result<()> {
    let field_columns: String = config
        .fields
        .values()
        .enumerate()
        .map(|(index, field_type)| format!(",\n  f{index} {}", column_type(field_type)))
        .collect();
    conn.execute_batch(&format!(
        "\
CREATE TABLE meta (key TEXT PRIMARY KEY, value) WITHOUT ROWID;
CREATE TABLE file (
  id       INTEGER PRIMARY KEY,
  path     TEXT NOT NULL,
  mtime_ns INTEGER NOT NULL,
  ctime_ns INTEGER NOT NULL,
  size     INTEGER NOT NULL,
  recheck  INTEGER NOT NULL,
  kind     INTEGER NOT NULL,
  key      TEXT NOT NULL,
  path_nfc TEXT NOT NULL,
  fm       TEXT{field_columns}
);
CREATE TABLE list_item (note INTEGER NOT NULL, field INTEGER NOT NULL, value NOT NULL);
CREATE TABLE link (
  src             INTEGER NOT NULL,
  line            INTEGER NOT NULL,
  target          TEXT NOT NULL,
  by_path         INTEGER NOT NULL,
  from_other_note INTEGER NOT NULL
);
CREATE TABLE problem (
  note    INTEGER NOT NULL,
  line    INTEGER NOT NULL,
  field   TEXT,
  message TEXT NOT NULL
);"
    ))?;
    Ok(())
}

fn column_type(field_type: &FieldType) -> &'static str {
    match field_type {
        FieldType::One(Scalar::String | Scalar::Date(_)) => "TEXT",
        // Without a declared type, SQLite keeps integers and decimals as they are.
        FieldType::One(Scalar::Number) => "",
        FieldType::One(Scalar::Bool) => "INTEGER",
        // The number of items, which are in `list_item`.
        FieldType::List(_) => "INTEGER",
    }
}

/// Separate from `create_tables`, because a rebuild is faster when it loads the rows first.
pub fn create_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "\
CREATE INDEX file_key       ON file(key, kind);
CREATE INDEX file_path      ON file(path_nfc);
CREATE INDEX list_by_value  ON list_item(field, value, note);
CREATE INDEX list_by_note   ON list_item(note);
CREATE INDEX link_by_target ON link(target, by_path, src, from_other_note);
CREATE INDEX link_by_src    ON link(src);
CREATE INDEX problem_note   ON problem(note);",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use rusqlite::types::Value;

    use super::*;
    use crate::vault::Kind;

    const EVERY_TYPE: &str = r#"
        [frontmatter.types]
        a_string = 'string'
        b_number = 'number'
        c_bool = 'bool'
        d_date = 'date("YYYY", "YYYY-MM-DD")'
        e_strings = 'list(string)'
        f_numbers = 'list(number)'
        g_bools = 'list(bool)'
        h_dates = 'list(date("YYYY"))'
        "제목" = 'string'
    "#;

    /// A new empty vault that is removed on drop, also when a test fails.
    struct TempVault(PathBuf);

    impl TempVault {
        fn new(name: &str) -> Self {
            let unique = format!("fzk-db-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(unique);
            fs::create_dir(&path).unwrap();
            TempVault(path)
        }

        fn with_index_file(name: &str, content: &[u8]) -> Self {
            let vault = TempVault::new(name);
            fs::create_dir(vault.0.join(".fzk")).unwrap();
            fs::write(index_path(&vault.0), content).unwrap();
            vault
        }
    }

    impl Drop for TempVault {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(toml: &str) -> Config {
        Config::parse(toml).unwrap()
    }

    fn build(conn: &Connection, config: &Config) {
        create_tables(conn, config).unwrap();
        create_indexes(conn).unwrap();
        mark_current(conn, config).unwrap();
    }

    fn memory_index(toml: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        build(&conn, &config(toml));
        conn
    }

    fn strings(conn: &Connection, sql: &str) -> Vec<String> {
        conn.prepare(sql)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn pragma(conn: &Connection, name: &str) -> Value {
        conn.pragma_query_value(None, name, |row| row.get(0))
            .unwrap()
    }

    fn sqlite_code<T>(result: Result<T>) -> ErrorCode {
        match result {
            Err(Error::Sql(error)) => error.sqlite_error_code().unwrap(),
            Err(other) => panic!("not an SQL error: {other}"),
            Ok(_) => panic!("no error"),
        }
    }

    fn add_file(conn: &Connection, path: &str, kind: Kind) {
        let name = path.rsplit('/').next().unwrap();
        conn.execute(
            "INSERT INTO file (path, mtime_ns, ctime_ns, size, recheck, kind, key, path_nfc)
             VALUES (?1, 0, 0, 0, 0, ?2, ?3, ?1)",
            params![path, kind as i64, name.strip_suffix(".md").unwrap_or(name)],
        )
        .unwrap();
    }

    fn add_link(conn: &Connection, src_path: &str, target: &str, by_path: bool) {
        let src: i64 = conn
            .query_row("SELECT id FROM file WHERE path = ?", [src_path], |row| {
                row.get(0)
            })
            .unwrap();
        conn.execute(INSERT_LINK, params![src, 1, target, by_path])
            .unwrap();
    }

    fn orphans(conn: &Connection) -> Vec<String> {
        strings(
            conn,
            &format!("SELECT n.path FROM file n WHERE n.kind = 0 AND {ORPHAN} ORDER BY n.path"),
        )
    }

    fn broken_targets(conn: &Connection) -> Vec<String> {
        strings(
            conn,
            &format!("SELECT l.target FROM link l WHERE {BROKEN_LINK} ORDER BY l.target"),
        )
    }

    // Schema

    #[test]
    fn file_has_one_column_per_field() {
        const FIXED: [&str; 10] = [
            "id INTEGER",
            "path TEXT",
            "mtime_ns INTEGER",
            "ctime_ns INTEGER",
            "size INTEGER",
            "recheck INTEGER",
            "kind INTEGER",
            "key TEXT",
            "path_nfc TEXT",
            "fm TEXT",
        ];
        for (toml, fields) in [
            ("[frontmatter.types]", vec!["f0 INTEGER"]),
            ("", vec!["f0 TEXT", "f1 INTEGER", "f2 TEXT"]),
            (
                EVERY_TYPE,
                vec![
                    "f0 TEXT",
                    "f1 ",
                    "f2 INTEGER",
                    "f3 TEXT",
                    "f4 INTEGER",
                    "f5 INTEGER",
                    "f6 INTEGER",
                    "f7 INTEGER",
                    "f8 INTEGER",
                    "f9 TEXT",
                ],
            ),
        ] {
            let conn = memory_index(toml);
            let columns = strings(
                &conn,
                "SELECT name || ' ' || type FROM pragma_table_info('file') ORDER BY cid",
            );
            assert_eq!(columns, [FIXED.to_vec(), fields].concat(), "{toml}");
        }
    }

    #[test]
    fn schema_has_every_table_and_index_but_no_field_name() {
        let conn = memory_index(EVERY_TYPE);
        assert_eq!(
            strings(
                &conn,
                "SELECT name FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type DESC, name"
            ),
            [
                "file",
                "link",
                "list_item",
                "meta",
                "problem",
                "file_key",
                "file_path",
                "link_by_src",
                "link_by_target",
                "list_by_note",
                "list_by_value",
                "problem_note",
            ]
        );
        let sql = strings(&conn, "SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL").concat();
        for name in config(EVERY_TYPE).fields.keys() {
            assert!(!sql.contains(name.as_str()), "{name}");
        }
    }

    #[test]
    fn columns_keep_the_type_of_stored_values() {
        let config = config(EVERY_TYPE);
        let conn = memory_index(EVERY_TYPE);
        for (field, text, expected) in [
            ("a_string", "1984", Value::Text("1984".into())),
            ("a_string", "1.50", Value::Text("1.50".into())),
            ("b_number", "1984", Value::Integer(1984)),
            ("b_number", "1.5", Value::Real(1.5)),
            ("b_number", "2.0", Value::Real(2.0)),
            ("c_bool", "true", Value::Integer(1)),
            ("d_date", "2017", Value::Text("2017".into())),
            ("d_date", "2026-03-14", Value::Text("2026-03-14".into())),
            ("e_strings", "1984", Value::Text("1984".into())),
            ("f_numbers", "1984", Value::Integer(1984)),
            ("f_numbers", "1.5", Value::Real(1.5)),
            ("g_bools", "false", Value::Integer(0)),
            ("h_dates", "2017", Value::Text("2017".into())),
        ] {
            let index = config.field_index(field).unwrap();
            let (scalar, insert, select) = match &config.fields[field] {
                FieldType::One(scalar) => (
                    scalar,
                    format!(
                        "INSERT INTO file (path, mtime_ns, ctime_ns, size, recheck, kind, key, path_nfc, \
                         f{index}) VALUES ('', 0, 0, 0, 0, 0, '', '', ?)"
                    ),
                    format!("SELECT f{index} FROM file WHERE id = ?"),
                ),
                FieldType::List(scalar) => (
                    scalar,
                    format!("INSERT INTO list_item (note, field, value) VALUES (1, {index}, ?)"),
                    "SELECT value FROM list_item WHERE rowid = ?".to_string(),
                ),
            };
            let value = Value::from(scalar.read(text, true).unwrap().sql);
            assert_eq!(value, expected, "{field}: {text}");
            conn.execute(&insert, [&value]).unwrap();
            let stored: Value = conn
                .query_row(&select, [conn.last_insert_rowid()], |row| row.get(0))
                .unwrap();
            assert_eq!(stored, expected, "{field}: {text}");
        }
    }

    #[test]
    fn tables_are_replaced_inside_one_transaction() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE file (id TEXT, other TEXT);
             CREATE INDEX file_key ON file(other);
             CREATE TABLE obsolete (x);
             INSERT INTO file VALUES ('a', 'b');
             PRAGMA user_version = 99;",
        )
        .unwrap();

        let rebuild = |conn: &Connection, config: &Config| {
            for table in strings(conn, "SELECT name FROM sqlite_schema WHERE type = 'table'") {
                conn.execute_batch(&format!("DROP TABLE {table}")).unwrap();
            }
            build(conn, config);
        };

        let default = config("");
        let transaction = conn.transaction().unwrap();
        rebuild(&transaction, &default);
        assert!(!transaction.is_autocommit());
        transaction.rollback().unwrap();
        assert_eq!(strings(&conn, "SELECT other FROM file"), ["b"]);
        assert_eq!(pragma(&conn, "user_version"), Value::Integer(99));

        for config in [default, config(EVERY_TYPE)] {
            let transaction = conn.transaction().unwrap();
            rebuild(&transaction, &config);
            transaction.commit().unwrap();
            assert!(is_current(&conn, &config).unwrap());
        }
    }

    #[test]
    fn index_is_current_only_with_the_same_version_and_fingerprint() {
        let conn = Connection::open_in_memory().unwrap();
        let current = config("");
        assert!(!is_current(&conn, &current).unwrap(), "empty database");

        create_tables(&conn, &current).unwrap();
        assert!(!is_current(&conn, &current).unwrap(), "no version");
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        assert!(!is_current(&conn, &current).unwrap(), "no fingerprint");

        mark_current(&conn, &current).unwrap();
        assert!(is_current(&conn, &current).unwrap());
        let other = config("exclude = ['a.md']");
        assert!(!is_current(&conn, &other).unwrap(), "other fingerprint");
        mark_current(&conn, &other).unwrap();
        assert!(is_current(&conn, &other).unwrap());

        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        assert!(!is_current(&conn, &other).unwrap(), "other version");
    }

    // Predicates

    #[test]
    fn names_that_look_like_numbers_stay_text() {
        let conn = memory_index("");
        for path in ["007.md", "1.50.md"] {
            add_file(&conn, path, Kind::Note);
        }
        add_link(&conn, "007.md", "1.50", false);
        add_link(&conn, "1.50.md", "007", false);
        assert_eq!(broken_targets(&conn), [""; 0]);
        assert_eq!(orphans(&conn), [""; 0]);

        add_link(&conn, "007.md", "7", false);
        add_link(&conn, "007.md", "1.5", false);
        assert_eq!(broken_targets(&conn), ["1.5", "7"]);
    }

    #[test]
    fn links_are_broken_only_when_no_file_matches() {
        let conn = memory_index("");
        add_file(&conn, "a/note.md", Kind::Note);
        add_file(&conn, "a/twin.md", Kind::Note);
        add_file(&conn, "b/twin.md", Kind::Note);
        add_file(&conn, "인덱싱-성능.md", Kind::Note);
        add_file(&conn, "README.md", Kind::Excluded);
        add_file(&conn, "img/사진.png", Kind::Attachment);

        for target in ["note", "twin", "인덱싱-성능", "README", "사진.png"] {
            add_link(&conn, "a/note.md", target, false);
        }
        for target in ["a/note.md", "인덱싱-성능.md", "README.md", "img/사진.png"] {
            add_link(&conn, "a/note.md", target, true);
        }
        assert_eq!(broken_targets(&conn), [""; 0]);

        // A name is not a path, and a path is not a name.
        add_link(&conn, "a/note.md", "a/twin.md", false);
        add_link(&conn, "a/note.md", "note", true);
        add_link(&conn, "a/note.md", "Note", false);
        add_link(&conn, "a/note.md", "사진", false);
        add_link(&conn, "README.md", "없는-노트", false);
        add_link(&conn, "README.md", "missing.md", true);
        assert_eq!(
            broken_targets(&conn),
            [
                "Note",
                "a/twin.md",
                "missing.md",
                "note",
                "사진",
                "없는-노트"
            ]
        );
    }

    #[test]
    fn only_wikilinks_between_different_notes_prevent_orphans() {
        // Each case adds links to the same files: (source path, target, by path).
        type Links = &'static [(&'static str, &'static str, bool)];
        const ALL: [&str; 5] = ["a.md", "b.md", "x/twin.md", "y/twin.md", "한글.md"];
        let cases: [(&str, Links, &[&str]); 12] = [
            ("no links", &[], &ALL),
            (
                "both ends of a link",
                &[("a.md", "b", false)],
                &["x/twin.md", "y/twin.md", "한글.md"],
            ),
            (
                "Korean target",
                &[("a.md", "한글", false)],
                &["b.md", "x/twin.md", "y/twin.md"],
            ),
            (
                "Korean source",
                &[("한글.md", "a", false)],
                &["b.md", "x/twin.md", "y/twin.md"],
            ),
            (
                "every duplicate of the target",
                &[("a.md", "twin", false)],
                &["b.md", "한글.md"],
            ),
            (
                "only the duplicate that links",
                &[("x/twin.md", "a", false)],
                &["b.md", "y/twin.md", "한글.md"],
            ),
            ("self-link", &[("a.md", "a", false)], &ALL),
            (
                "link to its own name",
                &[("x/twin.md", "twin", false)],
                &ALL,
            ),
            (
                "excluded files",
                &[("README.md", "a", false), ("b.md", "README", false)],
                &ALL,
            ),
            ("attachment", &[("a.md", "img.png", false)], &ALL),
            ("link by path", &[("a.md", "b.md", true)], &ALL),
            ("broken link", &[("a.md", "missing", false)], &ALL),
        ];
        for (case, links, expected) in cases {
            let conn = memory_index("");
            for path in ALL {
                add_file(&conn, path, Kind::Note);
            }
            add_file(&conn, "README.md", Kind::Excluded);
            add_file(&conn, "img.png", Kind::Attachment);
            for (src, target, by_path) in links {
                add_link(&conn, src, target, *by_path);
            }
            assert_eq!(orphans(&conn), expected, "{case}");
        }
    }

    #[test]
    fn note_that_shares_its_name_with_an_excluded_file_is_not_an_orphan_when_linked() {
        let conn = memory_index("");
        add_file(&conn, "README.md", Kind::Excluded);
        add_file(&conn, "docs/README.md", Kind::Note);
        add_file(&conn, "a.md", Kind::Note);
        assert_eq!(orphans(&conn), ["a.md", "docs/README.md"]);
        add_link(&conn, "a.md", "README", false);
        assert_eq!(orphans(&conn), [""; 0]);
    }

    /// A row of `EXPLAIN QUERY PLAN`.
    struct PlanStep {
        id: i64,
        parent: i64,
        detail: String,
    }

    fn query_plan(conn: &Connection, sql: &str) -> Vec<PlanStep> {
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        // `raw_query` leaves the parameters unbound.
        statement
            .raw_query()
            .mapped(|row| {
                Ok(PlanStep {
                    id: row.get(0)?,
                    parent: row.get(1)?,
                    detail: row.get(3)?,
                })
            })
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Whether a full scan of `link` or `list_item` runs more than once: as an inner loop of
    /// a join, or inside a correlated subquery.
    fn repeats_a_scan(plan: &[PlanStep]) -> bool {
        let is_loop =
            |step: &PlanStep| step.detail.starts_with("SCAN") || step.detail.starts_with("SEARCH");
        plan.iter().enumerate().any(|(position, scan)| {
            let table = scan
                .detail
                .strip_prefix("SCAN ")
                .and_then(|rest| rest.split(' ').next());
            if !matches!(table, Some("l" | "link" | "list_item")) {
                return false;
            }
            let is_inner_loop = plan[..position]
                .iter()
                .any(|step| step.parent == scan.parent && is_loop(step));
            let mut parent = scan.parent;
            let mut is_correlated = false;
            while let Some(step) = plan.iter().find(|step| step.id == parent) {
                is_correlated |= step.detail.contains("CORRELATED");
                parent = step.parent;
            }
            is_inner_loop || is_correlated
        })
    }

    /// Whether a table other than `n` is read without a covering index, such as the source
    /// row of every link.
    fn reads_rows_of_other_tables(plan: &[PlanStep]) -> bool {
        plan.iter().any(|step| {
            let table = step
                .detail
                .strip_prefix("SCAN ")
                .or_else(|| step.detail.strip_prefix("SEARCH "))
                .and_then(|rest| rest.split(' ').next());
            table.is_some_and(|table| table != "n") && !step.detail.contains("COVERING INDEX")
        })
    }

    #[test]
    fn query_plans_never_scan_links_or_items_once_per_note() {
        let conn = memory_index("");
        let has = |matching: &str| {
            format!("n.id IN (SELECT note FROM list_item WHERE field = ? AND ({matching}))")
        };
        let broken = format!("n.id IN (SELECT l.src FROM link l WHERE {BROKEN_LINK})");
        let filters = [
            ("broken_links", broken.clone()),
            ("orphan", ORPHAN.to_string()),
            ("not orphan", format!("NOT {ORPHAN}")),
            ("orphan or broken_links", format!("({ORPHAN} OR {broken})")),
            (
                "links_to",
                "n.id IN (SELECT src FROM link WHERE target = ? AND by_path = 0)".to_string(),
            ),
            (
                "linked_by",
                "n.key IN (SELECT l.target FROM link l JOIN file s ON s.id = l.src \
                 WHERE s.kind = 0 AND s.key = ? AND l.by_path = 0)"
                    .to_string(),
            ),
            ("has", has("value IN (?)")),
            ("has any", has("value IN (?, ?)")),
            ("has pattern", has("value GLOB ?")),
            (
                "has all",
                format!("{} AND {}", has("value IN (?)"), has("value GLOB ?")),
            ),
        ];
        let queries = filters
            .into_iter()
            .map(|(name, filter)| {
                let sql = format!(
                    "SELECT n.path, n.fm FROM file n WHERE n.kind = 0 AND ({filter}) \
                     ORDER BY n.path_nfc, n.path"
                );
                (name, sql)
            })
            .chain([(
                "every broken link",
                format!(
                    "SELECT s.path, l.line, l.target FROM link l JOIN file s ON s.id = l.src \
                     WHERE {BROKEN_LINK}"
                ),
            )]);
        for (name, sql) in queries {
            let plan = query_plan(&conn, &sql);
            println!("{name}");
            for step in &plan {
                println!("  {} <- {}: {}", step.parent, step.id, step.detail);
            }
            assert!(!repeats_a_scan(&plan), "{name}");
            if name.contains("orphan") {
                assert!(!reads_rows_of_other_tables(&plan), "{name}");
            }
        }
    }

    #[test]
    fn plan_check_detects_repeated_scans() {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn, &config("")).unwrap();
        for sql in [
            "SELECT 1 FROM file n CROSS JOIN link l ON l.line > n.size",
            "SELECT 1 FROM file n WHERE (SELECT sum(line) FROM link l WHERE l.line < n.size) > 1",
        ] {
            assert!(repeats_a_scan(&query_plan(&conn, sql)), "{sql}");
        }
        assert!(!repeats_a_scan(&query_plan(&conn, "SELECT 1 FROM link")));
    }

    #[test]
    fn plan_check_detects_source_lookups() {
        let conn = memory_index("");
        let filter = |subquery: &str| {
            let sql = format!("SELECT 1 FROM file n WHERE n.key NOT IN ({subquery})");
            reads_rows_of_other_tables(&query_plan(&conn, &sql))
        };
        assert!(filter(
            "SELECT l.target FROM link l JOIN file s ON s.id = l.src WHERE s.kind = 0"
        ));
        assert!(filter("SELECT l.target FROM link l WHERE l.line = 1"));
        assert!(!filter("SELECT l.target FROM link l WHERE l.by_path = 0"));
    }

    // Opening

    #[test]
    fn open_creates_the_index_and_keeps_it_when_opened_again() {
        let vault = TempVault::new("open-twice");
        let config = config("");
        let gitignore = vault.0.join(".fzk/.gitignore");

        let first = open(&vault.0).unwrap();
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "*\n");
        assert!(!is_current(&first, &config).unwrap());
        assert_eq!(pragma(&first, "journal_mode"), Value::Text("wal".into()));
        assert_eq!(pragma(&first, "busy_timeout"), Value::Integer(60_000));
        assert_eq!(pragma(&first, "synchronous"), Value::Integer(1));
        assert_eq!(pragma(&first, "cache_size"), Value::Integer(-65_536));
        build(&first, &config);

        fs::write(&gitignore, "custom").unwrap();
        let second = open(&vault.0).unwrap();
        assert!(is_current(&second, &config).unwrap());
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "custom");

        drop((first, second));
        fs::remove_file(&gitignore).unwrap();
        assert!(is_current(&open(&vault.0).unwrap(), &config).unwrap());
        assert_eq!(fs::read_to_string(&gitignore).unwrap(), "*\n");
    }

    #[test]
    fn open_names_the_path_that_it_cannot_create() {
        let vault = TempVault::new("open-blocked");
        fs::write(vault.0.join(".fzk"), "").unwrap();
        let Err(Error::Io { path, .. }) = open(&vault.0) else {
            panic!("not an I/O error");
        };
        assert_eq!(path, vault.0.join(".fzk/.gitignore"));
    }

    #[test]
    fn threads_open_a_new_vault_at_the_same_time() {
        const THREADS: usize = 8;
        for round in 0..20 {
            let vault = TempVault::new(&format!("open-threads-{round}"));
            let barrier = Barrier::new(THREADS);
            thread::scope(|scope| {
                for _ in 0..THREADS {
                    scope.spawn(|| {
                        barrier.wait();
                        let conn = open(&vault.0).unwrap();
                        assert_eq!(pragma(&conn, "journal_mode"), Value::Text("wal".into()));
                    });
                }
            });
        }
    }

    #[test]
    fn open_existing_reports_a_missing_index_and_creates_nothing() {
        let vault = TempVault::new("missing");
        let assert_missing = || {
            let Err(Error::Index(message)) = open_existing(&vault.0) else {
                panic!("not an index error");
            };
            assert!(message.contains("`fzk index`"), "{message}");
        };
        assert_missing();
        assert!(!vault.0.join(".fzk").exists());

        fs::create_dir(vault.0.join(".fzk")).unwrap();
        assert_missing();
        assert_eq!(fs::read_dir(vault.0.join(".fzk")).unwrap().count(), 0);
    }

    #[test]
    fn index_opens_while_another_connection_writes() {
        let vault = TempVault::new("writer");
        let config = config("");
        let mut writer = open(&vault.0).unwrap();
        build(&writer, &config);
        add_file(&writer, "old.md", Kind::Note);

        let transaction = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        add_file(&transaction, "new.md", Kind::Note);

        let started = Instant::now();
        let paths = "SELECT path FROM file ORDER BY path";
        let reader = open_existing(&vault.0).unwrap();
        assert!(is_current(&reader, &config).unwrap());
        assert_eq!(strings(&reader, paths), ["old.md"]);
        assert!(is_current(&open(&vault.0).unwrap(), &config).unwrap());
        assert!(started.elapsed() < WAL_RETRY_LIMIT, "waited for the writer");

        transaction.commit().unwrap();
        assert_eq!(strings(&reader, paths), ["new.md", "old.md"]);
    }

    #[test]
    fn open_existing_never_changes_the_index() {
        let source = TempVault::new("read-only-source");
        let writer = open(&source.0).unwrap();
        build(&writer, &config(""));

        // The copy is what an interrupted process leaves: committed data only in the WAL.
        let vault =
            TempVault::with_index_file("read-only", &fs::read(index_path(&source.0)).unwrap());
        let wal = vault.0.join(".fzk/index.db-wal");
        fs::copy(source.0.join(".fzk/index.db-wal"), &wal).unwrap();
        let before = (
            fs::read(index_path(&vault.0)).unwrap(),
            fs::read(&wal).unwrap(),
        );

        let reader = open_existing(&vault.0).unwrap();
        assert!(is_current(&reader, &config("")).unwrap());
        assert_eq!(pragma(&reader, "busy_timeout"), Value::Integer(60_000));
        assert_eq!(
            sqlite_code(reader.execute("DELETE FROM meta", []).map_err(Error::from)),
            ErrorCode::ReadOnly
        );
        drop(reader);
        let after = (
            fs::read(index_path(&vault.0)).unwrap(),
            fs::read(&wal).unwrap(),
        );
        assert!(before == after, "the index files changed");
    }

    #[test]
    fn open_existing_reads_a_closed_index() {
        let vault = TempVault::new("closed");
        build(&open(&vault.0).unwrap(), &config(""));
        assert!(!vault.0.join(".fzk/index.db-wal").exists());
        let reader = open_existing(&vault.0).unwrap();
        assert!(is_current(&reader, &config("")).unwrap());
    }

    #[test]
    fn empty_index_file_is_not_current() {
        let vault = TempVault::with_index_file("empty-file", b"");
        let reader = open_existing(&vault.0).unwrap();
        assert!(!is_current(&reader, &config("")).unwrap());
    }

    #[test]
    fn garbage_file_is_reported_as_not_a_database() {
        for (name, content) in [
            ("garbage-short", b"garbage".to_vec()),
            ("garbage-long", b"garbage ".repeat(2000)),
        ] {
            let vault = TempVault::with_index_file(name, &content);
            assert_eq!(sqlite_code(open(&vault.0)), ErrorCode::NotADatabase);
            assert_eq!(
                sqlite_code(open_existing(&vault.0)),
                ErrorCode::NotADatabase
            );
            assert_eq!(fs::read(index_path(&vault.0)).unwrap(), content);
        }
    }

    #[test]
    fn damaged_page_is_reported_as_corrupt() {
        let vault = TempVault::new("corrupt");
        build(&open(&vault.0).unwrap(), &config(""));
        // Keeps the 100-byte database header, which opening checks.
        let mut bytes = fs::read(index_path(&vault.0)).unwrap();
        bytes[100..].fill(0xff);
        fs::write(index_path(&vault.0), bytes).unwrap();

        for open_index in [open, open_existing] {
            let result = open_index(&vault.0).and_then(|conn| is_current(&conn, &config("")));
            assert_eq!(sqlite_code(result), ErrorCode::DatabaseCorrupt);
        }
    }
}
