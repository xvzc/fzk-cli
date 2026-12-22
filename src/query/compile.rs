//! Checks the types in a query and generates its SQL.

use std::ops::Range;

use rusqlite::types::Value;

use super::QueryError;
use super::parse::Query;
use crate::config::Config;

#[derive(Debug)]
pub struct Compiled {
    pub sql: String,
    pub params: Vec<Value>,
    /// Note names to look up before the query runs.
    pub names: Vec<NameRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRef {
    /// In the form of `text::link_key`.
    pub key: String,
    /// `false` when a link to the name is enough, as in `links_to`.
    pub must_be_note: bool,
    pub span: Range<usize>,
}

#[expect(unused_variables)]
pub fn compile(q: &Query, config: &Config) -> std::result::Result<Compiled, QueryError> {
    todo!()
}
