//! Parses one file into the values that the index stores.

use std::collections::BTreeMap;

use crate::field::{FieldType, SqlValue};
use crate::links::Link;
use crate::vault::Kind;

/// An excluded file has only `None` in `columns`, no items, and no problems, but it does
/// have links.
#[derive(Debug)]
pub struct ParsedFile {
    /// A JSON object with only the valid indexed fields, `{}` when there are none. `None`
    /// for an excluded file.
    pub fm_json: Option<String>,
    /// By field index, always one per configured field. A list stores its length.
    pub columns: Vec<Option<SqlValue>>,
    /// List items as (field index, value), without duplicates.
    pub items: Vec<(usize, SqlValue)>,
    pub links: Vec<Link>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Line in the file, from 1.
    pub line: u32,
    /// `None` when the frontmatter as a whole is invalid.
    pub field: Option<String>,
    pub message: String,
}

/// Frontmatter keys are normalized to NFC before they are looked up in `fields`.
#[expect(unused_variables)]
pub fn parse(
    path: &str,
    kind: Kind,
    bytes: &[u8],
    fields: &BTreeMap<String, FieldType>,
) -> ParsedFile {
    todo!()
}
