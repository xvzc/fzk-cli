//! The error type shared by every module.

use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::query::QueryError;

#[derive(Debug)]
pub enum Error {
    Config(String),
    /// `source` is the NFC query text that the span in `error` refers to.
    Query {
        source: String,
        error: QueryError,
    },
    Index(String),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Sql(rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(message) | Error::Index(message) => f.write_str(message),
            Error::Query { source, error } => {
                let column = 1 + source
                    .char_indices()
                    .take_while(|(offset, _)| *offset < error.span.start)
                    .count();
                write!(f, "{} at column {column}", error.message)
            }
            Error::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Error::Sql(error) => write!(f, "index database: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Sql(error) => Some(error),
            Error::Config(_) | Error::Query { .. } | Error::Index(_) => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Sql(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_error_column_counts_characters() {
        let source = "fm.제목 = x".to_string();
        let start = source.find('x').unwrap();
        let error = Error::Query {
            source,
            error: QueryError {
                message: "unexpected `x`".to_string(),
                span: start..start + 1,
                help: None,
            },
        };
        assert_eq!(error.to_string(), "unexpected `x` at column 9");
    }

    #[test]
    fn io_error_names_the_path() {
        let error = Error::Io {
            path: PathBuf::from("daily/a.md"),
            source: io::Error::other("disk failure"),
        };
        assert_eq!(error.to_string(), "daily/a.md: disk failure");
    }
}
