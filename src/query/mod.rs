//! The query language of `--query`.

use std::ops::Range;

mod compile;
mod parse;

pub use compile::{Compiled, compile, compile_tag_counts};
pub use parse::{parse, parse_condition};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub message: String,
    /// Byte range in the NFC query text.
    pub span: Range<usize>,
    pub help: Option<String>,
}
