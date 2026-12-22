//! Turns query text into a syntax tree. Every span is a byte range in the query text.

use std::ops::Range;

use super::QueryError;

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub filter: Option<Expr>,
    pub order: Vec<Sort>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Or(Box<Expr>, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Not(Box<Expr>),
    Compare {
        operand: Operand,
        op: CmpOp,
        value: Literal,
    },
    In {
        operand: Operand,
        values: Vec<Literal>,
    },
    Like {
        operand: Operand,
        pattern: Literal,
    },
    Has {
        field: Field,
        mode: HasMode,
        values: Vec<Literal>,
    },
    Exists(Field),
    LinksTo(Literal),
    LinkedBy(Literal),
    Orphan,
    BrokenLinks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HasMode {
    /// `has 'a'`, with exactly one value.
    One,
    Any,
    All,
}

/// `operand` is never `Operand::DateFormat`.
#[derive(Debug, Clone, PartialEq)]
pub struct Sort {
    pub operand: Operand,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Field(Field),
    Path(Range<usize>),
    DateFormat {
        field: Field,
        format: Literal,
        /// The whole call, from `date_format` to `)`.
        span: Range<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    /// Without the `fm.` prefix.
    pub name: String,
    /// Includes the `fm.` prefix.
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Literal {
    pub value: LiteralValue,
    /// Includes the quotes of a string.
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiteralValue {
    Text(String),
    Int(i64),
    Real(f64),
    Bool(bool),
}

/// `src` must be NFC.
#[expect(unused_variables)]
pub fn parse(src: &str) -> std::result::Result<Query, QueryError> {
    todo!()
}
