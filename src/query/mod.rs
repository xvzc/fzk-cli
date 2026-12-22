//! The query language of `fzk list --query`.

use std::ops::Range;

mod compile;
mod parse;

// Temporary: step 5 uses these and removes both `allow` attributes.
#[allow(unused_imports)]
pub use compile::{Compiled, NameRef, compile};
#[allow(unused_imports)]
pub use parse::parse;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryError {
    pub message: String,
    /// Byte range in the NFC query text.
    pub span: Range<usize>,
    pub help: Option<String>,
}
