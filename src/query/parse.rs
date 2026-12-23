//! Turns query text into a syntax tree. Every span is a byte range in the query text.

use std::ops::Range;

use super::QueryError;

/// Conditions plus literals. This keeps the generated SQL below SQLite's expression depth.
const MAX_TERMS: usize = 500;
/// Parentheses and `not`s around one condition, which bounds the parser's recursion.
const MAX_NESTING: usize = 100;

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
pub fn parse(src: &str) -> std::result::Result<Query, QueryError> {
    parser(src)?.query()
}

/// Parses a query that has at most a condition: no `order by` or `limit`. `src` must be NFC.
pub fn parse_condition(src: &str) -> std::result::Result<Option<Expr>, QueryError> {
    parser(src)?.condition_only()
}

fn parser(src: &str) -> std::result::Result<Parser<'_>, QueryError> {
    let mut lexer = Lexer { src, position: 0 };
    let token = lexer.next_token()?;
    Ok(Parser {
        lexer,
        token,
        terms: 0,
        nesting: 0,
    })
}

fn error(message: impl Into<String>, span: Range<usize>) -> QueryError {
    QueryError {
        message: message.into(),
        span,
        help: None,
    }
}

fn error_with_help(
    message: impl Into<String>,
    span: Range<usize>,
    help: impl Into<String>,
) -> QueryError {
    QueryError {
        help: Some(help.into()),
        ..error(message, span)
    }
}

#[derive(Debug)]
struct Token {
    kind: TokenKind,
    span: Range<usize>,
}

#[derive(Debug, PartialEq)]
enum TokenKind {
    /// A keyword, `path`, or a function name.
    Word,
    /// `fm.<name>`.
    Field,
    /// The text without quotes and escapes.
    Text(String),
    Number,
    Open,
    Close,
    Comma,
    Compare(CmpOp),
    End,
}

struct Lexer<'a> {
    src: &'a str,
    position: usize,
}

impl Lexer<'_> {
    fn next_token(&mut self) -> std::result::Result<Token, QueryError> {
        self.eat_while(char::is_whitespace);
        let start = self.position;
        let Some(first) = self.bump() else {
            return Ok(Token {
                kind: TokenKind::End,
                span: start..start,
            });
        };
        let kind = match first {
            '(' => TokenKind::Open,
            ')' => TokenKind::Close,
            ',' => TokenKind::Comma,
            '=' => TokenKind::Compare(CmpOp::Eq),
            '!' if self.eat('=') => TokenKind::Compare(CmpOp::Ne),
            '!' => return Err(error("expected `=` after `!`", start..self.position)),
            '<' if self.eat('=') => TokenKind::Compare(CmpOp::Le),
            '<' => TokenKind::Compare(CmpOp::Lt),
            '>' if self.eat('=') => TokenKind::Compare(CmpOp::Ge),
            '>' => TokenKind::Compare(CmpOp::Gt),
            '\'' => self.text(start)?,
            '"' => {
                return Err(error_with_help(
                    "unexpected `\"`",
                    start..self.position,
                    "use single quotes",
                ));
            }
            '-' if self.peek().is_some_and(|c| c.is_ascii_digit()) => self.number()?,
            c if c.is_ascii_digit() => self.number()?,
            c if is_name_start(c) => self.word(start)?,
            c => return Err(error(format!("unexpected `{c}`"), start..self.position)),
        };
        Ok(Token {
            kind,
            span: start..self.position,
        })
    }

    fn peek(&self) -> Option<char> {
        self.src[self.position..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.position += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, expected: char) -> bool {
        let found = self.peek() == Some(expected);
        if found {
            self.position += expected.len_utf8();
        }
        found
    }

    fn eat_while(&mut self, accept: impl Fn(char) -> bool) {
        while self.peek().is_some_and(&accept) {
            self.bump();
        }
    }

    /// The rest of a string whose opening quote is at `start`.
    fn text(&mut self, start: usize) -> std::result::Result<TokenKind, QueryError> {
        let mut text = String::new();
        loop {
            match self.bump() {
                Some('\'') if self.eat('\'') => text.push('\''),
                Some('\'') => return Ok(TokenKind::Text(text)),
                Some(c) => text.push(c),
                None => {
                    return Err(error_with_help(
                        "string is not closed",
                        start..self.position,
                        "write a quote inside text as `''`",
                    ));
                }
            }
        }
    }

    /// The rest of a number after its sign or first digit.
    fn number(&mut self) -> std::result::Result<TokenKind, QueryError> {
        self.eat_while(|c| c.is_ascii_digit());
        let dot = self.position;
        if self.eat('.') {
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(error("expected a digit after `.`", dot..self.position));
            }
            self.eat_while(|c| c.is_ascii_digit());
        }
        Ok(TokenKind::Number)
    }

    /// The rest of a word or field whose first character is at `start`.
    fn word(&mut self, start: usize) -> std::result::Result<TokenKind, QueryError> {
        self.eat_while(is_name_char);
        if !self.src[start..self.position].eq_ignore_ascii_case("fm") || !self.eat('.') {
            return Ok(TokenKind::Word);
        }
        if !self.peek().is_some_and(is_name_start) {
            let end = self.position + self.peek().map_or(0, char::len_utf8);
            return Err(error(
                "expected a field name after `fm.`",
                self.position..end,
            ));
        }
        self.eat_while(is_name_char);
        Ok(TokenKind::Field)
    }
}

fn is_name_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_name_char(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    /// The next token that is not consumed yet.
    token: Token,
    terms: usize,
    nesting: usize,
}

impl Parser<'_> {
    fn filter(&mut self) -> std::result::Result<Option<Expr>, QueryError> {
        if self.token.kind == TokenKind::End || self.at_clause() {
            return Ok(None);
        }
        self.or().map(Some)
    }

    fn at_clause(&self) -> bool {
        self.at_word("order") || self.at_word("limit")
    }

    fn condition_only(mut self) -> std::result::Result<Option<Expr>, QueryError> {
        let filter = self.filter()?;
        if self.at_clause() {
            return Err(error(
                "only a condition is allowed, not `order by` or `limit`,",
                self.token.span.clone(),
            ));
        }
        if self.token.kind != TokenKind::End {
            return Err(self.expected("`and`, `or`, or end of query"));
        }
        Ok(filter)
    }

    fn query(mut self) -> std::result::Result<Query, QueryError> {
        let filter = self.filter()?;
        let mut expected = if filter.is_some() {
            "`and`, `or`, `order by`, `limit`, or end of query"
        } else {
            "`order by`, `limit`, or end of query"
        };

        let mut order = Vec::new();
        if self.eat_word("order")? {
            if !self.eat_word("by")? {
                return Err(error(
                    "expected `by` after `order`",
                    self.token.span.clone(),
                ));
            }
            loop {
                let operand = self.sort_operand()?;
                let descending = self.eat_word("desc")?;
                let has_direction = descending || self.eat_word("asc")?;
                order.push(Sort {
                    operand,
                    descending,
                });
                expected = if has_direction {
                    "`,`, `limit`, or end of query"
                } else {
                    "`asc`, `desc`, `,`, `limit`, or end of query"
                };
                if !self.eat(TokenKind::Comma)? {
                    break;
                }
            }
        }

        let mut limit = None;
        if self.eat_word("limit")? {
            limit = Some(self.limit_count()?);
            expected = "end of query";
        }

        if self.token.kind != TokenKind::End {
            return Err(self.expected(expected));
        }
        Ok(Query {
            filter,
            order,
            limit,
        })
    }

    fn sort_operand(&mut self) -> std::result::Result<Operand, QueryError> {
        if self.token.kind == TokenKind::Field {
            return Ok(Operand::Field(self.field()?));
        }
        if self.at_word("path") {
            return Ok(Operand::Path(self.advance()?.span));
        }
        if self.at_word("date_format") {
            return Err(error(
                "`date_format` cannot be used in `order by`",
                self.token.span.clone(),
            ));
        }
        Err(self.expected("a field or `path`"))
    }

    fn limit_count(&mut self) -> std::result::Result<u32, QueryError> {
        let text = &self.lexer.src[self.token.span.clone()];
        let is_integer =
            self.token.kind == TokenKind::Number && text.bytes().all(|byte| byte.is_ascii_digit());
        if !is_integer {
            return Err(self.expected("a non-negative integer after `limit`"));
        }
        let count = text
            .parse()
            .map_err(|_| error("number is too large", self.token.span.clone()))?;
        self.advance()?;
        Ok(count)
    }

    fn or(&mut self) -> std::result::Result<Expr, QueryError> {
        let mut expr = self.and()?;
        while self.eat_word("or")? {
            expr = Expr::Or(Box::new(expr), Box::new(self.and()?));
        }
        Ok(expr)
    }

    fn and(&mut self) -> std::result::Result<Expr, QueryError> {
        let mut expr = self.not()?;
        while self.eat_word("and")? {
            expr = Expr::And(Box::new(expr), Box::new(self.not()?));
        }
        Ok(expr)
    }

    fn not(&mut self) -> std::result::Result<Expr, QueryError> {
        if !self.at_word("not") {
            return self.primary();
        }
        self.enter_nesting()?;
        let negated = self.not()?;
        self.nesting -= 1;
        Ok(Expr::Not(Box::new(negated)))
    }

    fn primary(&mut self) -> std::result::Result<Expr, QueryError> {
        if self.token.kind == TokenKind::Open {
            self.enter_nesting()?;
            let expr = self.or()?;
            self.expect(TokenKind::Close, "`and`, `or`, or `)`")?;
            self.nesting -= 1;
            return Ok(expr);
        }

        let word = match self.token.kind {
            TokenKind::Field => String::new(),
            TokenKind::Word => self.lexer.src[self.token.span.clone()].to_ascii_lowercase(),
            _ => return Err(self.expected("a condition")),
        };
        match word.as_str() {
            "" | "path" | "date_format" => {
                self.count_term()?;
                self.comparison()
            }
            "exists" | "links_to" | "linked_by" | "orphan" | "broken_links" => {
                self.count_term()?;
                self.call(&word)
            }
            _ => Err(self.expected("a condition")),
        }
    }

    /// `function` is the lowercase name of the current token.
    fn call(&mut self, function: &str) -> std::result::Result<Expr, QueryError> {
        self.advance()?;
        self.expect(TokenKind::Open, "`(`")?;
        let expr = match function {
            "exists" => {
                if self.at_word("date_format") {
                    return Err(error(
                        "`date_format` cannot be used in `exists`",
                        self.token.span.clone(),
                    ));
                }
                Expr::Exists(self.field()?)
            }
            "links_to" => Expr::LinksTo(self.string("a note name in single quotes")?),
            "linked_by" => Expr::LinkedBy(self.string("a note name in single quotes")?),
            "orphan" => Expr::Orphan,
            _ => Expr::BrokenLinks,
        };
        self.expect(TokenKind::Close, "`)`")?;
        Ok(expr)
    }

    fn comparison(&mut self) -> std::result::Result<Expr, QueryError> {
        let (operand, operand_span) = self.operand()?;

        if let TokenKind::Compare(op) = self.token.kind {
            self.advance()?;
            let value = self.literal()?;
            return Ok(Expr::Compare { operand, op, value });
        }
        if self.eat_word("in")? {
            let values = self.list()?;
            return Ok(Expr::In { operand, values });
        }
        if self.eat_word("like")? {
            let pattern = self.string("a pattern in single quotes")?;
            return Ok(Expr::Like { operand, pattern });
        }
        if self.at_word("has") {
            return self.has(operand);
        }
        if self.at_word("not") {
            return Err(self.misplaced_not(operand_span)?);
        }
        Err(self.expected(match operand {
            Operand::Field(_) => "a comparison operator, `in`, `like`, or `has`",
            Operand::Path(_) | Operand::DateFormat { .. } => {
                "a comparison operator, `in`, or `like`"
            }
        }))
    }

    /// The current token is `has`.
    fn has(&mut self, operand: Operand) -> std::result::Result<Expr, QueryError> {
        let has_span = self.token.span.clone();
        let field = match operand {
            Operand::Field(field) => field,
            Operand::Path(_) => return Err(error("`has` does not work on `path`", has_span)),
            Operand::DateFormat { .. } => {
                return Err(error("`has` does not work on `date_format`", has_span));
            }
        };
        self.advance()?;
        let (mode, values) = if self.eat_word("any")? {
            (HasMode::Any, self.list()?)
        } else if self.eat_word("all")? {
            (HasMode::All, self.list()?)
        } else if self.at_literal() {
            (HasMode::One, vec![self.literal()?])
        } else {
            return Err(self.expected("a value, `any`, or `all`"));
        };
        Ok(Expr::Has {
            field,
            mode,
            values,
        })
    }

    /// The error for `not` after an operand, as in `fm.a not in (...)`. `Err` is a lexical
    /// error after the `not`.
    fn misplaced_not(
        &mut self,
        operand_span: Range<usize>,
    ) -> std::result::Result<QueryError, QueryError> {
        let not_span = self.advance()?.span;
        let operand = &self.lexer.src[operand_span];
        let help = if self.at_word("in") {
            Some(format!("write `not {operand} in (...)`"))
        } else if self.at_word("like") {
            Some(format!("write `not {operand} like ...`"))
        } else if self.at_word("has") {
            Some(format!("write `not {operand} has ...`"))
        } else {
            None
        };
        Ok(QueryError {
            help,
            ..error("unexpected `not`", not_span)
        })
    }

    /// The operand of a comparison and the span of its text.
    fn operand(&mut self) -> std::result::Result<(Operand, Range<usize>), QueryError> {
        if self.token.kind == TokenKind::Field {
            let field = self.field()?;
            let span = field.span.clone();
            return Ok((Operand::Field(field), span));
        }
        if self.at_word("path") {
            let span = self.advance()?.span;
            return Ok((Operand::Path(span.clone()), span));
        }
        let start = self.advance()?.span.start;
        self.expect(TokenKind::Open, "`(`")?;
        let field = self.field()?;
        self.expect(TokenKind::Comma, "`,`")?;
        let format = self.string("a date format in single quotes")?;
        let end = self.expect(TokenKind::Close, "`)`")?.end;
        let span = start..end;
        let operand = Operand::DateFormat {
            field,
            format,
            span: span.clone(),
        };
        Ok((operand, span))
    }

    fn field(&mut self) -> std::result::Result<Field, QueryError> {
        if self.token.kind != TokenKind::Field {
            return Err(self.expected("a field such as `fm.tags`"));
        }
        let span = self.advance()?.span;
        Ok(Field {
            name: self.lexer.src[span.start + "fm.".len()..span.end].to_string(),
            span,
        })
    }

    fn list(&mut self) -> std::result::Result<Vec<Literal>, QueryError> {
        self.expect(TokenKind::Open, "`(`")?;
        let mut values = vec![self.literal()?];
        while self.eat(TokenKind::Comma)? {
            values.push(self.literal()?);
        }
        self.expect(TokenKind::Close, "`,` or `)`")?;
        Ok(values)
    }

    fn string(&mut self, expected: &str) -> std::result::Result<Literal, QueryError> {
        if !matches!(self.token.kind, TokenKind::Text(_)) {
            return Err(self.expected(expected));
        }
        self.literal()
    }

    fn at_literal(&self) -> bool {
        matches!(self.token.kind, TokenKind::Text(_) | TokenKind::Number)
            || self.at_word("true")
            || self.at_word("false")
    }

    fn literal(&mut self) -> std::result::Result<Literal, QueryError> {
        if !self.at_literal() {
            return Err(self.expected("a value"));
        }
        self.count_term()?;
        let is_true = self.at_word("true");
        let Token { kind, span } = self.advance()?;
        let value = match kind {
            TokenKind::Text(text) => LiteralValue::Text(text),
            TokenKind::Number => number_value(&self.lexer.src[span.clone()])
                .ok_or_else(|| error("number is too large", span.clone()))?,
            _ => LiteralValue::Bool(is_true),
        };
        Ok(Literal { value, span })
    }

    /// Consumes the current token, which opens one level of nesting.
    fn enter_nesting(&mut self) -> std::result::Result<(), QueryError> {
        if self.nesting == MAX_NESTING {
            return Err(error(
                format!("query is nested more than {MAX_NESTING} levels deep"),
                self.token.span.clone(),
            ));
        }
        self.nesting += 1;
        self.advance()?;
        Ok(())
    }

    /// Counts the condition or literal that starts at the current token.
    fn count_term(&mut self) -> std::result::Result<(), QueryError> {
        if self.terms == MAX_TERMS {
            return Err(error(
                format!("query has more than {MAX_TERMS} conditions and values"),
                self.token.span.clone(),
            ));
        }
        self.terms += 1;
        Ok(())
    }

    fn advance(&mut self) -> std::result::Result<Token, QueryError> {
        let next = self.lexer.next_token()?;
        Ok(std::mem::replace(&mut self.token, next))
    }

    fn at_word(&self, word: &str) -> bool {
        self.token.kind == TokenKind::Word
            && self.lexer.src[self.token.span.clone()].eq_ignore_ascii_case(word)
    }

    fn eat_word(&mut self, word: &str) -> std::result::Result<bool, QueryError> {
        let found = self.at_word(word);
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn eat(&mut self, kind: TokenKind) -> std::result::Result<bool, QueryError> {
        let found = self.token.kind == kind;
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    /// Consumes a token of `kind` and returns its span.
    fn expect(
        &mut self,
        kind: TokenKind,
        expected: &str,
    ) -> std::result::Result<Range<usize>, QueryError> {
        if self.token.kind != kind {
            return Err(self.expected(expected));
        }
        Ok(self.advance()?.span)
    }

    fn expected(&self, expected: &str) -> QueryError {
        let span = self.token.span.clone();
        let found = if self.token.kind == TokenKind::End {
            "end of query".to_string()
        } else {
            format!("`{}`", &self.lexer.src[span.clone()])
        };
        error(format!("expected {expected}, found {found}"), span)
    }
}

/// `text` is a number token. `None` when the number does not fit.
fn number_value(text: &str) -> Option<LiteralValue> {
    if text.contains('.') {
        let real: f64 = text.parse().ok()?;
        real.is_finite().then_some(LiteralValue::Real(real))
    } else {
        text.parse().ok().map(LiteralValue::Int)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(src: &str) -> Query {
        parse(src).unwrap_or_else(|error| panic!("{src:?}: {error:?}"))
    }

    /// The query as S-expressions, so that tests can state a tree without its spans.
    fn tree(src: &str) -> String {
        let query = parsed(src);
        let mut parts = Vec::new();
        if let Some(filter) = &query.filter {
            parts.push(show_expr(filter));
        }
        for sort in &query.order {
            let direction = if sort.descending { "desc" } else { "asc" };
            parts.push(format!("[{} {direction}]", show_operand(&sort.operand)));
        }
        if let Some(limit) = query.limit {
            parts.push(format!("[limit {limit}]"));
        }
        parts.join(" ")
    }

    fn show_expr(expr: &Expr) -> String {
        match expr {
            Expr::Or(a, b) => format!("(or {} {})", show_expr(a), show_expr(b)),
            Expr::And(a, b) => format!("(and {} {})", show_expr(a), show_expr(b)),
            Expr::Not(a) => format!("(not {})", show_expr(a)),
            Expr::Compare { operand, op, value } => {
                format!("({op:?} {} {})", show_operand(operand), show_literal(value))
            }
            Expr::In { operand, values } => {
                format!("(in {} {})", show_operand(operand), show_literals(values))
            }
            Expr::Like { operand, pattern } => {
                format!("(like {} {})", show_operand(operand), show_literal(pattern))
            }
            Expr::Has {
                field,
                mode,
                values,
            } => format!("(has {mode:?} {} {})", field.name, show_literals(values)),
            Expr::Exists(field) => format!("(exists {})", field.name),
            Expr::LinksTo(name) => format!("(links_to {})", show_literal(name)),
            Expr::LinkedBy(name) => format!("(linked_by {})", show_literal(name)),
            Expr::Orphan => "(orphan)".to_string(),
            Expr::BrokenLinks => "(broken_links)".to_string(),
        }
    }

    fn show_operand(operand: &Operand) -> String {
        match operand {
            Operand::Field(field) => field.name.clone(),
            Operand::Path(_) => "<path>".to_string(),
            Operand::DateFormat { field, format, .. } => {
                format!("(date_format {} {})", field.name, show_literal(format))
            }
        }
    }

    fn show_literal(literal: &Literal) -> String {
        match &literal.value {
            LiteralValue::Text(text) => format!("{text:?}"),
            LiteralValue::Int(int) => format!("int:{int}"),
            LiteralValue::Real(real) => format!("real:{real:?}"),
            LiteralValue::Bool(bool) => format!("bool:{bool}"),
        }
    }

    fn show_literals(literals: &[Literal]) -> String {
        let shown: Vec<String> = literals.iter().map(show_literal).collect();
        shown.join(" ")
    }

    fn assert_trees(cases: &[(&str, &str)]) {
        for (src, expected) in cases {
            assert_eq!(tree(src), *expected, "{src:?}");
        }
    }

    #[test]
    fn readme_examples() {
        assert_trees(&[
            (
                "fm.tags has 'topic/infra/*' and not fm.tags has 'status/archived'",
                r#"(and (has One tags "topic/infra/*") (not (has One tags "status/archived")))"#,
            ),
            (
                "fm.date > '2026-12-01' and fm.tags has any ('topic/go', 'topic/nix')",
                r#"(and (Gt date "2026-12-01") (has Any tags "topic/go" "topic/nix"))"#,
            ),
            (
                "links_to('vpc-peering') or orphan() order by fm.date desc limit 20",
                r#"(or (links_to "vpc-peering") (orphan)) [date desc] [limit 20]"#,
            ),
            (
                "date_format(fm.date, 'YYYY-MM') = '2026-12'",
                r#"(Eq (date_format date "YYYY-MM") "2026-12")"#,
            ),
            ("fm.source in ('a', 'b')", r#"(in source "a" "b")"#),
            ("fm.tags has 'a'", r#"(has One tags "a")"#),
            ("fm.tags has all ('a', 'b')", r#"(has All tags "a" "b")"#),
            ("path like 'para/*'", r#"(like <path> "para/*")"#),
            ("exists(fm.source)", "(exists source)"),
            ("linked_by('x')", r#"(linked_by "x")"#),
            ("broken_links()", "(broken_links)"),
            ("not fm.a = 'x'", r#"(not (Eq a "x"))"#),
        ]);
    }

    #[test]
    fn every_part_is_optional() {
        assert_trees(&[
            ("", ""),
            (" \t\r\n\u{3000}", ""),
            ("orphan()", "(orphan)"),
            ("order by path", "[<path> asc]"),
            ("limit 0", "[limit 0]"),
            (
                "order by fm.a limit 4294967295",
                "[a asc] [limit 4294967295]",
            ),
            (
                "order by fm.a asc, fm.b desc, path, fm.a",
                "[a asc] [b desc] [<path> asc] [a asc]",
            ),
            ("orphan() limit 007", "(orphan) [limit 7]"),
        ]);
    }

    #[test]
    fn precedence_is_not_then_and_then_or() {
        assert_trees(&[
            (
                "orphan() or broken_links() and not exists(fm.a)",
                "(or (orphan) (and (broken_links) (not (exists a))))",
            ),
            (
                "not orphan() and broken_links() or orphan()",
                "(or (and (not (orphan)) (broken_links)) (orphan))",
            ),
            (
                "(orphan() or broken_links()) and orphan()",
                "(and (or (orphan) (broken_links)) (orphan))",
            ),
            (
                "not (orphan() and broken_links())",
                "(not (and (orphan) (broken_links)))",
            ),
            ("not not orphan()", "(not (not (orphan)))"),
            ("((orphan()))", "(orphan)"),
            (
                "fm.a=1 or fm.b=2 or fm.c=3",
                "(or (or (Eq a int:1) (Eq b int:2)) (Eq c int:3))",
            ),
            (
                "fm.a=1 and fm.b=2 and fm.c=3",
                "(and (and (Eq a int:1) (Eq b int:2)) (Eq c int:3))",
            ),
        ]);
    }

    #[test]
    fn every_comparison_works_with_every_operand() {
        for (op, name) in [
            ("=", "Eq"),
            ("!=", "Ne"),
            ("<", "Lt"),
            ("<=", "Le"),
            (">", "Gt"),
            (">=", "Ge"),
        ] {
            for (operand, shown) in [
                ("fm.a", "a"),
                ("path", "<path>"),
                ("date_format(fm.d,'DD')", r#"(date_format d "DD")"#),
            ] {
                assert_eq!(
                    tree(&format!("{operand}{op}'x'")),
                    format!(r#"({name} {shown} "x")"#)
                );
            }
        }
        assert_trees(&[
            ("path in ('a')", r#"(in <path> "a")"#),
            (
                "date_format(fm.d, 'YYYY') in ('2025', '2026')",
                r#"(in (date_format d "YYYY") "2025" "2026")"#,
            ),
            (
                "date_format(fm.d, 'MM.DD') like '12.*'",
                r#"(like (date_format d "MM.DD") "12.*")"#,
            ),
        ]);
    }

    #[test]
    fn has_takes_every_kind_of_literal() {
        assert_trees(&[
            ("fm.a has 1", "(has One a int:1)"),
            ("fm.a has true", "(has One a bool:true)"),
            ("fm.a has any (false)", "(has Any a bool:false)"),
            ("fm.a has all (1.5, 'x')", r#"(has All a real:1.5 "x")"#),
        ]);
    }

    #[test]
    fn keywords_ignore_case_and_field_names_keep_it() {
        assert_trees(&[
            (
                "NOT Exists(FM.Tags) Or Fm.a HAS Any ('X') AnD PATH LIKE 'Y' \
                 ORDER By Path DESC, fM.B Asc Limit 1",
                r#"(or (not (exists Tags)) (and (has Any a "X") (like <path> "Y"))) [<path> desc] [B asc] [limit 1]"#,
            ),
            (
                "LINKS_TO('a') and Linked_By('b') and ORPHAN() and Broken_Links()",
                r#"(and (and (and (links_to "a") (linked_by "b")) (orphan)) (broken_links))"#,
            ),
            (
                "Date_Format(fm.d, 'yyyy') IN ('1') and fm.a has ALL (TRUE, False)",
                r#"(and (in (date_format d "yyyy") "1") (has All a bool:true bool:false))"#,
            ),
        ]);
    }

    #[test]
    fn any_identifier_is_a_field_name() {
        for name in [
            "limit",
            "and",
            "not",
            "order",
            "path",
            "fm",
            "true",
            "_",
            "a-b_2",
            "a-",
            "제목",
            "날짜-1",
            "Ünïcode",
        ] {
            assert_eq!(
                tree(&format!("exists(fm.{name})")),
                format!("(exists {name})")
            );
        }
        assert_trees(&[(
            "fm.limit = 1 order by fm.order limit 2",
            "(Eq limit int:1) [order asc] [limit 2]",
        )]);
    }

    #[test]
    fn strings_unescape_doubled_quotes() {
        assert_trees(&[
            ("fm.a = ''", r#"(Eq a "")"#),
            ("fm.a = ''''", r#"(Eq a "'")"#),
            ("fm.a = 'it''s'", r#"(Eq a "it's")"#),
            ("fm.a = '''a'''", r#"(Eq a "'a'")"#),
            (r#"fm.a = '"\n'"#, r#"(Eq a "\"\\n")"#),
            (
                "fm.제목 = '한글 ''인용''' and linked_by('인덱싱-성능')",
                r#"(and (Eq 제목 "한글 '인용'") (linked_by "인덱싱-성능"))"#,
            ),
        ]);
    }

    #[test]
    fn numbers_are_integers_or_reals() {
        assert_trees(&[
            (
                "fm.a in (0, -0, 42, -7, 1.5, -0.25, 3.0, 007)",
                "(in a int:0 int:0 int:42 int:-7 real:1.5 real:-0.25 real:3.0 int:7)",
            ),
            (
                "fm.a in (9223372036854775807, -9223372036854775808)",
                "(in a int:9223372036854775807 int:-9223372036854775808)",
            ),
            ("fm.a<-1", "(Lt a int:-1)"),
        ]);
    }

    #[test]
    fn spans_are_byte_ranges_of_the_source() {
        let src = "date_format( fm.날짜 , 'YYYY' ) = '2026' and path in ('가''', -1.5, true) \
                   order by fm.제목";
        let query = parsed(src);
        let text = |span: &Range<usize>| &src[span.clone()];
        let Some(Expr::And(left, right)) = &query.filter else {
            panic!("{query:?}");
        };

        let Expr::Compare {
            operand:
                Operand::DateFormat {
                    field,
                    format,
                    span,
                },
            value,
            ..
        } = left.as_ref()
        else {
            panic!("{left:?}");
        };
        assert_eq!(text(span), "date_format( fm.날짜 , 'YYYY' )");
        assert_eq!(text(&field.span), "fm.날짜");
        assert_eq!(field.name, "날짜");
        assert_eq!(text(&format.span), "'YYYY'");
        assert_eq!(text(&value.span), "'2026'");

        let Expr::In {
            operand: Operand::Path(path),
            values,
        } = right.as_ref()
        else {
            panic!("{right:?}");
        };
        assert_eq!(text(path), "path");
        let values: Vec<&str> = values.iter().map(|value| text(&value.span)).collect();
        assert_eq!(values, ["'가'''", "-1.5", "true"]);

        let Operand::Field(sort) = &query.order[0].operand else {
            panic!("{query:?}");
        };
        assert_eq!(text(&sort.span), "fm.제목");
    }

    /// `marked` is the query with `⟨` and `⟩` around the expected error span.
    fn assert_error(marked: &str, message: &str, help: Option<&str>) {
        let start = marked.find('⟨').expect("span start");
        let end = marked.find('⟩').expect("span end") - '⟨'.len_utf8();
        let src = marked.replace(['⟨', '⟩'], "");
        let expected = QueryError {
            message: message.to_string(),
            span: start..end,
            help: help.map(str::to_string),
        };
        assert_eq!(parse(&src), Err(expected), "{marked:?}");
    }

    #[test]
    fn errors_from_the_design_table() {
        let quote_help = Some("write a quote inside text as `''`");
        for (marked, message, help) in [
            (
                "fm.a = ⟨\"⟩x\"",
                "unexpected `\"`",
                Some("use single quotes"),
            ),
            ("fm.a = ⟨'x⟩", "string is not closed", quote_help),
            ("fm.a = ⟨'it''⟩", "string is not closed", quote_help),
            ("links_to(⟨'한글)⟩", "string is not closed", quote_help),
            ("order ⟨fm.a⟩", "expected `by` after `order`", None),
            ("orphan() order⟨⟩", "expected `by` after `order`", None),
            (
                "fm.a ⟨not⟩ in ('x')",
                "unexpected `not`",
                Some("write `not fm.a in (...)`"),
            ),
            (
                "path ⟨NOT⟩ LIKE 'x'",
                "unexpected `not`",
                Some("write `not path like ...`"),
            ),
            (
                "fm.tags ⟨not⟩ has 'x'",
                "unexpected `not`",
                Some("write `not fm.tags has ...`"),
            ),
            (
                "date_format(fm.d, 'MM') ⟨not⟩ in ('1')",
                "unexpected `not`",
                Some("write `not date_format(fm.d, 'MM') in (...)`"),
            ),
            ("fm.a ⟨not⟩ = 1", "unexpected `not`", None),
        ] {
            assert_error(marked, message, help);
        }
    }

    #[test]
    fn date_format_and_path_are_rejected_where_only_a_field_fits() {
        for (marked, message) in [
            (
                "order by ⟨date_format⟩(fm.d, 'YYYY')",
                "`date_format` cannot be used in `order by`",
            ),
            (
                "order by fm.a, ⟨DATE_FORMAT⟩(fm.d, 'YYYY')",
                "`date_format` cannot be used in `order by`",
            ),
            (
                "exists(⟨date_format⟩(fm.d, 'YYYY'))",
                "`date_format` cannot be used in `exists`",
            ),
            (
                "date_format(fm.d, 'YYYY') ⟨has⟩ '2026'",
                "`has` does not work on `date_format`",
            ),
            ("path ⟨has⟩ 'a'", "`has` does not work on `path`"),
        ] {
            assert_error(marked, message, None);
        }
    }

    #[test]
    fn lexical_errors() {
        for (marked, message) in [
            ("fm.a ⟨!⟩ 1", "expected `=` after `!`"),
            ("fm.a = ⟨;⟩", "unexpected `;`"),
            ("fm.a = ⟨-⟩ 1", "unexpected `-`"),
            ("fm.a = 1⟨.⟩", "expected a digit after `.`"),
            ("fm.a = ⟨.⟩5", "unexpected `.`"),
            ("fm.⟨⟩", "expected a field name after `fm.`"),
            ("fm.⟨ ⟩a", "expected a field name after `fm.`"),
            ("exists(fm.⟨1⟩)", "expected a field name after `fm.`"),
        ] {
            assert_error(marked, message, None);
        }
    }

    #[test]
    fn errors_name_what_was_expected_and_found() {
        let after_filter = "expected `and`, `or`, `order by`, `limit`, or end of query";
        let after_sort = "expected `asc`, `desc`, `,`, `limit`, or end of query";
        let after_direction = "expected `,`, `limit`, or end of query";
        let condition = "expected a condition";
        let value = "expected a value";
        let operator = "expected a comparison operator, `in`, `like`, or `has`";
        let text_operator = "expected a comparison operator, `in`, or `like`";
        let sort = "expected a field or `path`";
        let count = "expected a non-negative integer after `limit`";
        let field = "expected a field such as `fm.tags`";
        let note = "expected a note name in single quotes";
        for (marked, expected, found) in [
            ("orphan() ⟨orphan⟩()", after_filter, "`orphan`"),
            ("orphan()⟨)⟩", after_filter, "`)`"),
            ("fm.a = 2026⟨-12⟩-01", after_filter, "`-12`"),
            ("order by path ⟨fm.a⟩", after_sort, "`fm.a`"),
            ("order by path asc ⟨desc⟩", after_direction, "`desc`"),
            (
                "limit 1 ⟨order⟩ by path",
                "expected end of query",
                "`order`",
            ),
            ("order by ⟨⟩", sort, "end of query"),
            ("order by path, ⟨limit⟩ 1", sort, "`limit`"),
            ("limit ⟨⟩", count, "end of query"),
            ("limit ⟨-1⟩", count, "`-1`"),
            ("limit ⟨1.0⟩", count, "`1.0`"),
            ("limit ⟨'1'⟩", count, "`'1'`"),
            ("⟨)⟩", condition, "`)`"),
            ("⟨and⟩ orphan()", condition, "`and`"),
            ("⟨tags⟩ has 'a'", condition, "`tags`"),
            ("⟨fm⟩ .a = 1", condition, "`fm`"),
            ("⟨'a'⟩ = fm.a", condition, "`'a'`"),
            ("orphan() and ⟨⟩", condition, "end of query"),
            ("orphan() or ⟨order⟩ by path", condition, "`order`"),
            ("not ⟨⟩", condition, "end of query"),
            ("(⟨)⟩", condition, "`)`"),
            (
                "(orphan() ⟨⟩",
                "expected `and`, `or`, or `)`",
                "end of query",
            ),
            ("fm.a ⟨⟩", operator, "end of query"),
            ("fm.a ⟨contains⟩ 'x'", operator, "`contains`"),
            ("path ⟨⟩", text_operator, "end of query"),
            ("date_format(fm.d, 'Y') ⟨⟩", text_operator, "end of query"),
            ("fm.a = ⟨⟩", value, "end of query"),
            ("fm.a = ⟨hello⟩", value, "`hello`"),
            ("fm.a = ⟨fm.b⟩", value, "`fm.b`"),
            ("fm.a <⟨>⟩ 1", value, "`>`"),
            ("fm.a in (⟨)⟩", value, "`)`"),
            ("fm.a in ('x',⟨)⟩", value, "`)`"),
            ("fm.a in ⟨'x'⟩", "expected `(`", "`'x'`"),
            ("fm.a in ('x' ⟨'y'⟩)", "expected `,` or `)`", "`'y'`"),
            (
                "fm.a like ⟨1⟩",
                "expected a pattern in single quotes",
                "`1`",
            ),
            (
                "fm.a has ⟨(⟩'x')",
                "expected a value, `any`, or `all`",
                "`(`",
            ),
            ("fm.a has any ⟨'x'⟩", "expected `(`", "`'x'`"),
            ("fm.a has all⟨⟩", "expected `(`", "end of query"),
            ("exists ⟨fm.a⟩", "expected `(`", "`fm.a`"),
            ("exists(⟨path⟩)", field, "`path`"),
            ("exists(fm.a⟨,⟩ fm.b)", "expected `)`", "`,`"),
            ("links_to(⟨x⟩)", note, "`x`"),
            ("linked_by(⟨)⟩", note, "`)`"),
            ("orphan(⟨'x'⟩)", "expected `)`", "`'x'`"),
            ("broken_links⟨⟩", "expected `(`", "end of query"),
            ("date_format ⟨=⟩ 'x'", "expected `(`", "`=`"),
            ("date_format(⟨path⟩, 'Y')", field, "`path`"),
            ("date_format(fm.d⟨)⟩ = 'x'", "expected `,`", "`)`"),
            (
                "date_format(fm.d, ⟨YYYY⟩)",
                "expected a date format in single quotes",
                "`YYYY`",
            ),
            ("date_format(fm.d, 'Y' ⟨=⟩ 'x'", "expected `)`", "`=`"),
        ] {
            assert_error(marked, &format!("{expected}, found {found}"), None);
        }
    }

    #[test]
    fn numbers_that_do_not_fit_are_errors() {
        let huge_real = format!("fm.a = ⟨1{}.0⟩", "0".repeat(400));
        for marked in [
            "fm.a = ⟨9223372036854775808⟩",
            "fm.a in (1, ⟨-9223372036854775809⟩)",
            "limit ⟨4294967296⟩",
            &huge_real,
        ] {
            assert_error(marked, "number is too large", None);
        }
    }

    #[test]
    fn truncated_queries_do_not_panic() {
        let src = "not (fm.제목 != '한''글' or FM.a-b <= -12.5) and date_format(fm.date, 'YYYY년') \
                   in ('2026년', '2025년') and path like '노트/*' or fm.tags has all ('a', 'b') \
                   and fm.n >= 10 and exists(fm.x) and links_to('가') and linked_by('나') \
                   or orphan() or broken_links()\u{3000}order by fm.날짜 desc, path asc limit 20";
        parsed(src);
        for cut in (0..=src.len()).filter(|&cut| src.is_char_boundary(cut)) {
            for piece in [&src[..cut], &src[cut..]] {
                if let Err(error) = parse(piece) {
                    assert!(
                        piece.get(error.span.clone()).is_some(),
                        "{piece:?}: {error:?}"
                    );
                }
            }
        }
    }

    fn assert_too_many_terms(src: &str, span_text: &str) {
        let error = parse(src).unwrap_err();
        assert_eq!(
            error.message,
            "query has more than 500 conditions and values"
        );
        assert_eq!(&src[error.span], span_text);
    }

    #[test]
    fn conditions_and_literals_are_limited() {
        let values = |count| vec!["1"; count].join(",");
        parsed(&format!("fm.a in ({})", values(499)));
        assert_too_many_terms(&format!("fm.a in ({})", values(500)), "1");

        for joiner in [" and ", " or "] {
            let chain = |count| vec!["orphan()"; count].join(joiner);
            let query = parsed(&chain(500));
            // Every trait that walks the tree recursively must survive the longest chain.
            assert_eq!(query.clone(), query);
            assert!(!format!("{query:?}").is_empty());
            assert_too_many_terms(&chain(501), "orphan");
        }

        let comparisons = vec!["fm.a = 1"; 250].join(" or ");
        parsed(&comparisons);
        assert_too_many_terms(&format!("{comparisons} or orphan()"), "orphan");

        // The format of `date_format` is a literal too.
        let formatted = |count| vec!["date_format(fm.d, 'Y') = 'x'"; count].join(" or ");
        parsed(&format!("{} or orphan() or orphan()", formatted(166)));
        assert_too_many_terms(&formatted(167), "'x'");

        // Sort fields and the limit are neither conditions nor literals.
        let order = vec!["fm.a"; 600].join(",");
        parsed(&format!("{comparisons} order by {order} limit 1"));
    }

    #[test]
    fn nesting_is_limited() {
        let parentheses = |depth| format!("{}orphan(){}", "(".repeat(depth), ")".repeat(depth));
        let nots = |depth| format!("{}orphan()", "not ".repeat(depth));
        let mixed = |pairs| format!("{}orphan(){}", "not (".repeat(pairs), ")".repeat(pairs));
        for src in [parentheses(100), nots(100), mixed(50)] {
            parsed(&src);
        }
        // Sibling groups do not add up.
        parsed(&vec![parentheses(100); 3].join(" and "));
        parsed(&vec![nots(100); 3].join(" or "));

        let past_mixed = format!("{}not orphan(){}", "not (".repeat(50), ")".repeat(50));
        for (src, span) in [
            (parentheses(101), 100..101),
            (nots(101), 400..403),
            (past_mixed, 250..253),
            (parentheses(100_000), 100..101),
            (nots(100_000), 400..403),
        ] {
            let error = parse(&src).unwrap_err();
            assert_eq!(error.message, "query is nested more than 100 levels deep");
            assert_eq!(error.span, span);
        }
    }
}
