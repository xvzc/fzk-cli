//! Prints results to stdout, and errors and status lines to stderr.

use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::ValueEnum;
use rusqlite::{ErrorCode, Rows};

use crate::check::{Finding, Severity};
use crate::error::{Error, Result};
use crate::index::Stats;
use crate::query::QueryError;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Format {
    Json,
    Path,
}

/// Runs `write` on a buffered stdout. A reader that closes the pipe early, such as `head`,
/// is not an error. `write` must report its write errors through [`stdout_error`].
pub fn to_stdout(write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    match write(&mut out).and_then(|()| out.flush().map_err(stdout_error)) {
        Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

pub fn stdout_error(source: io::Error) -> Error {
    Error::Io {
        path: PathBuf::from("stdout"),
        source,
    }
}

/// `rows` holds the path and the stored frontmatter JSON of each note.
pub fn write_notes(out: &mut dyn Write, rows: Rows, format: Format) -> Result<()> {
    match format {
        Format::Json => write_notes_json(out, rows),
        Format::Path => write_note_paths(out, rows),
    }
}

fn write_note_paths(out: &mut dyn Write, mut rows: Rows) -> Result<()> {
    while let Some(row) = rows.next()? {
        let path = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        writeln!(out, "{path}").map_err(stdout_error)?;
    }
    Ok(())
}

/// Writes a JSON array with one note per line.
fn write_notes_json(out: &mut dyn Write, mut rows: Rows) -> Result<()> {
    let mut has_notes = false;
    write!(out, "[").map_err(stdout_error)?;
    while let Some(row) = rows.next()? {
        let path = serde_json::Value::from(row.get::<_, String>(0)?);
        let frontmatter = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
        let separator = if has_notes { ",\n" } else { "\n" };
        write!(out, "{separator}{{\"path\":{path},\"fm\":{frontmatter}}}").map_err(stdout_error)?;
        has_notes = true;
    }
    writeln!(out, "{}", if has_notes { "\n]" } else { "]" }).map_err(stdout_error)
}

/// `rows` holds each tag and its note count.
pub fn write_tags(out: &mut dyn Write, mut rows: Rows) -> Result<()> {
    while let Some(row) = rows.next()? {
        let tag = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        let count: i64 = row.get(1)?;
        writeln!(out, "{tag}\t{count}").map_err(stdout_error)?;
    }
    Ok(())
}

pub fn write_findings(out: &mut dyn Write, findings: &[Finding]) -> Result<()> {
    for finding in findings {
        writeln!(out, "{}", finding_line(finding)).map_err(stdout_error)?;
    }
    Ok(())
}

fn finding_line(finding: &Finding) -> String {
    let line = finding
        .line
        .map_or(String::new(), |line| format!(":{line}"));
    let severity = match finding.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
    };
    format!(
        "{}{line}: {severity}[{}]: {}",
        escape_controls(&finding.path),
        finding.rule,
        escape_controls(&finding.message)
    )
}

pub fn finding_counts(findings: &[Finding]) -> String {
    let errors = findings
        .iter()
        .filter(|finding| finding.severity == Severity::Error)
        .count();
    let warnings = findings.len() - errors;
    format!(
        "{}, {}",
        counted(errors, "error"),
        counted(warnings, "warning")
    )
}

fn counted(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

pub fn index_summary(stats: &Stats, elapsed: Duration) -> String {
    format!(
        "indexed {} changed, {} removed in {:.1}s",
        stats.changed,
        stats.removed,
        elapsed.as_secs_f64()
    )
}

pub fn age_text(age: Duration) -> String {
    let seconds = age.as_secs();
    let (count, unit) = match seconds {
        0..60 => (seconds, "s"),
        60..3_600 => (seconds / 60, "m"),
        3_600..86_400 => (seconds / 3_600, "h"),
        _ => (seconds / 86_400, "d"),
    };
    format!("index updated {count}{unit} ago")
}

pub fn print_status(text: &str) {
    print_to_stderr(&format!("{text}\n"));
}

/// `text` can hold a file name from the vault.
pub fn print_warning(text: &str) {
    print_status(&format!("warning: {}", escape_controls(text)));
}

pub fn print_error(error: &Error) {
    print_to_stderr(&error_report(error));
}

fn print_to_stderr(text: &str) {
    // There is no other place to report that stderr is closed.
    let _ = io::stderr().write_all(text.as_bytes());
}

fn error_report(error: &Error) -> String {
    let message = error.to_string();
    match error {
        // The message can quote several lines of `fzk.toml`, with carets under them.
        Error::Config(_) => {
            let lines: Vec<String> = message.lines().map(escape_line).collect();
            format!("error: {}\n", lines.join("\n"))
        }
        Error::Query { source, error } => {
            let QueryError { span, help, .. } = error;
            let (line, carets) = marked_line(source, span.start, span.end);
            let help = help.as_ref().map_or(String::new(), |help| {
                format!("help: {}\n", escape_controls(help))
            });
            format!(
                "error: {}\n  {line}\n  {carets}\n{help}",
                escape_controls(&message)
            )
        }
        Error::Sql(sql) if is_damage(sql) => format!(
            "error: {}\nhelp: run `fzk index --force` to rebuild the index\n",
            escape_controls(&message)
        ),
        Error::Index(_) | Error::Io { .. } | Error::Sql(_) => {
            format!("error: {}\n", escape_controls(&message))
        }
    }
}

fn is_damage(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// The line of `source` that holds byte `start`, and carets under `start..end` in that
/// line. There is always at least one caret.
fn marked_line(source: &str, start: usize, end: usize) -> (String, String) {
    let line_start = source[..start].rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = source[start..]
        .find('\n')
        .map_or(source.len(), |length| start + length);
    let before = escape_line(&source[line_start..start]);
    let marked = escape_line(&source[start..end.clamp(start, line_end)]);
    let after = escape_line(&source[end.clamp(start, line_end)..line_end]);
    let carets = format!(
        "{}{}",
        " ".repeat(cell_width(&before)),
        "^".repeat(cell_width(&marked).max(1))
    );
    (format!("{before}{marked}{after}"), carets)
}

/// The number of terminal cells, approximated: most characters from U+1100 on, such as
/// Hangul, take two.
fn cell_width(text: &str) -> usize {
    text.chars()
        .map(|c| if c < '\u{1100}' { 1 } else { 2 })
        .sum()
}

/// Like [`escape_controls`], but shows a tab as one space, so that carets stay aligned
/// whatever the tab stops are.
fn escape_line(line: &str) -> String {
    escape_controls(&line.replace('\t', " "))
}

/// Keeps `text` on one line and free of terminal escape sequences.
fn escape_controls(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        // U+2028 and U+2029 separate lines but are not control characters.
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn query_report(source: &str, marked: &str, help: Option<&str>) -> String {
        let start = source.find(marked).unwrap();
        report_at(source, start, start + marked.len(), help)
    }

    fn report_at(source: &str, start: usize, end: usize, help: Option<&str>) -> String {
        error_report(&Error::Query {
            source: source.to_string(),
            error: QueryError {
                message: "bad".to_string(),
                span: start..end,
                help: help.map(str::to_string),
            },
        })
    }

    #[test]
    fn query_error_marks_the_span() {
        assert_eq!(
            query_report("fm.dat > '2026-12-01'", "fm.dat", Some("try fm.date")),
            "error: bad at column 1
  fm.dat > '2026-12-01'
  ^^^^^^
help: try fm.date
"
        );
    }

    #[test]
    fn hangul_takes_two_cells() {
        assert_eq!(
            query_report("fm.제목 = '가나' x", "'가나'", None),
            "error: bad at column 9
  fm.제목 = '가나' x
            ^^^^^^
"
        );
    }

    #[test]
    fn empty_span_at_the_end_has_one_caret() {
        let source = "fm.a =";
        assert_eq!(
            report_at(source, source.len(), source.len(), None),
            "error: bad at column 7\n  fm.a =\n        ^\n"
        );
        assert_eq!(marked_line("", 0, 0), (String::new(), "^".to_string()));
    }

    #[test]
    fn tab_in_a_query_takes_one_cell() {
        assert_eq!(
            marked_line("\tfm.a\t= x", 8, 9),
            (" fm.a = x".to_string(), "        ^".to_string())
        );
    }

    #[test]
    fn only_the_line_with_the_error_is_shown() {
        let source = "fm.a = 1\n  and fm.b = 2\norder by path";
        let start = source.find("fm.b").unwrap();
        assert_eq!(
            marked_line(source, start, start + 4),
            ("  and fm.b = 2".to_string(), "      ^^^^".to_string())
        );
        let first_line = ("fm.a = 1".to_string(), "       ^".to_string());
        assert_eq!(marked_line(source, 7, source.len()), first_line);
    }

    #[test]
    fn control_characters_in_a_query_are_escaped() {
        assert_eq!(
            marked_line("'\u{1b}[31m' x\r\nlimit 1", 8, 9),
            (
                r"'\u{1b}[31m' x\r".to_string(),
                "             ^".to_string()
            )
        );
    }

    #[test]
    fn config_error_keeps_its_lines() {
        let error = Error::Config("fzk.toml: bad\n1 |\ta = \u{1b}[31m\n  |   ^\n".to_string());
        assert_eq!(
            error_report(&error),
            "error: fzk.toml: bad\n1 | a = \\u{1b}[31m\n  |   ^\n"
        );
    }

    #[test]
    fn damaged_index_suggests_a_rebuild() {
        let damage = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT);
        let report = error_report(&Error::Sql(rusqlite::Error::SqliteFailure(damage, None)));
        assert!(
            report.ends_with("\nhelp: run `fzk index --force` to rebuild the index\n"),
            "{report}"
        );
    }

    fn finding(line: Option<u32>, severity: Severity) -> Finding {
        Finding {
            path: "daily/a.md".to_string(),
            line,
            severity,
            rule: "some-rule",
            message: "message".to_string(),
        }
    }

    #[test]
    fn finding_has_a_line_only_when_known() {
        assert_eq!(
            finding_line(&finding(Some(12), Severity::Error)),
            "daily/a.md:12: error[some-rule]: message"
        );
        assert_eq!(
            finding_line(&finding(None, Severity::Warning)),
            "daily/a.md: warning[some-rule]: message"
        );
    }

    #[test]
    fn finding_stays_on_one_line() {
        let finding = Finding {
            path: "a\nb.md".to_string(),
            message: "한글 \u{1b}]0;x\u{7}\r\n\t\u{9b}\u{2028}`\\`".to_string(),
            ..finding(None, Severity::Error)
        };
        assert_eq!(
            finding_line(&finding),
            r"a\nb.md: error[some-rule]: 한글 \u{1b}]0;x\u{7}\r\n\t\u{9b}\u{2028}`\`"
        );
    }

    #[test]
    fn counts_are_singular_and_plural() {
        let error = || finding(None, Severity::Error);
        let warning = || finding(None, Severity::Warning);
        assert_eq!(
            finding_counts(&[error(), warning(), error()]),
            "2 errors, 1 warning"
        );
        assert_eq!(finding_counts(&[error()]), "1 error, 0 warnings");
    }

    #[test]
    fn age_uses_the_largest_whole_unit() {
        for (seconds, expected) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (3_599, "59m"),
            (3_600, "1h"),
            (86_399, "23h"),
            (86_400, "1d"),
            (40 * 86_400, "40d"),
        ] {
            assert_eq!(
                age_text(Duration::from_secs(seconds)),
                format!("index updated {expected} ago")
            );
        }
    }

    #[test]
    fn index_summary_shows_tenths_of_a_second() {
        let stats = Stats {
            changed: 12,
            removed: 1,
            rebuilt: false,
        };
        assert_eq!(
            index_summary(&stats, Duration::from_millis(120)),
            "indexed 12 changed, 1 removed in 0.1s"
        );
    }

    fn written_notes(select: &str, format: Format) -> String {
        let conn = Connection::open_in_memory().unwrap();
        let mut statement = conn.prepare(select).unwrap();
        let mut out = Vec::new();
        write_notes(&mut out, statement.query([]).unwrap(), format).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn json_has_one_note_per_line() {
        let select = r#"VALUES ('a "1".md', '{"date":"2017"}'), ('나.md', '{}')"#;
        assert_eq!(
            written_notes(select, Format::Json),
            r#"[
{"path":"a \"1\".md","fm":{"date":"2017"}},
{"path":"나.md","fm":{}}
]
"#
        );
        assert_eq!(
            written_notes("SELECT '', '' WHERE false", Format::Json),
            "[]\n"
        );
    }

    #[test]
    fn paths_are_unchanged() {
        assert_eq!(
            written_notes("VALUES ('a\tb.md', '{}'), ('나.md', '{}')", Format::Path),
            "a\tb.md\n나.md\n"
        );
        assert_eq!(written_notes("SELECT '', '' WHERE false", Format::Path), "");
    }
}
