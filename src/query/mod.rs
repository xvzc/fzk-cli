//! The query language of `fzk list --query`.

use std::ops::Range;

mod compile;
mod parse;

pub use compile::compile;
pub use parse::parse;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub message: String,
    /// Byte range in the NFC query text.
    pub span: Range<usize>,
    pub help: Option<String>,
}
