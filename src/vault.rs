//! Finds the vault root and lists its files.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::output;
use crate::parallel::{self, Worker};
use crate::text::nfc;

/// The numbers are the values of the `file.kind` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum Kind {
    Note = 0,
    Excluded = 1,
    Attachment = 2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Relative to the vault root, in the original spelling with `/` separators.
    pub path: String,
    pub kind: Kind,
    pub mtime_ns: i64,
    /// The time of the last change to the content or metadata, which programs cannot set. It
    /// reveals an edit that keeps the size and restores the modification time. Always 0 where
    /// the standard library does not provide it, such as on Windows.
    pub ctime_ns: i64,
    pub size: i64,
}

#[derive(Debug)]
pub struct Scan {
    /// Unix time taken before the walk.
    pub started_ns: i64,
    pub entries: Vec<Entry>,
}

/// The nearest ancestor of `cwd` (or `cwd` itself) with `fzk.toml`, or else the nearest one
/// with `.git`. `cwd` must be absolute.
pub fn find_root(cwd: &Path) -> Result<PathBuf> {
    let mut git_root = None;
    for dir in cwd.ancestors() {
        if has_marker(dir, "fzk.toml")? {
            return Ok(dir.to_path_buf());
        }
        if git_root.is_none() && has_marker(dir, ".git")? {
            git_root = Some(dir);
        }
    }
    git_root.map(Path::to_path_buf).ok_or_else(|| {
        Error::Config(format!(
            "no vault found: neither {} nor any parent folder has fzk.toml or .git",
            cwd.display()
        ))
    })
}

/// Fails unless `dir` itself has `fzk.toml` or `.git`, so that a mistyped path does not get an
/// index.
pub fn check_root(dir: &Path) -> Result<()> {
    fs::metadata(dir).map_err(|source| Error::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    if has_marker(dir, "fzk.toml")? || has_marker(dir, ".git")? {
        return Ok(());
    }
    Err(Error::Config(format!(
        "{} is not a vault root: it has no fzk.toml or .git",
        dir.display()
    )))
}

fn has_marker(dir: &Path, marker: &str) -> Result<bool> {
    let path = dir.join(marker);
    path.try_exists()
        .map_err(|source| Error::Io { path, source })
}

/// Lists the files of the vault, sorted by path.
pub fn scan(root: &Path, config: &Config) -> Result<Scan> {
    let started_ns = now_ns();
    let mut entries = Vec::new();
    for_each_file(root, config, Ok, |entry| {
        entries.push(entry);
        Ok(())
    })?;
    entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(Scan {
        started_ns,
        entries,
    })
}

/// Files per job. A larger folder is split, so that one folder with most of the notes does
/// not keep a single worker busy.
const FILES_PER_JOB: usize = 1000;

enum Job {
    ListDir(String),
    Visit(Vec<String>),
}

/// Runs `visit` on worker threads for each file of the vault, and `sink` on the calling
/// thread with the results, both in no fixed order.
///
/// Each file is visited soon after its folder is listed. In a vault with more files than the
/// file system caches, a separate pass over all files would load their metadata again.
pub fn for_each_file<R: Send>(
    root: &Path,
    config: &Config,
    visit: impl Fn(Entry) -> Result<R> + Sync,
    sink: impl FnMut(R) -> Result<()>,
) -> Result<()> {
    let run = |job, worker: &Worker<Job, R>| {
        let files = match job {
            Job::Visit(files) => files,
            Job::ListDir(dir) => {
                let mut files = Vec::new();
                list_dir(root, &dir, |item| match item {
                    Item::Dir(path) => worker.add(Job::ListDir(path)),
                    Item::File(path) => {
                        files.push(path);
                        if files.len() == FILES_PER_JOB {
                            worker.add(Job::Visit(mem::take(&mut files)));
                        }
                    }
                })?;
                files
            }
        };
        for path in files {
            if let Some(entry) = stat_file(root, path, &config.exclude)?
                && !worker.send(visit(entry)?)
            {
                break;
            }
        }
        Ok(())
    };
    parallel::run_jobs(Job::ListDir(String::new()), run, sink)
}

/// A path relative to the vault root.
enum Item {
    Dir(String),
    File(String),
}

/// Calls `found` for each folder and regular file in `dir` that is not hidden.
fn list_dir(root: &Path, dir: &str, mut found: impl FnMut(Item)) -> Result<()> {
    // Joining an empty path would add a trailing slash to error messages.
    let dir_path = if dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(dir)
    };
    let dir_error = |source| Error::Io {
        path: dir_path.clone(),
        source,
    };
    let listing = match fs::read_dir(&dir_path) {
        // A missing root is an error: an empty scan would remove every note from the index.
        Err(error) if !dir.is_empty() && has_vanished(&error) => return Ok(()),
        listing => listing.map_err(dir_error)?,
    };
    for item in listing {
        let item = item.map_err(dir_error)?;
        let name = item.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        // Does not follow symbolic links.
        let file_type = match item.file_type() {
            Err(error) if has_vanished(&error) => continue,
            file_type => file_type.map_err(|source| Error::Io {
                path: item.path(),
                source,
            })?,
        };
        if !file_type.is_dir() && !file_type.is_file() {
            continue;
        }
        let Some(path) = child_path(dir, &name) else {
            output::print_warning(&format!(
                "skipped {}: the name is not UTF-8",
                item.path().display()
            ));
            continue;
        };
        if file_type.is_dir() {
            found(Item::Dir(path));
        } else {
            found(Item::File(path));
        }
    }
    Ok(())
}

/// `None` when `name` is not UTF-8.
fn child_path(dir: &str, name: &OsStr) -> Option<String> {
    let name = name.to_str()?;
    Some(if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    })
}

/// `None` when `path` is no longer a regular file.
fn stat_file(root: &Path, path: String, exclude: &BTreeSet<String>) -> Result<Option<Entry>> {
    let full_path = root.join(&path);
    let stated =
        fs::symlink_metadata(&full_path).and_then(|metadata| Ok((metadata.modified()?, metadata)));
    match stated {
        Ok((modified, metadata)) => Ok(Metadata::is_file(&metadata).then(|| Entry {
            kind: kind_of(&path, exclude),
            path,
            mtime_ns: unix_ns(modified),
            ctime_ns: ctime_ns(&metadata),
            size: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
        })),
        Err(error) if has_vanished(&error) => Ok(None),
        Err(source) => Err(Error::Io {
            path: full_path,
            source,
        }),
    }
}

#[cfg(unix)]
fn ctime_ns(metadata: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;

    metadata
        .ctime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.ctime_nsec())
}

#[cfg(not(unix))]
fn ctime_ns(_metadata: &Metadata) -> i64 {
    0
}

fn kind_of(path: &str, exclude: &BTreeSet<String>) -> Kind {
    if !path.ends_with(".md") {
        Kind::Attachment
    } else if exclude.contains(&nfc(path)) {
        Kind::Excluded
    } else {
        Kind::Note
    }
}

/// Whether the file, or a directory above it, was removed or replaced after it was listed.
fn has_vanished(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The current Unix time.
pub fn now_ns() -> i64 {
    unix_ns(SystemTime::now())
}

/// Nanoseconds from the Unix epoch, negative before 1970. Saturates outside the range of
/// `i64`, which is about 1678 to 2262.
fn unix_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
        Err(before) => i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |nanos| -nanos),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{File, Permissions};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    const NFC_NAME: &str = "한글";
    const NFD_NAME: &str = "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}";

    /// A directory that is removed on drop. The name is short because a socket path has a
    /// small length limit.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> TempDir {
            static COUNT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "fzk-{}-{}-{}",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed),
                unix_ns(SystemTime::now()),
            ));
            fs::create_dir(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn file(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// Restores the permissions on drop, so that the directory can be removed.
    struct Mode(PathBuf);

    impl Mode {
        fn set(path: PathBuf, mode: u32) -> Mode {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            Mode(path)
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn walk(root: &Path, exclude: &BTreeSet<String>) -> Result<Scan> {
        let mut config = Config::parse("").unwrap();
        config.exclude = exclude.clone();
        scan(root, &config)
    }

    fn excluding(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    fn kinds(scan: &Scan) -> Vec<(&str, Kind)> {
        scan.entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect()
    }

    fn paths(vault: &TempDir) -> Vec<String> {
        let scan = walk(vault.path(), &BTreeSet::new()).unwrap();
        scan.entries.into_iter().map(|entry| entry.path).collect()
    }

    #[test]
    fn root_with_config_wins_over_a_nearer_git() {
        let temp = TempDir::new();
        temp.file("vault/fzk.toml", "");
        temp.dir("vault/repo/.git");
        let cwd = temp.dir("vault/repo/sub");
        assert_eq!(find_root(&cwd).unwrap(), temp.path().join("vault"));
    }

    #[test]
    fn root_is_the_nearest_config() {
        let temp = TempDir::new();
        temp.file("fzk.toml", "");
        temp.file("inner/fzk.toml", "");
        let inner = temp.path().join("inner");
        assert_eq!(find_root(&inner).unwrap(), inner);
    }

    #[test]
    fn root_falls_back_to_the_nearest_git_directory_or_file() {
        let temp = TempDir::new();
        temp.dir(".git");
        temp.file("worktree/.git", "gitdir: elsewhere");
        let cwd = temp.dir("worktree/a/b");
        assert_eq!(find_root(&cwd).unwrap(), temp.path().join("worktree"));
        assert_eq!(find_root(temp.path()).unwrap(), temp.path());
    }

    #[test]
    fn missing_root_error_explains_both_markers() {
        let temp = TempDir::new();
        let message = find_root(temp.path()).unwrap_err().to_string();
        for expected in ["fzk.toml", ".git", temp.path().to_str().unwrap()] {
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn walk_classifies_nested_files_in_path_order() {
        let vault = TempDir::new();
        for path in [
            "z.md",
            "a/b/c/deep.md",
            "a/image.png",
            "a/upper.MD",
            "a-b.md",
            "README.md",
            "a/README.md",
            "data.txt",
        ] {
            vault.file(path, "12345");
        }
        vault.dir("empty");
        let exclude = excluding(&["README.md", "data.txt"]);
        let scan = walk(vault.path(), &exclude).unwrap();
        assert_eq!(
            kinds(&scan),
            [
                ("README.md", Kind::Excluded),
                ("a-b.md", Kind::Note),
                ("a/README.md", Kind::Note),
                ("a/b/c/deep.md", Kind::Note),
                ("a/image.png", Kind::Attachment),
                ("a/upper.MD", Kind::Attachment),
                ("data.txt", Kind::Attachment),
                ("z.md", Kind::Note),
            ]
        );
        assert!(scan.entries.iter().all(|entry| entry.size == 5));
    }

    #[test]
    fn walk_returns_more_files_than_the_channel_holds() {
        let vault = TempDir::new();
        for i in 0..3000 {
            vault.file(&format!("{}/{i:04}.md", i % 7), "");
        }
        let found = paths(&vault);
        assert_eq!(found.len(), 3000);
        assert!(found.is_sorted());
    }

    #[test]
    fn walk_splits_large_folders_without_losing_files() {
        for count in [
            FILES_PER_JOB - 1,
            FILES_PER_JOB,
            FILES_PER_JOB + 1,
            2 * FILES_PER_JOB + 7,
        ] {
            let vault = TempDir::new();
            let expected: Vec<String> = (0..count).map(|i| format!("{i:04}.md")).collect();
            for name in &expected {
                vault.file(name, "");
            }
            assert_eq!(paths(&vault), expected);
        }
    }

    #[test]
    fn walk_skips_hidden_names() {
        let vault = TempDir::new();
        vault.file(".hidden.md", "");
        vault.file(".git/config", "");
        vault.file("a/.fzk/index.db", "");
        vault.file("a/.b.md", "");
        vault.file("a/c.md", "");
        assert_eq!(paths(&vault), ["a/c.md"]);
    }

    #[test]
    fn walk_does_not_follow_symbolic_links() {
        let outside = TempDir::new();
        outside.file("secret.md", "");
        let vault = TempDir::new();
        let note = vault.file("a/note.md", "");
        symlink(&note, vault.path().join("file-link.md")).unwrap();
        symlink(outside.path(), vault.path().join("outside-link")).unwrap();
        symlink(vault.path(), vault.path().join("a/cycle")).unwrap();
        symlink("self", vault.path().join("self")).unwrap();
        symlink("missing", vault.path().join("dangling.md")).unwrap();
        assert_eq!(paths(&vault), ["a/note.md"]);
    }

    #[test]
    fn walk_skips_sockets() {
        let vault = TempDir::new();
        let _listener = UnixListener::bind(vault.path().join("s.md")).unwrap();
        vault.file("a.md", "");
        assert_eq!(paths(&vault), ["a.md"]);
    }

    #[test]
    fn walk_keeps_the_spelling_and_excludes_by_nfc() {
        assert_eq!(nfc(NFD_NAME), NFC_NAME);
        for name in [NFC_NAME, NFD_NAME] {
            let vault = TempDir::new();
            vault.file(&format!("{name}/{name}.md"), "");
            vault.file(&format!("{name}/other.md"), "");
            let exclude = excluding(&[&format!("{NFC_NAME}/{NFC_NAME}.md")]);
            let scan = walk(vault.path(), &exclude).unwrap();
            assert_eq!(
                kinds(&scan),
                [
                    (format!("{name}/other.md").as_str(), Kind::Note),
                    (format!("{name}/{name}.md").as_str(), Kind::Excluded),
                ]
            );
        }
    }

    #[test]
    fn walk_reports_the_modification_time_before_and_after_1970() {
        let vault = TempDir::new();
        let before = vault.file("before.md", "");
        let after = vault.file("after.md", "");
        let set = |path: &Path, time| {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        set(&before, UNIX_EPOCH - Duration::new(10, 250));
        set(&after, UNIX_EPOCH + Duration::new(10, 250));
        let scan = walk(vault.path(), &BTreeSet::new()).unwrap();
        let times: Vec<i64> = scan.entries.iter().map(|entry| entry.mtime_ns).collect();
        assert_eq!(times, [10_000_000_250, -10_000_000_250]);
    }

    #[test]
    fn walk_reports_the_change_time() {
        let vault = TempDir::new();
        // File systems can take the time from a clock that is a few milliseconds behind.
        let before = unix_ns(SystemTime::now() - Duration::from_secs(1));
        let path = vault.file("a.md", "");
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH).unwrap();
        let scan = walk(vault.path(), &BTreeSet::new()).unwrap();
        let after = unix_ns(SystemTime::now() + Duration::from_secs(1));
        assert_eq!(scan.entries[0].mtime_ns, 0);
        assert!((before..=after).contains(&scan.entries[0].ctime_ns));
    }

    #[test]
    fn unix_ns_is_signed_and_saturates() {
        let far = Duration::from_secs(20_000_000_000);
        assert_eq!(unix_ns(UNIX_EPOCH), 0);
        assert_eq!(unix_ns(UNIX_EPOCH - Duration::from_nanos(1)), -1);
        assert_eq!(unix_ns(UNIX_EPOCH + far), i64::MAX);
        assert_eq!(unix_ns(UNIX_EPOCH - far), i64::MIN);
    }

    #[test]
    fn walk_takes_the_start_time_first() {
        let vault = TempDir::new();
        vault.file("a.md", "");
        let before = unix_ns(SystemTime::now());
        let scan = walk(vault.path(), &BTreeSet::new()).unwrap();
        assert!(before <= scan.started_ns);
        assert!(scan.started_ns <= unix_ns(SystemTime::now()));
    }

    #[test]
    fn walk_of_a_missing_root_is_an_error() {
        let temp = TempDir::new();
        let root = temp.path().join("missing");
        let error = walk(&root, &BTreeSet::new()).unwrap_err();
        assert!(matches!(error, Error::Io { path, .. } if path == root));
    }

    #[test]
    fn unreadable_directory_stops_the_walk() {
        let vault = TempDir::new();
        vault.file("a.md", "");
        let locked = vault.dir("locked");
        let _mode = Mode::set(locked.clone(), 0o000);
        let error = walk(vault.path(), &BTreeSet::new()).unwrap_err();
        assert!(matches!(error, Error::Io { path, .. } if path == locked));
    }

    #[test]
    fn file_that_cannot_be_stated_stops_the_walk() {
        let vault = TempDir::new();
        let note = vault.file("locked/a.md", "");
        // Listing needs only read permission, and stat needs search permission.
        let _mode = Mode::set(vault.path().join("locked"), 0o400);
        let error = walk(vault.path(), &BTreeSet::new()).unwrap_err();
        assert!(matches!(error, Error::Io { path, .. } if path == note));
    }

    #[test]
    fn vanished_files_and_directories_are_skipped() {
        let vault = TempDir::new();
        vault.file("file.md", "");
        vault.dir("now-a-directory.md");
        let exclude = BTreeSet::new();
        for path in ["gone.md", "file.md/below.md", "now-a-directory.md"] {
            assert_eq!(
                stat_file(vault.path(), path.to_string(), &exclude).unwrap(),
                None
            );
        }
        for dir in ["gone", "file.md"] {
            list_dir(vault.path(), dir, |_| panic!("{dir} has no items")).unwrap();
        }
    }

    #[test]
    fn child_path_rejects_names_that_are_not_utf8() {
        let invalid = OsStr::from_bytes(b"\xff.md");
        assert_eq!(child_path("", invalid), None);
        assert_eq!(child_path("a", invalid), None);
        assert_eq!(child_path("", OsStr::new("b.md")).unwrap(), "b.md");
        assert_eq!(child_path("a", OsStr::new("b.md")).unwrap(), "a/b.md");
    }

    #[test]
    fn walk_skips_names_that_are_not_utf8() {
        let vault = TempDir::new();
        vault.file("a.md", "");
        // APFS refuses such a name, and then there is nothing to skip.
        let _ = fs::write(vault.path().join(OsStr::from_bytes(b"\xff.md")), "");
        assert_eq!(paths(&vault), ["a.md"]);
    }
}
