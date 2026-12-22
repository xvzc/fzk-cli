//! Finds the vault root and lists its files.

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::Result;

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
    pub size: i64,
}

#[derive(Debug)]
pub struct Scan {
    /// Unix time taken before the walk.
    pub started_ns: i64,
    pub entries: Vec<Entry>,
}

#[expect(unused_variables)]
pub fn find_root(cwd: &Path) -> Result<PathBuf> {
    todo!()
}

#[expect(unused_variables)]
pub fn scan(root: &Path, config: &Config) -> Result<Scan> {
    todo!()
}
