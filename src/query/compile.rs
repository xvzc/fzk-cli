//! Checks the types in a query and generates its SQL.
//!
//! Every generated condition is true or false, never null, so `not` is exact. The SQL holds
//! only fixed text, column names, and field positions; everything from the query is a bound
//! parameter.

use std::fmt;
use std::ops::Range;
use std::slice;

use rusqlite::types::Value;
use rusqlite::{Connection, params};

use super::QueryError;
use super::parse::{CmpOp, Expr, Field, HasMode, Literal, LiteralValue, Operand, Query, Sort};
use crate::config::Config;
use crate::db::{BROKEN_LINK, ORPHAN};
use crate::error::Result;
use crate::field::{DatePart, FieldType, FormatPiece, Scalar, is_full_date, parse_output_format};
use crate::text::{link_key, pattern_to_glob};

/// SQLite allows 2000 `ORDER BY` terms by default.
const MAX_SORT_FIELDS: usize = 500;
/// SQLite's default limit for a `GLOB` pattern, in bytes.
const MAX_GLOB_LENGTH: usize = 50_000;

#[derive(Debug)]
pub struct Compiled {
    pub sql: String,
    pub params: Vec<Value>,
    /// Note names to look up before the query runs, in query order.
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

impl Compiled {
    /// Looks up `names`. The outer error is a database failure, and the inner one is the
    /// first unknown name. Call it in the same read transaction as the query.
    pub fn check_names(&self, conn: &Connection) -> Result<std::result::Result<(), QueryError>> {
        let mut is_known = conn.prepare(
            "SELECT EXISTS (SELECT 1 FROM file WHERE key = ?1 AND kind = 0)
                 OR (NOT ?2 AND EXISTS (SELECT 1 FROM link WHERE target = ?1 AND by_path = 0))",
        )?;
        for name in &self.names {
            if !is_known.query_row(params![name.key, name.must_be_note], |row| row.get(0))? {
                return Ok(Err(error(
                    format!("no note is named `{}`", name.key),
                    &name.span,
                )));
            }
        }
        Ok(Ok(()))
    }
}

/// The query selects `path` and `fm` of each matching note.
pub fn compile(q: &Query, config: &Config) -> std::result::Result<Compiled, QueryError> {
    let mut compiler = Compiler {
        config,
        sql: "SELECT n.path, n.fm".to_string(),
        params: Vec::new(),
        names: Vec::new(),
    };
    compiler.matching_notes(q.filter.as_ref())?;
    compiler.order_by(&q.order)?;
    if let Some(limit) = q.limit {
        compiler.push(" LIMIT ");
        compiler.bind(Value::Integer(limit.into()));
    }
    Ok(compiler.finish())
}

/// The query selects each tag of the matching notes and the number of those notes, by tag.
pub fn compile_tag_counts(
    filter: Option<&Expr>,
    config: &Config,
) -> std::result::Result<Compiled, QueryError> {
    let tags_field = config.field_index("tags").map(|index| index as i64);
    let mut compiler = Compiler {
        config,
        // Each note has a tag at most once in `list_item`.
        sql: "SELECT value, count(*) FROM list_item WHERE field = ".to_string(),
        params: Vec::new(),
        names: Vec::new(),
    };
    compiler.bind(tags_field.into());
    if filter.is_some() {
        compiler.push(" AND note IN (SELECT n.id");
        compiler.matching_notes(filter)?;
        compiler.push(")");
    }
    compiler.push(" GROUP BY value ORDER BY value");
    Ok(compiler.finish())
}

fn error(message: impl Into<String>, span: &Range<usize>) -> QueryError {
    QueryError {
        message: message.into(),
        span: span.clone(),
        help: None,
    }
}

fn error_with_help(
    message: impl Into<String>,
    span: &Range<usize>,
    help: impl Into<String>,
) -> QueryError {
    QueryError {
        help: Some(help.into()),
        ..error(message, span)
    }
}

/// What follows an operand in a condition on a single value.
enum Test<'q> {
    Compare(CmpOp, &'q Literal),
    In(&'q [Literal]),
    Like(&'q Literal),
}

impl Test<'_> {
    fn operator(&self) -> &'static str {
        match self {
            Test::Compare(op, _) => comparison_sign(*op),
            Test::In(_) => "in",
            Test::Like(_) => "like",
        }
    }
}

/// The sign is the same in a query and in SQL.
fn comparison_sign(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "!=",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

/// What a literal is compared with, as named in errors.
enum Subject {
    One(String),
    ItemOf(String),
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subject::One(name) => write!(f, "`{name}`"),
            Subject::ItemOf(name) => write!(f, "an item of `{name}`"),
        }
    }
}

/// A single-value operand. `sql` is null when the value is missing.
struct ScalarOperand<'c> {
    subject: Subject,
    scalar: &'c Scalar,
    sql: String,
    /// The parameters inside `sql`.
    params: Vec<Value>,
}

struct Compiler<'c> {
    config: &'c Config,
    sql: String,
    params: Vec<Value>,
    names: Vec<NameRef>,
}

impl<'c> Compiler<'c> {
    fn push(&mut self, sql: &str) {
        self.sql.push_str(sql);
    }

    fn finish(self) -> Compiled {
        Compiled {
            sql: self.sql,
            params: self.params,
            names: self.names,
        }
    }

    /// The `FROM` and `WHERE` of the matching notes, as `n`.
    fn matching_notes(&mut self, filter: Option<&Expr>) -> std::result::Result<(), QueryError> {
        self.push(" FROM file n WHERE n.kind = 0");
        if let Some(filter) = filter {
            self.push(" AND (");
            self.expr(filter)?;
            self.push(")");
        }
        Ok(())
    }

    fn bind(&mut self, value: Value) {
        self.push("?");
        self.params.push(value);
    }

    fn bind_list(&mut self, values: Vec<Value>) {
        self.push("(");
        for (i, value) in values.into_iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            self.bind(value);
        }
        self.push(")");
    }

    /// Writes parentheses only where precedence needs them, so a long chain does not nest
    /// in SQLite's parser.
    fn expr(&mut self, expr: &Expr) -> std::result::Result<(), QueryError> {
        match expr {
            Expr::Or(left, right) => {
                self.expr(left)?;
                self.push(" OR ");
                self.expr(right)
            }
            Expr::And(left, right) => {
                self.and_operand(left)?;
                self.push(" AND ");
                self.and_operand(right)
            }
            Expr::Not(negated) => {
                self.push("NOT (");
                self.expr(negated)?;
                self.push(")");
                Ok(())
            }
            Expr::Compare { operand, op, value } => {
                self.scalar_condition(operand, &Test::Compare(*op, value))
            }
            Expr::In { operand, values } => self.scalar_condition(operand, &Test::In(values)),
            Expr::Like { operand, pattern } => self.scalar_condition(operand, &Test::Like(pattern)),
            Expr::Has {
                field,
                mode,
                values,
            } => self.has(field, *mode, values),
            Expr::Exists(field) => {
                let (index, _) = self.resolve(field)?;
                self.push(&format!("n.f{index} IS NOT NULL"));
                Ok(())
            }
            Expr::LinksTo(name) => {
                self.push("n.id IN (SELECT src FROM link WHERE target = ");
                self.bind_note_name(name, false)?;
                self.push(" AND by_path = 0)");
                Ok(())
            }
            Expr::LinkedBy(name) => {
                self.push(
                    "n.key IN (SELECT l.target FROM link l JOIN file s ON s.id = l.src \
                     WHERE s.kind = 0 AND s.key = ",
                );
                self.bind_note_name(name, true)?;
                self.push(" AND l.by_path = 0)");
                Ok(())
            }
            Expr::Orphan => {
                self.push(ORPHAN);
                Ok(())
            }
            Expr::BrokenLinks => {
                self.push(&format!(
                    "n.id IN (SELECT l.src FROM link l WHERE {BROKEN_LINK})"
                ));
                Ok(())
            }
        }
    }

    fn and_operand(&mut self, expr: &Expr) -> std::result::Result<(), QueryError> {
        if !matches!(expr, Expr::Or(..)) {
            return self.expr(expr);
        }
        self.push("(");
        self.expr(expr)?;
        self.push(")");
        Ok(())
    }

    fn scalar_condition(
        &mut self,
        operand: &Operand,
        test: &Test,
    ) -> std::result::Result<(), QueryError> {
        let ScalarOperand {
            subject,
            scalar,
            sql,
            params,
        } = self.scalar_operand(operand, test)?;
        self.push(&format!("({sql} IS NOT NULL AND {sql} "));
        self.params.extend(params.iter().cloned());
        self.params.extend(params);
        match test {
            Test::Compare(op, literal) => {
                self.push(comparison_sign(*op));
                self.push(" ");
                self.bind(typed_value(literal, scalar, &subject)?);
            }
            Test::In(literals) => {
                let values = literals
                    .iter()
                    .map(|literal| typed_value(literal, scalar, &subject))
                    .collect::<std::result::Result<_, _>>()?;
                self.push("IN ");
                self.bind_list(values);
            }
            Test::Like(pattern) => {
                self.push("GLOB ");
                self.bind(glob(string(pattern), &pattern.span)?);
            }
        }
        self.push(")");
        Ok(())
    }

    /// Checks that `test` works on `operand`, but not the literals in `test`.
    fn scalar_operand(
        &self,
        operand: &Operand,
        test: &Test,
    ) -> std::result::Result<ScalarOperand<'c>, QueryError> {
        match operand {
            Operand::Path(_) => Ok(ScalarOperand {
                subject: Subject::One("path".to_string()),
                scalar: &Scalar::String,
                sql: "n.path_nfc".to_string(),
                params: Vec::new(),
            }),
            Operand::Field(field) => {
                let (index, field_type) = self.resolve(field)?;
                Ok(ScalarOperand {
                    subject: Subject::One(query_name(field)),
                    scalar: check_scalar_test(field, field_type, test)?,
                    sql: format!("n.f{index}"),
                    params: Vec::new(),
                })
            }
            Operand::DateFormat { field, format, .. } => {
                let (index, field_type) = self.resolve(field)?;
                if !matches!(field_type, FieldType::One(Scalar::Date(_))) {
                    return Err(wrong_operator(
                        "date_format",
                        field,
                        field_type,
                        Some("use a field that holds one date"),
                    ));
                }
                let pieces = parse_output_format(string(format))
                    .map_err(|message| error(message, &format.span))?;
                let (sql, params) = formatted_date(&format!("n.f{index}"), pieces);
                Ok(ScalarOperand {
                    subject: Subject::One("date_format".to_string()),
                    scalar: &Scalar::String,
                    sql,
                    params,
                })
            }
        }
    }

    fn has(
        &mut self,
        field: &Field,
        mode: HasMode,
        values: &[Literal],
    ) -> std::result::Result<(), QueryError> {
        let (index, field_type) = self.resolve(field)?;
        let FieldType::List(scalar) = field_type else {
            let operator = match mode {
                HasMode::One => "has",
                HasMode::Any => "has any",
                HasMode::All => "has all",
            };
            return Err(wrong_operator(
                operator,
                field,
                field_type,
                Some("use `=` or `in`"),
            ));
        };
        let subject = Subject::ItemOf(query_name(field));
        match mode {
            HasMode::One | HasMode::Any => self.has_any(index, scalar, &subject, values),
            HasMode::All => {
                self.push("(");
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        self.push(" AND ");
                    }
                    self.has_any(index, scalar, &subject, slice::from_ref(value))?;
                }
                self.push(")");
                Ok(())
            }
        }
    }

    fn has_any(
        &mut self,
        field_index: usize,
        scalar: &Scalar,
        subject: &Subject,
        literals: &[Literal],
    ) -> std::result::Result<(), QueryError> {
        let mut exact = Vec::new();
        let mut globs = Vec::new();
        for literal in literals {
            match typed_value(literal, scalar, subject)? {
                Value::Text(text) if text.contains('*') => globs.push(glob(&text, &literal.span)?),
                value => exact.push(value),
            }
        }

        self.push(&format!(
            "n.id IN (SELECT note FROM list_item WHERE field = {field_index} AND ("
        ));
        let has_both = !exact.is_empty() && !globs.is_empty();
        if !exact.is_empty() {
            self.push("value IN ");
            self.bind_list(exact);
        }
        if has_both {
            self.push(" OR ");
        }
        self.push_globs(&globs);
        self.push("))");
        Ok(())
    }

    /// Matches `value` against any of `globs`. The conditions form a balanced tree, because
    /// a chain of 498 in a subquery already exceeds SQLite's expression depth of 1000.
    fn push_globs(&mut self, globs: &[Value]) {
        match globs {
            [] => {}
            [glob] => {
                self.push("value GLOB ");
                self.bind(glob.clone());
            }
            _ => {
                let (left, right) = globs.split_at(globs.len() / 2);
                self.push("(");
                self.push_globs(left);
                self.push(" OR ");
                self.push_globs(right);
                self.push(")");
            }
        }
    }

    fn bind_note_name(
        &mut self,
        name: &Literal,
        must_be_note: bool,
    ) -> std::result::Result<(), QueryError> {
        let key = link_key(string(name)).ok_or_else(|| error("not a note name", &name.span))?;
        self.bind(Value::Text(key.clone()));
        self.names.push(NameRef {
            key,
            must_be_note,
            span: name.span.clone(),
        });
        Ok(())
    }

    fn order_by(&mut self, order: &[Sort]) -> std::result::Result<(), QueryError> {
        self.push(" ORDER BY ");
        for (
            i,
            Sort {
                operand,
                descending,
            },
        ) in order.iter().enumerate()
        {
            let (column, span) = match operand {
                Operand::Path(span) => ("n.path_nfc".to_string(), span),
                Operand::Field(field) => {
                    let (index, field_type) = self.resolve(field)?;
                    if matches!(field_type, FieldType::List(_)) {
                        return Err(wrong_operator("order by", field, field_type, None));
                    }
                    (format!("n.f{index}"), &field.span)
                }
                Operand::DateFormat { .. } => {
                    unreachable!("the parser rejects `date_format` in `order by`")
                }
            };
            if i == MAX_SORT_FIELDS {
                return Err(error(
                    format!("query sorts by more than {MAX_SORT_FIELDS} fields"),
                    span,
                ));
            }
            let direction = if *descending { "DESC" } else { "ASC" };
            self.push(&format!("{column} {direction} NULLS LAST, "));
        }
        self.push("n.path_nfc, n.path");
        Ok(())
    }

    /// The position and type of a configured field.
    fn resolve(&self, field: &Field) -> std::result::Result<(usize, &'c FieldType), QueryError> {
        let fields = &self.config.fields;
        match (
            self.config.field_index(&field.name),
            fields.get(&field.name),
        ) {
            (Some(index), Some(field_type)) => Ok((index, field_type)),
            _ => {
                let names: Vec<String> = fields.keys().map(|name| format!("fm.{name}")).collect();
                Err(error_with_help(
                    format!("unknown field `{}`", query_name(field)),
                    &field.span,
                    format!("queryable fields are {}", names.join(", ")),
                ))
            }
        }
    }
}

fn query_name(field: &Field) -> String {
    format!("fm.{}", field.name)
}

/// The type of the field when `test` works on it.
fn check_scalar_test<'c>(
    field: &Field,
    field_type: &'c FieldType,
    test: &Test,
) -> std::result::Result<&'c Scalar, QueryError> {
    let help = match (field_type, test) {
        (FieldType::List(_), Test::In(_)) => Some("use `has any`"),
        (FieldType::List(_), _) => Some("use `has`"),
        (FieldType::One(Scalar::Date(_)), Test::Like(_)) => {
            Some("use `date_format` to match part of a date")
        }
        (FieldType::One(Scalar::Number), Test::Like(_)) => None,
        (
            FieldType::One(Scalar::Bool),
            Test::Like(_) | Test::Compare(CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, _),
        ) => Some("use `=`"),
        (FieldType::One(scalar), _) => return Ok(scalar),
    };
    Err(wrong_operator(test.operator(), field, field_type, help))
}

fn wrong_operator(
    operator: &str,
    field: &Field,
    field_type: &FieldType,
    help: Option<&str>,
) -> QueryError {
    let kind = match field_type {
        FieldType::List(_) => "list",
        FieldType::One(Scalar::String) => "text field",
        FieldType::One(Scalar::Number) => "number field",
        FieldType::One(Scalar::Bool) => "bool field",
        FieldType::One(Scalar::Date(_)) => "date field",
    };
    QueryError {
        help: help.map(str::to_string),
        ..error(
            format!(
                "`{operator}` does not work on the {kind} `{}`",
                query_name(field)
            ),
            &field.span,
        )
    }
}

/// The value to bind for a literal that is compared with `subject`, which has type `scalar`.
fn typed_value(
    literal: &Literal,
    scalar: &Scalar,
    subject: &Subject,
) -> std::result::Result<Value, QueryError> {
    match (scalar, &literal.value) {
        (Scalar::String, LiteralValue::Text(text)) => Ok(Value::Text(text.clone())),
        (Scalar::Number, LiteralValue::Int(int)) => Ok(Value::Integer(*int)),
        (Scalar::Number, LiteralValue::Real(real)) => Ok(Value::Real(*real)),
        (Scalar::Bool, LiteralValue::Bool(bool)) => Ok(Value::Integer((*bool).into())),
        (Scalar::Date(_), LiteralValue::Text(text)) if is_full_date(text) => {
            Ok(Value::Text(text.clone()))
        }
        (Scalar::Date(_), LiteralValue::Text(text)) => Err(bad_date(text, &literal.span, subject)),
        (_, value) => {
            let expected = match scalar {
                Scalar::String => "text",
                Scalar::Number => "a number",
                Scalar::Bool => "a bool",
                Scalar::Date(_) => "a date",
            };
            let found = match value {
                LiteralValue::Text(_) => "text",
                LiteralValue::Int(_) | LiteralValue::Real(_) => "a number",
                LiteralValue::Bool(_) => "a bool",
            };
            Err(error(
                format!("{subject} is {expected}, but this is {found}"),
                &literal.span,
            ))
        }
    }
}

fn bad_date(text: &str, span: &Range<usize>, subject: &Subject) -> QueryError {
    let partial_format = if is_full_date(&format!("{text}-01-01")) {
        Some("YYYY")
    } else if is_full_date(&format!("{text}-01")) {
        Some("YYYY-MM")
    } else {
        None
    };
    let message = match partial_format {
        Some(_) => "not a full date",
        None => "not a date",
    };
    let help = match (partial_format, subject) {
        (Some(format), Subject::One(field)) => {
            format!("compare `date_format({field}, '{format}')` instead")
        }
        // `date_format` does not work on lists.
        _ => "use a real date as YYYY-MM-DD".to_string(),
    };
    error_with_help(message, span, help)
}

/// The text of a literal in a place where the parser accepts only text.
fn string(literal: &Literal) -> &str {
    match &literal.value {
        LiteralValue::Text(text) => text,
        other => unreachable!("the parser accepts only text here, not {other:?}"),
    }
}

fn glob(pattern: &str, span: &Range<usize>) -> std::result::Result<Value, QueryError> {
    let glob = pattern_to_glob(pattern);
    if glob.len() > MAX_GLOB_LENGTH {
        return Err(error("pattern is too long", span));
    }
    Ok(Value::Text(glob))
}

/// SQL for a stored date in an output format, and its parameters. It is null when the date
/// is missing or lacks a part.
fn formatted_date(column: &str, pieces: Vec<FormatPiece>) -> (String, Vec<Value>) {
    let mut needed_length = 0;
    let mut params = Vec::new();
    let terms: Vec<String> = pieces
        .into_iter()
        .map(|piece| match piece {
            FormatPiece::Text(text) => {
                params.push(Value::Text(text));
                "?".to_string()
            }
            FormatPiece::Part(part) => {
                // Dates are stored as a prefix of `YYYY-MM-DD`.
                let (start, length) = match part {
                    DatePart::Year => (1, 4),
                    DatePart::Month => (6, 2),
                    DatePart::Day => (9, 2),
                };
                needed_length = needed_length.max(start + length - 1);
                format!("substr({column}, {start}, {length})")
            }
        })
        .collect();
    let sql = format!(
        "CASE WHEN length({column}) >= {needed_length} THEN {} END",
        terms.join(" || ")
    );
    (sql, params)
}

#[cfg(test)]
mod tests {
    use rusqlite::params_from_iter;

    use super::*;
    use crate::db::{INSERT_LINK, create_indexes, create_tables};
    use crate::error::Error;
    use crate::query::parse;
    use crate::text::nfc;
    use crate::vault::Kind;

    const TYPES: &str = r#"
        [frontmatter.types]
        title = 'string'
        source = 'string'
        count = 'number'
        done = 'bool'
        date = 'date("YYYY", "YYYY-MM", "YYYY-MM-DD")'
        tags = 'list(string)'
        counts = 'list(number)'
        flags = 'list(bool)'
        dates = 'list(date("YYYY", "YYYY-MM", "YYYY-MM-DD"))'
        "제목" = 'string'
    "#;

    struct Vault {
        config: Config,
        conn: Connection,
    }

    impl Vault {
        fn new() -> Self {
            let config = Config::parse(TYPES).unwrap();
            let conn = Connection::open_in_memory().unwrap();
            create_tables(&conn, &config).unwrap();
            create_indexes(&conn).unwrap();
            Vault { config, conn }
        }

        /// One note `<name>.md` for each value of `field`, or without it for `None`.
        fn with_values(field: &str, notes: &[(&str, Option<&[&str]>)]) -> Self {
            let vault = Vault::new();
            for (name, values) in notes {
                let path = format!("{name}.md");
                match values {
                    Some(values) => vault.note(&path, &[(field, *values)]),
                    None => vault.note(&path, &[]),
                };
            }
            vault
        }

        fn file(&self, path: &str, kind: Kind) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO file (path, mtime_ns, ctime_ns, size, recheck, kind, key, path_nfc, fm)
                     VALUES (?, 0, 0, 0, 0, ?, ?, ?, '{}')",
                    params![path, kind as i64, link_key(path).unwrap(), nfc(path)],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        /// Values are plain YAML scalars. A single-value field takes exactly one.
        fn note(&self, path: &str, fields: &[(&str, &[&str])]) -> i64 {
            let id = self.file(path, Kind::Note);
            for (name, texts) in fields {
                let index = self.config.field_index(name).unwrap();
                let read =
                    |scalar: &Scalar, text: &str| Value::from(scalar.read(text, true).unwrap().sql);
                let column = match &self.config.fields[*name] {
                    FieldType::One(scalar) => {
                        assert_eq!(texts.len(), 1, "{name}");
                        read(scalar, texts[0])
                    }
                    FieldType::List(scalar) => {
                        for text in *texts {
                            self.conn
                                .execute(
                                    "INSERT INTO list_item (note, field, value) VALUES (?, ?, ?)",
                                    params![id, index as i64, read(scalar, text)],
                                )
                                .unwrap();
                        }
                        Value::Integer(texts.len() as i64)
                    }
                };
                self.conn
                    .execute(
                        &format!("UPDATE file SET f{index} = ? WHERE id = ?"),
                        params![column, id],
                    )
                    .unwrap();
            }
            id
        }

        fn link(&self, src: i64, target: &str, by_path: bool) {
            self.conn
                .execute(INSERT_LINK, params![src, 1, target, by_path])
                .unwrap();
        }

        fn compile(&self, query: &str) -> std::result::Result<Compiled, QueryError> {
            compile(&parse(query).unwrap(), &self.config)
        }

        fn select(&self, query: &str) -> std::result::Result<Vec<String>, QueryError> {
            let compiled = self.compile(query)?;
            compiled.check_names(&self.conn).unwrap()?;
            let mut statement = self
                .conn
                .prepare(&compiled.sql)
                .unwrap_or_else(|error| panic!("{query:.200}: {error}"));
            assert_eq!(statement.parameter_count(), compiled.params.len());
            Ok(statement
                .query_map(params_from_iter(compiled.params), |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap_or_else(|error| panic!("{query:.200}: {error}")))
        }

        /// The names of the matching notes, without `.md` and joined by spaces.
        #[track_caller]
        fn names(&self, query: &str) -> String {
            let paths = self
                .select(query)
                .unwrap_or_else(|error| panic!("{query}: {error:?}"));
            let names: Vec<&str> = paths
                .iter()
                .map(|path| path.strip_suffix(".md").unwrap())
                .collect();
            names.join(" ")
        }

        /// Checks `condition` and that `not` gives exactly the other notes, which fails when
        /// the condition is null for any note.
        #[track_caller]
        fn check(&self, condition: &str, expected: &str) {
            assert_eq!(self.names(condition), expected, "{condition}");
            let all = self.names("");
            let others: Vec<&str> = all
                .split(' ')
                .filter(|name| !expected.split(' ').any(|matched| matched == *name))
                .collect();
            let negated = format!("not {condition}");
            assert_eq!(self.names(&negated), others.join(" "), "{negated}");
            let twice = format!("not not {condition}");
            assert_eq!(self.names(&twice), expected, "{twice}");
        }

        #[track_caller]
        fn check_all(&self, cases: &[(&str, &str)]) {
            for (condition, expected) in cases {
                self.check(condition, expected);
            }
        }

        fn plan(&self, query: &str) -> Vec<String> {
            let compiled = self.compile(query).unwrap();
            self.conn
                .prepare(&format!("EXPLAIN QUERY PLAN {}", compiled.sql))
                .unwrap()
                .query_map(params_from_iter(compiled.params), |row| row.get("detail"))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }
    }

    // Whole queries

    #[test]
    fn readme_examples() {
        let vault = Vault::new();
        let hub = vault.note(
            "hub.md",
            &[("date", &["2026-12-05"]), ("tags", &["topic/infra/aws"])],
        );
        vault.note(
            "vpc-peering.md",
            &[
                ("date", &["2026-12-01"]),
                ("tags", &["topic/infra/vpc", "status/archived"]),
            ],
        );
        vault.note(
            "para/go.md",
            &[
                ("date", &["2026-12-02"]),
                ("tags", &["topic/go"]),
                ("source", &["a"]),
            ],
        );
        vault.note(
            "para/nix.md",
            &[
                ("date", &["2025-01-01"]),
                ("tags", &["topic/nix", "topic/go"]),
            ],
        );
        vault.link(hub, "vpc-peering", false);
        vault.link(hub, "missing", false);

        for (query, expected) in [
            (
                "fm.tags has 'topic/infra/*' and not fm.tags has 'status/archived'",
                "hub",
            ),
            (
                "fm.date > '2026-12-01' and fm.tags has any ('topic/go', 'topic/nix')",
                "para/go",
            ),
            (
                "links_to('vpc-peering') or orphan() order by fm.date desc limit 20",
                "hub para/go para/nix",
            ),
            (
                "date_format(fm.date, 'YYYY-MM') = '2026-12'",
                "hub para/go vpc-peering",
            ),
            ("fm.source in ('a', 'b')", "para/go"),
            ("fm.tags has 'a'", ""),
            ("fm.tags has any ('a', 'b')", ""),
            ("fm.tags has all ('a', 'b')", ""),
            ("path like 'para/*'", "para/go para/nix"),
            ("exists(fm.source)", "para/go"),
            ("not fm.source = 'a'", "hub para/nix vpc-peering"),
            ("linked_by('hub')", "vpc-peering"),
            ("orphan()", "para/go para/nix"),
            ("broken_links()", "hub"),
        ] {
            assert_eq!(vault.names(query), expected, "{query}");
        }
    }

    #[test]
    fn only_notes_are_listed_with_their_frontmatter() {
        let vault = Vault::new();
        vault.note("b.md", &[]);
        vault.note("a.md", &[]);
        vault.file("README.md", Kind::Excluded);
        vault.file("image.png", Kind::Attachment);
        assert_eq!(vault.names(""), "a b");
        assert_eq!(vault.names("path = 'a.md' or path != 'a.md'"), "a b");

        let compiled = vault.compile("path = 'a.md'").unwrap();
        let fm: String = vault
            .conn
            .query_row(&compiled.sql, params_from_iter(compiled.params), |row| {
                row.get("fm")
            })
            .unwrap();
        assert_eq!(fm, "{}");
    }

    #[test]
    fn precedence_is_kept() {
        // Each letter in a name is a condition that holds for the note.
        let vault = Vault::new();
        for name in ["-", "a", "ab", "abc", "ac", "b", "bc", "c"] {
            let fields: Vec<(&str, &[&str])> = [("a", "title"), ("b", "source"), ("c", "제목")]
                .into_iter()
                .filter(|(letter, _)| name.contains(letter))
                .map(|(_, field)| (field, &["x"][..]))
                .collect();
            vault.note(&format!("{name}.md"), &fields);
        }
        for (shape, expected) in [
            ("A or B and C", "a ab abc ac bc"),
            ("(A or B) and C", "abc ac bc"),
            ("A and B or C", "ab abc ac bc c"),
            ("A and (B or C)", "ab abc ac"),
            ("A and (B and C)", "abc"),
            ("A or (B or C)", "a ab abc ac b bc c"),
            ("not A and B", "b bc"),
            ("not (A and B)", "- a ac b bc c"),
            ("not (A or B)", "- c"),
            ("not A or B", "- ab abc b bc c"),
            ("A and not (B or not C)", "ac"),
        ] {
            let query = shape
                .replace('A', "exists(fm.title)")
                .replace('B', "exists(fm.source)")
                .replace('C', "exists(fm.제목)");
            assert_eq!(vault.names(&query), expected, "{shape}");
        }
    }

    // Single values

    #[test]
    fn text_operators() {
        let vault = Vault::with_values(
            "source",
            &[
                ("a", Some(&["a"])),
                ("b", Some(&["b"])),
                ("c", Some(&["c"])),
                ("none", None),
                ("star", Some(&["*"])),
                ("upper", Some(&["B"])),
            ],
        );
        vault.check_all(&[
            ("fm.source = 'b'", "b"),
            ("fm.source = 'z'", ""),
            ("fm.source != 'b'", "a c star upper"),
            ("fm.source < 'b'", "a star upper"),
            ("fm.source <= 'b'", "a b star upper"),
            ("fm.source > 'b'", "c"),
            ("fm.source >= 'b'", "b c"),
            ("fm.source in ('a')", "a"),
            ("fm.source in ('a', 'c', 'z')", "a c"),
            ("fm.source in ('x', 'y', 'z')", ""),
            ("fm.source = '*'", "star"),
            ("fm.source in ('*', 'a', 'z')", "a star"),
            ("fm.source like 'b'", "b"),
            ("fm.source like '*'", "a b c star upper"),
            ("fm.source like 'z*'", ""),
            ("exists(fm.source)", "a b c star upper"),
        ]);
    }

    #[test]
    fn text_that_looks_like_a_number_stays_text() {
        let vault = Vault::with_values(
            "title",
            &[("a", Some(&["007"])), ("b", Some(&["7"])), ("c", None)],
        );
        vault.check_all(&[
            ("fm.title = '7'", "b"),
            ("fm.title = '007'", "a"),
            ("fm.title in ('7', '8', '9')", "b"),
            ("fm.title like '0*'", "a"),
        ]);
    }

    #[test]
    fn path_operators() {
        let vault = Vault::new();
        vault.note("a/x.md", &[]);
        vault.note("a/y.md", &[]);
        // Decomposed, as macOS can store it.
        let decomposed = "\u{1100}\u{1161}.md";
        vault.note(decomposed, &[]);
        for (query, expected) in [
            ("path = 'a/x.md'", &["a/x.md"][..]),
            ("path = '가.md'", &[decomposed]),
            ("path != 'a/x.md'", &["a/y.md", decomposed]),
            ("not path = 'a/x.md'", &["a/y.md", decomposed]),
            ("path < 'a/y.md'", &["a/x.md"]),
            ("path <= 'a/y.md'", &["a/x.md", "a/y.md"]),
            ("path > 'a/y.md'", &[decomposed]),
            ("path >= 'a/y.md'", &["a/y.md", decomposed]),
            ("path in ('a/x.md', '가.md')", &["a/x.md", decomposed]),
            ("not path in ('a/x.md', '가.md')", &["a/y.md"]),
            ("path like '*y.md'", &["a/y.md"]),
            ("not path like 'a*'", &[decomposed]),
        ] {
            assert_eq!(vault.select(query).unwrap(), expected, "{query}");
        }
    }

    #[test]
    fn number_operators() {
        let vault = Vault::with_values(
            "count",
            &[
                ("a", Some(&["-1"])),
                ("b", Some(&["2"])),
                ("c", Some(&["2.0"])),
                ("d", Some(&["2.5"])),
                ("e", Some(&["10"])),
                ("none", None),
            ],
        );
        vault.check_all(&[
            ("fm.count = 2", "b c"),
            ("fm.count = 2.0", "b c"),
            ("fm.count = 3", ""),
            ("fm.count != 2", "a d e"),
            ("fm.count < 2.5", "a b c"),
            ("fm.count <= 2.5", "a b c d"),
            ("fm.count > 2", "d e"),
            ("fm.count >= 2", "b c d e"),
            ("fm.count >= -1", "a b c d e"),
            ("fm.count in (2)", "b c"),
            ("fm.count in (2, 2.5, 7)", "b c d"),
            ("fm.count in (7, 8, 9)", ""),
            ("exists(fm.count)", "a b c d e"),
        ]);
    }

    #[test]
    fn bool_operators() {
        let vault = Vault::with_values(
            "done",
            &[
                ("no", Some(&["false"])),
                ("none", None),
                ("yes", Some(&["true"])),
            ],
        );
        vault.check_all(&[
            ("fm.done = true", "yes"),
            ("fm.done = false", "no"),
            ("fm.done != true", "no"),
            ("fm.done != false", "yes"),
            ("fm.done in (true)", "yes"),
            ("fm.done in (true, false, true)", "no yes"),
            ("exists(fm.done)", "no yes"),
        ]);
    }

    /// The notes with a date, `a` to `f`, are in date order.
    fn dated_vault() -> Vault {
        Vault::with_values(
            "date",
            &[
                ("a", Some(&["2016-12-31"])),
                ("b", Some(&["2017"])),
                ("c", Some(&["2017-01"])),
                ("d", Some(&["2017-01-01"])),
                ("e", Some(&["2017-01-02"])),
                ("f", Some(&["2017-02"])),
                ("none", None),
            ],
        )
    }

    #[test]
    fn date_operators() {
        dated_vault().check_all(&[
            ("fm.date = '2017-01-01'", "d"),
            ("fm.date = '2020-02-29'", ""),
            ("fm.date != '2017-01-01'", "a b c e f"),
            ("fm.date < '2017-01-01'", "a b c"),
            ("fm.date <= '2017-01-01'", "a b c d"),
            ("fm.date > '2017-01-01'", "e f"),
            ("fm.date >= '2017-01-01'", "d e f"),
            ("fm.date in ('2017-01-01')", "d"),
            (
                "fm.date in ('2017-01-02', '2016-12-31', '2020-01-01')",
                "a e",
            ),
            ("exists(fm.date)", "a b c d e f"),
        ]);
    }

    #[test]
    fn date_format_skips_dates_without_every_part() {
        dated_vault().check_all(&[
            ("date_format(fm.date, 'YYYY') = '2017'", "b c d e f"),
            ("date_format(fm.date, 'YYYY') != '2017'", "a"),
            ("date_format(fm.date, 'YYYY') < '2017'", "a"),
            ("date_format(fm.date, 'YYYY') <= '2017'", "a b c d e f"),
            ("date_format(fm.date, 'YYYY') > '2016'", "b c d e f"),
            ("date_format(fm.date, 'YYYY') >= '2018'", ""),
            ("date_format(fm.date, 'YYYY') = '2017-01-01'", ""),
            ("date_format(fm.date, 'YYYY-MM') = '2017-01'", "c d e"),
            ("date_format(fm.date, 'YYYY-MM') != '2017-01'", "a f"),
            ("date_format(fm.date, 'MM') = '01'", "c d e"),
            ("date_format(fm.date, 'MM') != '01'", "a f"),
            ("date_format(fm.date, 'DD') != '01'", "a e"),
            ("date_format(fm.date, 'YYYY DD') like '*'", "a d e"),
            ("date_format(fm.date, 'MM-DD') in ('01-01', '12-31')", "a d"),
            (
                "date_format(fm.date, 'MM-DD') in ('01-01', '12-31', 'x')",
                "a d",
            ),
            ("date_format(fm.date, 'DD.MM.YYYY') = '02.01.2017'", "e"),
            ("date_format(fm.date, 'YYYYMMDD') like '2017*'", "d e"),
            ("date_format(fm.date, 'YYYY년 MM월') = '2017년 02월'", "f"),
            ("date_format(fm.date, '''?[YYYY]*') = '''?[2016]*'", "a"),
        ]);
    }

    // Lists

    #[test]
    fn has_on_text_lists() {
        let vault = Vault::with_values(
            "tags",
            &[
                ("ab", Some(&["t/a", "t/b"])),
                ("ac", Some(&["t/a", "s/c"])),
                ("b", Some(&["t/b"])),
                ("empty", Some(&[])),
                ("none", None),
            ],
        );
        vault.check_all(&[
            ("fm.tags has 't/a'", "ab ac"),
            ("fm.tags has 't'", ""),
            ("fm.tags has 't/*'", "ab ac b"),
            ("fm.tags has '*'", "ab ac b"),
            ("fm.tags has 'z*'", ""),
            ("fm.tags has any ('t/a')", "ab ac"),
            ("fm.tags has any ('t/b', 's/c')", "ab ac b"),
            ("fm.tags has any ('s/*', 'z*')", "ac"),
            ("fm.tags has any ('t/b', 's/*', 'z', '*c')", "ab ac b"),
            ("fm.tags has any ('y', 'z*')", ""),
            ("fm.tags has all ('t/a')", "ab ac"),
            ("fm.tags has all ('t/a', 't/b')", "ab"),
            ("fm.tags has all ('t/*', '*/c')", "ac"),
            ("fm.tags has all ('t/a', 'z')", ""),
            // One item can match several values.
            ("fm.tags has all ('t/*', 't/b', 't/b')", "ab b"),
            ("exists(fm.tags)", "ab ac b empty"),
        ]);
    }

    #[test]
    fn has_on_other_lists() {
        let vault = Vault::new();
        vault.note(
            "a.md",
            &[
                ("counts", &["1", "2.5"]),
                ("flags", &["true"]),
                ("dates", &["2017", "2026-12-01"]),
            ],
        );
        vault.note(
            "b.md",
            &[
                ("counts", &["1.0"]),
                ("flags", &["true", "false"]),
                ("dates", &["2017-01-01"]),
                // The same text as an item of `dates` in the other note.
                ("tags", &["2026-12-01"]),
            ],
        );
        vault.note(
            "empty.md",
            &[("counts", &[]), ("flags", &[]), ("dates", &[])],
        );
        vault.note("none.md", &[]);
        vault.check_all(&[
            ("fm.counts has 1", "a b"),
            ("fm.counts has 2", ""),
            ("fm.counts has any (2.5, 3)", "a"),
            ("fm.counts has all (1, 2.5)", "a"),
            ("fm.flags has false", "b"),
            ("fm.flags has any (true, false)", "a b"),
            ("fm.flags has all (true, false)", "b"),
            ("fm.dates has '2026-12-01'", "a"),
            ("fm.dates has '2017-01-01'", "b"),
            ("fm.dates has any ('2017-01-01', '2026-12-01')", "a b"),
            ("fm.dates has all ('2017-01-01', '2026-12-01')", ""),
            ("exists(fm.counts)", "a b empty"),
            ("exists(fm.flags)", "a b empty"),
            ("exists(fm.dates)", "a b empty"),
        ]);
    }

    #[test]
    fn only_star_is_special_in_patterns() {
        const TEXTS: [(&str, &str); 7] = [
            ("backslash", r"x\*y"),
            ("bracket", "x[a]y"),
            ("letter", "xay"),
            ("percent", "x%y"),
            ("question", "x?y"),
            ("slash", "x/a/y"),
            ("underscore", "x_y"),
        ];
        let vault = Vault::new();
        for (name, text) in TEXTS {
            vault.note(
                &format!("{name}.md"),
                &[("source", &[text]), ("tags", &[text])],
            );
        }
        let every_note = "backslash bracket letter percent question slash underscore";
        for (pattern, expected) in [
            ("x*y", every_note),
            ("x[a]*", "bracket"),
            ("*?*", "question"),
            ("*?y", "question"),
            ("x%*", "percent"),
            ("*_y", "underscore"),
            (r"x\*", "backslash"),
            ("X*", ""),
            ("x?y", "question"),
            ("x[a]y", "bracket"),
            ("x%y", "percent"),
            ("x_y", "underscore"),
        ] {
            vault.check(&format!("fm.source like '{pattern}'"), expected);
            vault.check(&format!("fm.tags has '{pattern}'"), expected);
        }
    }

    // Links

    #[test]
    fn link_conditions() {
        let vault = Vault::new();
        let a = vault.note("a.md", &[]);
        let b = vault.note("b.md", &[]);
        vault.note("d1/dup.md", &[]);
        let dup = vault.note("d2/dup.md", &[]);
        let own = vault.note("own.md", &[]);
        let readme = vault.file("README.md", Kind::Excluded);
        vault.file("image.png", Kind::Attachment);
        vault.link(a, "b", false);
        vault.link(a, "b", false);
        vault.link(a, "image.png", false);
        vault.link(b, "dup", false);
        vault.link(dup, "missing", false);
        vault.link(own, "own", false);
        vault.link(own, "README", false);
        vault.link(readme, "own", false);
        vault.link(readme, "a", false);
        // Markdown links count only in `broken_links`.
        vault.link(b, "own.md", true);
        vault.link(a, "gone.md", true);
        vault.check_all(&[
            ("links_to('b')", "a"),
            ("links_to('a')", ""),
            ("links_to('dup')", "b"),
            ("links_to('missing')", "d2/dup"),
            ("links_to('image.png')", "a"),
            ("links_to('own')", "own"),
            ("linked_by('a')", "b"),
            ("linked_by('b')", "d1/dup d2/dup"),
            ("linked_by('dup')", ""),
            ("linked_by('own')", "own"),
            ("orphan()", "own"),
            ("broken_links()", "a d2/dup"),
        ]);
    }

    #[test]
    fn links_count_only_matching_notes_and_by_name() {
        let vault = Vault::new();
        let a = vault.note("a.md", &[]);
        let b = vault.note("b.md", &[]);
        let excluded = vault.file("README.md", Kind::Excluded);
        let readme = vault.note("docs/README.md", &[]);
        let twice = vault.note("x.md.md", &[]);
        vault.file("image.png", Kind::Attachment);
        vault.link(excluded, "a", false);
        vault.link(readme, "b", false);
        vault.link(a, "image.png", false);
        vault.link(b, "image.png", true);
        vault.link(twice, "x.md", true);
        vault.check_all(&[
            ("linked_by('README')", "b"),
            ("links_to('image.png')", "a"),
            ("linked_by('x.md.md')", ""),
        ]);
    }

    #[test]
    fn note_names_are_normalized() {
        let vault = Vault::new();
        let decomposed = "\u{1100}\u{1161}.md";
        let korean = vault.note(decomposed, &[]);
        let seven = vault.note("007.md", &[]);
        vault.note("7.md", &[]);
        vault.link(korean, "007", false);
        vault.link(seven, "가", false);
        for name in ["가", "가.md", "dir/가", "\u{1100}\u{1161}", " 가#heading "] {
            for condition in ["links_to", "linked_by"] {
                let query = format!("{condition}('{name}')");
                assert_eq!(vault.names(&query), "007", "{query}");
            }
        }
        assert_eq!(vault.names("links_to('7')"), "");
        assert_eq!(vault.select("links_to('007')").unwrap(), [decomposed]);
        assert_eq!(
            vault.compile("links_to('d/가.md')").unwrap().names,
            [NameRef {
                key: "가".to_string(),
                must_be_note: false,
                span: 9..19,
            }]
        );
    }

    #[test]
    fn unknown_notes_are_errors_in_query_order() {
        let vault = Vault::new();
        let a = vault.note("a.md", &[]);
        let readme = vault.file("README.md", Kind::Excluded);
        vault.file("image.png", Kind::Attachment);
        vault.link(a, "missing", false);
        vault.link(readme, "only-readme", false);
        vault.link(a, "by-path", true);
        assert_eq!(vault.names("links_to('missing')"), "a");
        assert_eq!(vault.names("links_to('only-readme')"), "");
        for (query, at, name) in [
            ("links_to('x')", "'x'", "x"),
            ("links_to('by-path')", "'by-path'", "by-path"),
            ("links_to('image.png')", "'image.png'", "image.png"),
            ("linked_by('missing')", "'missing'", "missing"),
            ("linked_by('d/README.md')", "'d/README.md'", "README"),
            (
                "links_to('a') and linked_by('가') or links_to('y')",
                "'가'",
                "가",
            ),
        ] {
            let start = query.find(at).unwrap();
            let expected = error(
                format!("no note is named `{name}`"),
                &(start..start + at.len()),
            );
            assert_eq!(vault.select(query), Err(expected), "{query}");
        }
    }

    #[test]
    fn database_failure_is_not_a_query_error() {
        let compiled = Vault::new().compile("links_to('a')").unwrap();
        let without_tables = Connection::open_in_memory().unwrap();
        assert!(matches!(
            compiled.check_names(&without_tables),
            Err(Error::Sql(_))
        ));
    }

    // Order and limit

    #[test]
    fn order_by_one_field_and_limit() {
        let vault = dated_vault();
        for (query, expected) in [
            ("order by fm.date", "a b c d e f none"),
            ("order by fm.date asc", "a b c d e f none"),
            ("order by fm.date desc", "f e d c b a none"),
            ("order by path desc limit 2", "none f"),
            ("limit 0", ""),
            ("limit 3", "a b c"),
            ("limit 4294967295", "a b c d e f none"),
        ] {
            assert_eq!(vault.names(query), expected, "{query}");
        }
    }

    #[test]
    fn order_by_several_fields() {
        let vault = Vault::new();
        for (path, count, done) in [
            ("a.md", Some("2"), Some("true")),
            ("b.md", Some("10"), Some("false")),
            ("c.md", Some("2"), None),
            ("d.md", None, Some("true")),
            ("e.md", Some("2"), Some("true")),
            ("f.md", Some("2"), Some("false")),
            ("g.md", None, None),
        ] {
            let fields: Vec<(&str, &[&str])> = [("count", &count), ("done", &done)]
                .into_iter()
                .filter_map(|(name, value)| Some((name, slice::from_ref(value.as_ref()?))))
                .collect();
            vault.note(path, &fields);
        }
        for (query, expected) in [
            ("order by fm.count, fm.done", "f a e c b d g"),
            ("order by fm.count desc, fm.done", "b f a e c d g"),
            ("order by fm.count, fm.done desc", "a e f c b d g"),
            ("order by fm.done desc, fm.count desc", "a e d b f c g"),
            ("order by fm.done, path desc", "f b e d a g c"),
        ] {
            assert_eq!(vault.names(query), expected, "{query}");
        }
    }

    // Injection

    #[test]
    fn query_text_never_reaches_the_sql() {
        for text in [
            "x' OR '1'='1",
            "x'); DROP TABLE file; --",
            "INJECTED\" OR 1=1 --",
            "INJECTED?1 :a @b $c",
            "*' OR 1=1 --",
        ] {
            let vault = Vault::new();
            let note = vault.note(
                "note.md",
                &[
                    ("title", &[text]),
                    ("tags", &[text]),
                    ("date", &["2026-12-01"]),
                ],
            );
            let named = format!("{text}.md");
            let named_note = vault.note(&named, &[]);
            vault.note("other.md", &[]);
            vault.link(note, text, false);
            vault.link(named_note, "note", false);

            let escaped = text.replace('\'', "''");
            for (query, expected) in [
                (format!("fm.title = '{escaped}'"), Some("note.md")),
                (format!("fm.title != '{escaped}'"), None),
                (
                    format!("fm.title in ('{escaped}', 'b', 'c')"),
                    Some("note.md"),
                ),
                (format!("fm.title like '{escaped}'"), Some("note.md")),
                (format!("path = '{escaped}.md'"), Some(&named)),
                (format!("path like '{escaped}.md'"), Some(&named)),
                (format!("fm.tags has '{escaped}'"), Some("note.md")),
                (
                    format!("fm.tags has any ('{escaped}', 'b')"),
                    Some("note.md"),
                ),
                (format!("fm.tags has all ('{escaped}', 'b')"), None),
                (format!("links_to('{escaped}')"), Some("note.md")),
                (format!("linked_by('{escaped}')"), Some("note.md")),
                (
                    format!("date_format(fm.date, 'YYYY{escaped}') = '2026{escaped}'"),
                    Some("note.md"),
                ),
                (format!("date_format(fm.date, 'YYYY') = '{escaped}'"), None),
            ] {
                let sql = vault.compile(&query).unwrap().sql;
                for fragment in ["1=1", "'", "\"", "DROP", "INJECTED", "--", "2026"] {
                    assert!(!sql.contains(fragment), "{query}: {sql}");
                }
                let expected = Vec::from_iter(expected);
                assert_eq!(vault.select(&query).unwrap(), expected, "{query}");
            }
        }
    }

    // Errors

    /// Each case is a query, the text that the span covers, the message, and the help. The
    /// text occurs once in the query.
    #[track_caller]
    fn check_errors(cases: &[(&str, &str, &str, Option<&str>)]) {
        let vault = Vault::new();
        for (query, at, message, help) in cases {
            let start = query.find(at).unwrap();
            assert_eq!(query.rfind(at), Some(start), "{query}");
            let expected = QueryError {
                message: message.to_string(),
                span: start..start + at.len(),
                help: help.map(str::to_string),
            };
            assert_eq!(vault.compile(query).unwrap_err(), expected, "{query}");
        }
    }

    #[test]
    fn unknown_field_errors() {
        const HELP: Option<&str> = Some(
            "queryable fields are fm.count, fm.counts, fm.date, fm.dates, fm.done, fm.flags, \
             fm.source, fm.tags, fm.title, fm.제목",
        );
        check_errors(&[
            ("fm.dat > 1", "fm.dat", "unknown field `fm.dat`", HELP),
            (
                "fm.Title = 'a'",
                "fm.Title",
                "unknown field `fm.Title`",
                HELP,
            ),
            (
                "fm.제목 = 'a' and not exists(fm.부제)",
                "fm.부제",
                "unknown field `fm.부제`",
                HELP,
            ),
            ("fm.x has 'a'", "fm.x", "unknown field `fm.x`", HELP),
            ("fm.x in ('a')", "fm.x", "unknown field `fm.x`", HELP),
            ("fm.x like 'a'", "fm.x", "unknown field `fm.x`", HELP),
            (
                "date_format(fm.x, 'YYYY') = 'a'",
                "fm.x",
                "unknown field `fm.x`",
                HELP,
            ),
            (
                "order by path, fm.x desc",
                "fm.x",
                "unknown field `fm.x`",
                HELP,
            ),
        ]);
    }

    #[test]
    fn wrong_operator_errors() {
        check_errors(&[
            (
                "fm.tags like 'a'",
                "fm.tags",
                "`like` does not work on the list `fm.tags`",
                Some("use `has`"),
            ),
            (
                "fm.tags = 'a'",
                "fm.tags",
                "`=` does not work on the list `fm.tags`",
                Some("use `has`"),
            ),
            (
                "fm.tags in ('a')",
                "fm.tags",
                "`in` does not work on the list `fm.tags`",
                Some("use `has any`"),
            ),
            (
                "fm.source has 'a'",
                "fm.source",
                "`has` does not work on the text field `fm.source`",
                Some("use `=` or `in`"),
            ),
            (
                "fm.count has any (1)",
                "fm.count",
                "`has any` does not work on the number field `fm.count`",
                Some("use `=` or `in`"),
            ),
            (
                "fm.date has all ('a')",
                "fm.date",
                "`has all` does not work on the date field `fm.date`",
                Some("use `=` or `in`"),
            ),
            (
                "fm.count like '1*'",
                "fm.count",
                "`like` does not work on the number field `fm.count`",
                None,
            ),
            (
                "fm.date like '2026*'",
                "fm.date",
                "`like` does not work on the date field `fm.date`",
                Some("use `date_format` to match part of a date"),
            ),
            (
                "fm.done like 't*'",
                "fm.done",
                "`like` does not work on the bool field `fm.done`",
                Some("use `=`"),
            ),
            (
                "date_format(fm.title, 'MM') = 'a'",
                "fm.title",
                "`date_format` does not work on the text field `fm.title`",
                Some("use a field that holds one date"),
            ),
            (
                "date_format(fm.dates, 'MM') = 'a'",
                "fm.dates",
                "`date_format` does not work on the list `fm.dates`",
                Some("use a field that holds one date"),
            ),
            (
                "order by path, fm.tags",
                "fm.tags",
                "`order by` does not work on the list `fm.tags`",
                None,
            ),
        ]);
        for operator in ["<", "<=", ">", ">="] {
            for (field, value, kind, help) in [
                ("fm.done", "true", "bool field", "use `=`"),
                ("fm.counts", "1", "list", "use `has`"),
            ] {
                check_errors(&[(
                    &format!("{field} {operator} {value}"),
                    field,
                    &format!("`{operator}` does not work on the {kind} `{field}`"),
                    Some(help),
                )]);
            }
        }
    }

    #[test]
    fn wrong_literal_errors() {
        check_errors(&[
            (
                "fm.count = '1'",
                "'1'",
                "`fm.count` is a number, but this is text",
                None,
            ),
            (
                "fm.count in (1, true)",
                "true",
                "`fm.count` is a number, but this is a bool",
                None,
            ),
            (
                "fm.title = 1984",
                "1984",
                "`fm.title` is text, but this is a number",
                None,
            ),
            (
                "path = 1.5",
                "1.5",
                "`path` is text, but this is a number",
                None,
            ),
            (
                "fm.done = 'true'",
                "'true'",
                "`fm.done` is a bool, but this is text",
                None,
            ),
            (
                "fm.date > 2026",
                "2026",
                "`fm.date` is a date, but this is a number",
                None,
            ),
            (
                "date_format(fm.date, 'YYYY') = 2026",
                "2026",
                "`date_format` is text, but this is a number",
                None,
            ),
            (
                "fm.tags has any ('a', 1)",
                "1",
                "an item of `fm.tags` is text, but this is a number",
                None,
            ),
            (
                "fm.counts has '*'",
                "'*'",
                "an item of `fm.counts` is a number, but this is text",
                None,
            ),
            (
                "fm.flags has all (true, 0)",
                "0",
                "an item of `fm.flags` is a bool, but this is a number",
                None,
            ),
        ]);
    }

    #[test]
    fn date_errors() {
        const HELP: Option<&str> = Some("use a real date as YYYY-MM-DD");
        check_errors(&[
            ("fm.date = 'today'", "'today'", "not a date", HELP),
            ("fm.date = ''", "''", "not a date", HELP),
            ("fm.date = '2026-13'", "'2026-13'", "not a date", HELP),
            (
                "fm.date in ('2024-02-29', '2026-02-29')",
                "'2026-02-29'",
                "not a date",
                HELP,
            ),
            (
                "fm.date > '2026'",
                "'2026'",
                "not a full date",
                Some("compare `date_format(fm.date, 'YYYY')` instead"),
            ),
            (
                "fm.date in ('2026-12')",
                "'2026-12'",
                "not a full date",
                Some("compare `date_format(fm.date, 'YYYY-MM')` instead"),
            ),
            (
                "fm.dates has '2026-12'",
                "'2026-12'",
                "not a full date",
                HELP,
            ),
            ("fm.dates has '2026-*'", "'2026-*'", "not a date", HELP),
            (
                "date_format(fm.date, 'Y') = 'a'",
                "'Y'",
                "date format `Y` needs `YYYY`, `MM`, or `DD`",
                None,
            ),
            (
                "date_format(fm.date, '') = 'a'",
                "''",
                "date format `` needs `YYYY`, `MM`, or `DD`",
                None,
            ),
            (
                "date_format(fm.date, 'MM MM') = 'a'",
                "'MM MM'",
                "date format `MM MM` has `MM` more than once",
                None,
            ),
        ]);
    }

    #[test]
    fn note_name_errors() {
        check_errors(&[
            ("links_to('')", "''", "not a note name", None),
            ("linked_by('#a')", "'#a'", "not a note name", None),
            ("links_to('a://b')", "'a://b'", "not a note name", None),
        ]);
    }

    #[test]
    fn first_error_is_reported() {
        check_errors(&[
            (
                "date_format(fm.date, 'Y') = 1 and links_to('')",
                "'Y'",
                "date format `Y` needs `YYYY`, `MM`, or `DD`",
                None,
            ),
            ("links_to('') order by fm.x", "''", "not a note name", None),
        ]);
    }

    // SQLite limits

    fn repeat(part: &str, count: usize, separator: &str) -> String {
        vec![part; count].join(separator)
    }

    #[test]
    fn largest_queries_run() {
        const EXISTS: &str = "exists(fm.title)";
        let vault = Vault::new();
        let a = vault.note(
            "a.md",
            &[
                ("title", &["x"]),
                ("date", &["2026-12-01"]),
                ("tags", &["x"]),
            ],
        );
        vault.note("b.md", &[]);
        vault.link(a, "a", false);
        let nots = |count| "not ".repeat(count);

        for (query, expected) in [
            (repeat(EXISTS, 500, " and "), "a"),
            (repeat(EXISTS, 500, " or "), "a"),
            (repeat("orphan()", 500, " and "), "a b"),
            (repeat("broken_links()", 500, " or "), ""),
            (repeat("links_to('a')", 250, " and "), "a"),
            (repeat("linked_by('a')", 250, " or "), "a"),
            (repeat("fm.tags has 'x'", 250, " and "), "a"),
            (repeat("fm.tags has 'x*'", 250, " or "), "a"),
            (repeat("fm.title = 'x'", 250, " or "), "a"),
            (
                repeat(
                    "date_format(fm.date, '-YYYY-MM-DD-') like '-2026*'",
                    166,
                    " and ",
                ),
                "a",
            ),
            (format!("fm.title in ({})", repeat("'x'", 499, ",")), "a"),
            (
                format!("fm.tags has any ({})", repeat("'x'", 499, ",")),
                "a",
            ),
            (
                format!("fm.tags has any ({})", repeat("'x*'", 499, ",")),
                "a",
            ),
            (
                format!("fm.tags has all ({})", repeat("'x'", 499, ",")),
                "a",
            ),
            (
                format!("fm.tags has all ({})", repeat("'x*'", 499, ",")),
                "a",
            ),
            // The deepest expressions: every `not` around one chain.
            (
                format!("{}(orphan() or {})", nots(99), repeat(EXISTS, 499, " or ")),
                "",
            ),
            (
                format!(
                    "{}(date_format(fm.date, '-YYYY-MM-DD-') = 'x' or {})",
                    nots(99),
                    repeat(EXISTS, 497, " or ")
                ),
                "b",
            ),
            (
                format!(
                    "{}(fm.tags has any ({}) or {EXISTS})",
                    nots(99),
                    repeat("'x*'", 498, ",")
                ),
                "b",
            ),
            // 100 groups inside each other, on the right and on the left.
            (
                format!(
                    "{}{EXISTS}{} or {}",
                    format!("{EXISTS} and ({EXISTS} or ").repeat(100),
                    ")".repeat(100),
                    repeat(EXISTS, 299, " or ")
                ),
                "a",
            ),
            (
                format!(
                    "{}{EXISTS}{}",
                    "(".repeat(100),
                    format!(" or {EXISTS}) and {EXISTS}").repeat(100)
                ),
                "a",
            ),
            (
                format!(
                    "{}{}{}",
                    format!("{EXISTS} and not (").repeat(50),
                    repeat(EXISTS, 450, " or "),
                    ")".repeat(50)
                ),
                "a",
            ),
        ] {
            assert_eq!(vault.names(&query), expected, "{query:.100}");
        }
    }

    #[test]
    fn longest_sort_runs_and_a_longer_one_is_an_error() {
        let vault = dated_vault();
        let longest = format!("order by {}", repeat("fm.date desc", MAX_SORT_FIELDS, ", "));
        assert_eq!(vault.names(&longest), "f e d c b a none");
        let start = longest.len() + 2;
        assert_eq!(
            vault.select(&format!("{longest}, path desc")),
            Err(error(
                "query sorts by more than 500 fields",
                &(start..start + 4)
            ))
        );
    }

    #[test]
    fn pattern_limit_is_the_sqlite_limit() {
        let vault = Vault::with_values("tags", &[("a", Some(&["x"]))]);
        let longest = "*".repeat(MAX_GLOB_LENGTH);
        let glob_in_sqlite = |pattern: &str| -> rusqlite::Result<bool> {
            vault
                .conn
                .query_row("SELECT 'x' GLOB ?", [pattern], |row| row.get(0))
        };
        assert_eq!(glob_in_sqlite(&longest), Ok(true));
        assert!(glob_in_sqlite(&format!("{longest}*")).is_err());

        // `?` takes three bytes in GLOB.
        let too_long = format!("*{}", "?".repeat(MAX_GLOB_LENGTH / 3 + 1));
        for condition in ["fm.tags has", "path like"] {
            assert_eq!(vault.names(&format!("{condition} '{longest}'")), "a");
            let start = condition.len() + 1;
            let span = start..start + too_long.len() + 2;
            assert_eq!(
                vault.select(&format!("{condition} '{too_long}'")),
                Err(error("pattern is too long", &span))
            );
        }
    }

    // Query plans

    #[test]
    fn lists_and_links_are_searched_once_per_query() {
        let vault = Vault::new();
        for condition in [
            "fm.tags has 'a'",
            "fm.tags has 'a/*'",
            "fm.tags has '*a'",
            "fm.tags has any ('a', 'b')",
            "fm.tags has any ('a/*', 'b/*')",
            "fm.tags has any ('a', 'b/*', '*c')",
            "fm.tags has all ('a', 'b')",
            "fm.tags has all ('a', 'b/*', '*c')",
            "fm.counts has 1",
            "fm.counts has any (1, 2)",
            "fm.dates has all ('2026-12-01', '2026-12-02')",
            "links_to('a')",
            "linked_by('a')",
        ] {
            for query in [
                condition.to_string(),
                format!("not {condition}"),
                format!("{condition} or exists(fm.title)"),
                format!("{condition} and fm.title = 'a' order by fm.date limit 5"),
                format!("not ({condition} and {condition})"),
            ] {
                let plan = vault.plan(&query);
                let searches_list_or_link = plan
                    .iter()
                    .any(|step| step.starts_with("SEARCH l") && !step.contains("USING INDEX file"));
                assert!(searches_list_or_link, "{query}: {plan:#?}");
                for step in &plan {
                    assert!(!step.contains("CORRELATED"), "{query}: {plan:#?}");
                    let scans_other_table = step.starts_with("SCAN") && !step.starts_with("SCAN n");
                    assert!(!scans_other_table, "{query}: {plan:#?}");
                }
            }
        }
    }
}
