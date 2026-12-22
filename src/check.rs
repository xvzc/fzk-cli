//! Evaluates the vault rules against the index.

use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub path: String,
    pub line: Option<u32>,
    pub severity: Severity,
    pub rule: &'static str,
    pub message: String,
}

/// Returns the findings sorted by path, line, and rule.
#[expect(unused_variables)]
pub fn run(conn: &Connection, config: &Config) -> Result<Vec<Finding>> {
    todo!()
}
