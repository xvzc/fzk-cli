//! Frontmatter field types, typed values, and calendar dates.

use std::fmt;

use rusqlite::types::Value;

use crate::text::nfc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scalar {
    String,
    Number,
    Bool,
    Date(Vec<DateFormat>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    One(Scalar),
    List(Scalar),
}

/// A date format from `frontmatter.types`. It always has a year, and a day only with a
/// month.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateFormat(Vec<FormatPiece>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatePart {
    Year,
    Month,
    Day,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatPiece {
    Part(DatePart),
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Text(String),
    Int(i64),
    Real(f64),
}

/// `sql` holds a date in ISO form at the precision written, such as `2026-03`. `json`
/// holds it in the format of the note.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed {
    pub sql: SqlValue,
    pub json: serde_json::Value,
}

impl From<SqlValue> for Value {
    fn from(value: SqlValue) -> Self {
        match value {
            SqlValue::Text(text) => Value::Text(text),
            SqlValue::Int(int) => Value::Integer(int),
            SqlValue::Real(real) => Value::Real(real),
        }
    }
}

impl FieldType {
    /// Parses a type as written in `frontmatter.types`, such as `list(string)`.
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        match arguments_of(s.trim(), "list") {
            Some(item) if arguments_of(item.trim(), "list").is_some() => {
                Err("a list cannot contain a list".to_string())
            }
            Some(item) => Scalar::parse(item.trim()).map(FieldType::List),
            None => Scalar::parse(s.trim()).map(FieldType::One),
        }
    }
}

impl Scalar {
    fn parse(s: &str) -> std::result::Result<Self, String> {
        match s {
            "string" => Ok(Scalar::String),
            "number" => Ok(Scalar::Number),
            "bool" => Ok(Scalar::Bool),
            "date" => Err("`date` needs a format, such as `date(\"YYYY-MM-DD\")`".to_string()),
            _ => match arguments_of(s, "date") {
                Some(formats) => parse_date_formats(formats).map(Scalar::Date),
                None => Err(format!(
                    "unknown type `{s}`; use `string`, `number`, `bool`, `date(\"<format>\", ...)`, or `list(<type>)`"
                )),
            },
        }
    }

    /// Reads a YAML scalar, where `plain` means that it is not quoted. `Err` is the reason.
    /// The caller handles null first.
    pub fn read(&self, text: &str, plain: bool) -> std::result::Result<Typed, String> {
        match self {
            Scalar::String if text.is_empty() => Err("expected text that is not empty".to_string()),
            Scalar::String => {
                let text = nfc(text);
                Ok(Typed {
                    sql: SqlValue::Text(text.clone()),
                    json: text.into(),
                })
            }
            Scalar::Number => read_number(text, plain),
            Scalar::Bool => match text {
                "true" | "false" if plain => Ok(Typed {
                    sql: SqlValue::Int((text == "true").into()),
                    json: (text == "true").into(),
                }),
                _ => Err("expected `true` or `false`".to_string()),
            },
            Scalar::Date(formats) => read_date(formats, text),
        }
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FieldType::One(scalar) => write!(f, "{scalar}"),
            FieldType::List(scalar) => write!(f, "list({scalar})"),
        }
    }
}

impl fmt::Display for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Scalar::String => f.write_str("string"),
            Scalar::Number => f.write_str("number"),
            Scalar::Bool => f.write_str("bool"),
            Scalar::Date(formats) => write!(f, "date({})", join_formats(formats, ", ")),
        }
    }
}

impl fmt::Display for DateFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|piece| match piece {
            FormatPiece::Part(part) => f.write_str(part.token()),
            FormatPiece::Text(text) => f.write_str(text),
        })
    }
}

fn join_formats(formats: &[DateFormat], separator: &str) -> String {
    let quoted: Vec<String> = formats
        .iter()
        .map(|format| format!("\"{format}\""))
        .collect();
    quoted.join(separator)
}

/// The text between the parentheses of `<name>(...)`.
fn arguments_of<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    s.strip_prefix(name)?
        .trim_start()
        .strip_prefix('(')?
        .strip_suffix(')')
}

fn parse_date_formats(arguments: &str) -> std::result::Result<Vec<DateFormat>, String> {
    let mut formats = Vec::new();
    let mut rest = arguments.trim();
    loop {
        let (format, after) = rest
            .strip_prefix('"')
            .and_then(|opened| opened.split_once('"'))
            .ok_or("expected a date format in double quotes, such as `date(\"YYYY-MM-DD\")`")?;
        formats.push(DateFormat::parse(format)?);
        let after = after.trim_start();
        if after.is_empty() {
            return Ok(formats);
        }
        rest = after
            .strip_prefix(',')
            .ok_or("expected `,` between date formats")?
            .trim_start();
    }
}

fn read_number(text: &str, plain: bool) -> std::result::Result<Typed, String> {
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    let is_number = match unsigned.split_once('.') {
        Some((whole, fraction)) => is_digits(whole) && is_digits(fraction),
        None => is_digits(unsigned),
    };
    if !plain || !is_number {
        return Err("expected a number".to_string());
    }
    if let Ok(int) = text.parse::<i64>() {
        return Ok(Typed {
            sql: SqlValue::Int(int),
            json: int.into(),
        });
    }
    match text.parse::<f64>() {
        Ok(real) if real.is_finite() => Ok(Typed {
            sql: SqlValue::Real(real),
            json: real.into(),
        }),
        _ => Err("expected a smaller number".to_string()),
    }
}

fn read_date(formats: &[DateFormat], text: &str) -> std::result::Result<Typed, String> {
    let text = nfc(text);
    let mut has_known_format = false;
    for format in formats {
        if let Some(date) = format.read(&text) {
            has_known_format = true;
            if date.is_real() {
                return Ok(Typed {
                    sql: SqlValue::Text(date.to_string()),
                    json: text.into(),
                });
            }
        }
    }
    Err(if has_known_format {
        "expected a real calendar date".to_string()
    } else {
        format!("expected a date as {}", join_formats(formats, " or "))
    })
}

/// A date at the precision written. A day comes only with a month.
struct PartialDate {
    year: u32,
    month: Option<u32>,
    day: Option<u32>,
}

impl PartialDate {
    fn is_real(&self) -> bool {
        let month = self.month.unwrap_or(1);
        let day = self.day.unwrap_or(1);
        (1..=9999).contains(&self.year)
            && (1..=12).contains(&month)
            && (1..=days_in_month(self.year, month)).contains(&day)
    }
}

impl fmt::Display for PartialDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}", self.year)?;
        [self.month, self.day]
            .iter()
            .flatten()
            .try_for_each(|part| write!(f, "-{part:02}"))
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    let is_leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    match month {
        2 if is_leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl DateFormat {
    fn parse(s: &str) -> std::result::Result<Self, String> {
        let pieces = parse_pieces(&nfc(s))?;
        let has = |part| pieces.contains(&FormatPiece::Part(part));
        if !has(DatePart::Year) {
            return Err(format!("date format `{s}` needs `YYYY`"));
        }
        if has(DatePart::Day) && !has(DatePart::Month) {
            return Err(format!("date format `{s}` has `DD` without `MM`"));
        }
        Ok(DateFormat(pieces))
    }

    /// `None` when `text` does not have this format. The date may still be impossible.
    fn read(&self, text: &str) -> Option<PartialDate> {
        let mut date = PartialDate {
            year: 0,
            month: None,
            day: None,
        };
        let mut rest = text;
        for piece in &self.0 {
            match piece {
                FormatPiece::Text(expected) => rest = rest.strip_prefix(expected.as_str())?,
                FormatPiece::Part(part) => {
                    let (digits, after) = rest.split_at_checked(part.token().len())?;
                    let number = parse_digits(digits)?;
                    match part {
                        DatePart::Year => date.year = number,
                        DatePart::Month => date.month = Some(number),
                        DatePart::Day => date.day = Some(number),
                    }
                    rest = after;
                }
            }
        }
        rest.is_empty().then_some(date)
    }
}

/// Unlike `str::parse`, rejects a sign.
fn parse_digits(s: &str) -> Option<u32> {
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

impl DatePart {
    const ALL: [DatePart; 3] = [DatePart::Year, DatePart::Month, DatePart::Day];

    fn token(self) -> &'static str {
        match self {
            DatePart::Year => "YYYY",
            DatePart::Month => "MM",
            DatePart::Day => "DD",
        }
    }
}

fn parse_pieces(format: &str) -> std::result::Result<Vec<FormatPiece>, String> {
    let mut pieces = Vec::new();
    let mut rest = format;
    while let Some(c) = rest.chars().next() {
        let part = DatePart::ALL
            .into_iter()
            .find(|part| rest.starts_with(part.token()));
        if let Some(part) = part {
            if pieces.contains(&FormatPiece::Part(part)) {
                return Err(format!(
                    "date format `{format}` has `{}` more than once",
                    part.token()
                ));
            }
            pieces.push(FormatPiece::Part(part));
            rest = &rest[part.token().len()..];
        } else {
            match pieces.last_mut() {
                Some(FormatPiece::Text(text)) => text.push(c),
                _ => pieces.push(FormatPiece::Text(c.to_string())),
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(pieces)
}

/// Whether `s` is a real calendar date written as `YYYY-MM-DD`.
pub fn is_full_date(s: &str) -> bool {
    let mut parts = s.split('-');
    let mut next = |width| {
        parts
            .next()
            .filter(|part| part.len() == width)
            .and_then(parse_digits)
    };
    let (Some(year), month @ Some(_), day @ Some(_)) = (next(4), next(2), next(2)) else {
        return false;
    };
    parts.next().is_none() && PartialDate { year, month, day }.is_real()
}

/// Parses the format argument of `date_format`. Unlike a format in `frontmatter.types`, it
/// may have any of the three parts, but it needs at least one.
pub fn parse_output_format(s: &str) -> std::result::Result<Vec<FormatPiece>, String> {
    let pieces = parse_pieces(s)?;
    if pieces
        .iter()
        .any(|piece| matches!(piece, FormatPiece::Part(_)))
    {
        Ok(pieces)
    } else {
        Err(format!("date format `{s}` needs `YYYY`, `MM`, or `DD`"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn scalar(s: &str) -> Scalar {
        match FieldType::parse(s) {
            Ok(FieldType::One(scalar)) => scalar,
            other => panic!("{s:?} gave {other:?}"),
        }
    }

    fn typed(sql: SqlValue, json: serde_json::Value) -> std::result::Result<Typed, String> {
        Ok(Typed { sql, json })
    }

    fn text(s: &str) -> SqlValue {
        SqlValue::Text(s.to_string())
    }

    #[test]
    fn parses_types_and_displays_them_in_canonical_form() {
        for (written, canonical) in [
            ("string", "string"),
            ("number", "number"),
            (" bool ", "bool"),
            ("list(string)", "list(string)"),
            ("list( number )", "list(number)"),
            (r#"date("YYYY-MM-DD")"#, r#"date("YYYY-MM-DD")"#),
            (
                r#"date( "YYYY","DD, MM (YYYY)" )"#,
                r#"date("YYYY", "DD, MM (YYYY)")"#,
            ),
            (
                r#"list(date("YYYY년 MM월"))"#,
                r#"list(date("YYYY년 MM월"))"#,
            ),
        ] {
            let field_type = FieldType::parse(written).unwrap();
            assert_eq!(field_type.to_string(), canonical);
            assert_eq!(FieldType::parse(canonical).unwrap(), field_type);
        }
    }

    #[test]
    fn rejects_invalid_types() {
        for (written, reason) in [
            ("", "unknown type"),
            ("String", "unknown type"),
            ("list", "unknown type"),
            ("list()", "unknown type"),
            ("list(string", "unknown type"),
            ("list(list(string))", "cannot contain a list"),
            ("date", "needs a format"),
            ("date()", "in double quotes"),
            ("date('YYYY')", "in double quotes"),
            (r#"date("YYYY)"#, "in double quotes"),
            (r#"date("YYYY",)"#, "in double quotes"),
            (r#"date("YYYY" "MM")"#, "expected `,`"),
            (r#"date("")"#, "needs `YYYY`"),
            (r#"date("MM-DD")"#, "needs `YYYY`"),
            (r#"date("YYYY-DD")"#, "`DD` without `MM`"),
            (r#"date("YYYY YYYY")"#, "`YYYY` more than once"),
            (r#"date("YYYY-MM-MM")"#, "`MM` more than once"),
        ] {
            let error = FieldType::parse(written).unwrap_err();
            assert!(error.contains(reason), "{written:?} gave {error:?}");
        }
    }

    #[test]
    fn string_accepts_any_text_that_is_not_empty() {
        let string = Scalar::String;
        assert_eq!(
            string.read("1984", true),
            typed(text("1984"), json!("1984"))
        );
        assert_eq!(
            string.read("true", false),
            typed(text("true"), json!("true"))
        );
        assert_eq!(
            string.read("\u{1100}\u{1161}", true),
            typed(text("가"), json!("가"))
        );
        assert!(string.read("", false).is_err());
    }

    #[test]
    fn number_accepts_plain_integers_and_decimals() {
        let number = Scalar::Number;
        for (written, expected) in [("42", 42), ("-7", -7), ("+7", 7), ("007", 7)] {
            assert_eq!(
                number.read(written, true),
                typed(SqlValue::Int(expected), json!(expected))
            );
        }
        for (written, expected) in [
            ("1.5", 1.5),
            ("-0.25", -0.25),
            ("9223372036854775808", 9223372036854775808.0),
        ] {
            assert_eq!(
                number.read(written, true),
                typed(SqlValue::Real(expected), json!(expected))
            );
        }
        for written in [
            "", "-", "1.", ".5", "1e3", "0x10", "1_000", "+-1", "1.2.3", "inf", ".nan", " 1", "１",
        ] {
            assert!(number.read(written, true).is_err(), "{written:?}");
        }
        assert!(number.read("42", false).is_err());
        assert!(number.read(&"9".repeat(400), true).is_err());
    }

    #[test]
    fn bool_accepts_only_plain_true_and_false() {
        let boolean = Scalar::Bool;
        assert_eq!(
            boolean.read("true", true),
            typed(SqlValue::Int(1), json!(true))
        );
        assert_eq!(
            boolean.read("false", true),
            typed(SqlValue::Int(0), json!(false))
        );
        for (written, plain) in [("true", false), ("True", true), ("yes", true), ("1", true)] {
            assert!(boolean.read(written, plain).is_err(), "{written:?}");
        }
    }

    #[test]
    fn date_keeps_the_precision_written() {
        let date = scalar(r#"date("YYYY", "YYYY-MM", "YYYY-MM-DD")"#);
        for written in ["2017", "2026-03", "2026-03-14", "0001-01-01", "9999-12-31"] {
            for plain in [true, false] {
                assert_eq!(
                    date.read(written, plain),
                    typed(text(written), json!(written))
                );
            }
        }
    }

    #[test]
    fn date_is_stored_as_iso_and_printed_as_written() {
        for (field_type, written, iso) in [
            (r#"date("DD/MM/YYYY")"#, "14/03/2026", "2026-03-14"),
            (r#"date("YYYYMMDD")"#, "20260314", "2026-03-14"),
            (r#"date("MM.YYYY")"#, "03.2026", "2026-03"),
            (r#"date("YYYY년 MM월")"#, "2026년 03월", "2026-03"),
        ] {
            assert_eq!(
                scalar(field_type).read(written, true),
                typed(text(iso), json!(written))
            );
        }
    }

    #[test]
    fn date_matches_an_nfc_value_with_an_nfd_format() {
        // "YYYY년 MM월" in NFD.
        let format = "YYYY\u{1102}\u{1167}\u{11ab} MM\u{110b}\u{116f}\u{11af}";
        let date = scalar(&format!("date(\"{format}\")"));
        assert_eq!(
            date.read("2026년 03월", true),
            typed(text("2026-03"), json!("2026년 03월"))
        );
    }

    #[test]
    fn date_matches_an_nfd_value_with_an_nfc_format() {
        // "2026년 03월" in NFD.
        let value = "2026\u{1102}\u{1167}\u{11ab} 03\u{110b}\u{116f}\u{11af}";
        assert_eq!(
            scalar(r#"date("YYYY년 MM월")"#).read(value, true),
            typed(text("2026-03"), json!("2026년 03월"))
        );
    }

    #[test]
    fn first_format_that_gives_a_real_date_wins() {
        let date = scalar(r#"date("DD-MM-YYYY", "MM-DD-YYYY")"#);
        assert_eq!(
            date.read("02-03-2026", true).unwrap().sql,
            text("2026-03-02")
        );
        assert_eq!(
            date.read("03-14-2026", true).unwrap().sql,
            text("2026-03-14")
        );
    }

    #[test]
    fn date_rejects_other_formats_and_impossible_dates() {
        let date = scalar(r#"date("YYYY", "YYYY-MM-DD")"#);
        for written in [
            "",
            "26",
            "02026",
            "2026-03",
            "2026-3-14",
            "2026-03-14T00:00",
            " 2026",
            "+202",
            "２０２６",
            "가나",
        ] {
            assert_eq!(
                date.read(written, true).unwrap_err(),
                r#"expected a date as "YYYY" or "YYYY-MM-DD""#,
                "{written:?}"
            );
        }
        for written in [
            "0000",
            "2026-02-30",
            "2026-13-01",
            "2026-00-01",
            "2026-01-00",
        ] {
            assert_eq!(
                date.read(written, true).unwrap_err(),
                "expected a real calendar date",
                "{written:?}"
            );
        }
    }

    #[test]
    fn full_date_needs_a_real_day() {
        for s in [
            "2026-03-14",
            "0001-01-01",
            "9999-12-31",
            "2024-02-29",
            "2000-02-29",
            "2026-04-30",
        ] {
            assert!(is_full_date(s), "{s:?}");
        }
        for s in [
            "",
            "2026",
            "2026-03",
            "2026-3-14",
            "20260314",
            "2026/03/14",
            "2026-03-14-",
            "2026-03-14 ",
            "+026-03-14",
            "0000-01-01",
            "2026-00-01",
            "2026-13-01",
            "2026-01-00",
            "2026-01-32",
            "2026-02-30",
            "2026-02-29",
            "1900-02-29",
            "2026-04-31",
        ] {
            assert!(!is_full_date(s), "{s:?}");
        }
    }

    #[test]
    fn output_format_splits_parts_and_text() {
        use DatePart::{Day, Month, Year};
        use FormatPiece::Part;
        let literal = |s: &str| FormatPiece::Text(s.to_string());

        for (format, expected) in [
            ("YYYY", vec![Part(Year)]),
            ("YYYY-MM", vec![Part(Year), literal("-"), Part(Month)]),
            ("DDMM", vec![Part(Day), Part(Month)]),
            ("MM월", vec![Part(Month), literal("월")]),
            (
                "'D'; YYYYY",
                vec![literal("'D'; "), Part(Year), literal("Y")],
            ),
        ] {
            assert_eq!(parse_output_format(format), Ok(expected), "{format:?}");
        }
    }

    #[test]
    fn output_format_needs_each_part_at_most_once() {
        for (format, reason) in [
            ("", "needs `YYYY`, `MM`, or `DD`"),
            ("yyyy-mm", "needs `YYYY`, `MM`, or `DD`"),
            ("MM-MM", "`MM` more than once"),
            ("YYYYYYYY", "`YYYY` more than once"),
        ] {
            let error = parse_output_format(format).unwrap_err();
            assert!(error.contains(reason), "{format:?} gave {error:?}");
        }
    }

    #[test]
    fn sql_value_converts_to_the_same_sqlite_type() {
        assert_eq!(Value::from(text("a")), Value::Text("a".to_string()));
        assert_eq!(Value::from(SqlValue::Int(1)), Value::Integer(1));
        assert_eq!(Value::from(SqlValue::Real(1.5)), Value::Real(1.5));
    }
}
