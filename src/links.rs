//! Extracts links from the body of a file.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Line in the file, from 1.
    pub line: u32,
    /// A `text::join_link` path when `by_path` is set, otherwise a `text::link_key` name.
    pub target: String,
    pub by_path: bool,
}

/// `first_line` is the line in the file where `body` starts.
#[expect(unused_variables)]
pub fn extract(src_path: &str, body: &str, first_line: u32) -> Vec<Link> {
    todo!()
}
