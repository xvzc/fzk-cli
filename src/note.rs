//! Parses one file into the values that the index stores.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use saphyr_parser::{Event, Parser, ScalarStyle, StrInput};

use crate::field::{FieldType, Scalar, SqlValue};
use crate::links::{self, Link};
use crate::text::nfc;
use crate::vault::Kind;

/// The line after the opening `---`.
const YAML_FIRST_LINE: u32 = 2;

/// An excluded file has only `None` in `columns`, no items, and no problems, but it does
/// have links.
#[derive(Debug)]
pub struct ParsedFile {
    /// A JSON object with only the valid indexed fields, `{}` when there are none. `None`
    /// for an excluded file.
    pub fm_json: Option<String>,
    /// By field index, always one per configured field. A list stores its length.
    pub columns: Vec<Option<SqlValue>>,
    /// List items as (field index, value), without duplicates.
    pub items: Vec<(usize, SqlValue)>,
    pub links: Vec<Link>,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Line in the file, from 1.
    pub line: u32,
    /// `None` when the frontmatter as a whole is invalid.
    pub field: Option<String>,
    pub message: String,
}

/// Frontmatter keys are normalized to NFC before they are looked up in `fields`.
pub fn parse(
    path: &str,
    kind: Kind,
    bytes: &[u8],
    fields: &BTreeMap<String, FieldType>,
) -> ParsedFile {
    let (text, encoding_problem) = decode(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parts = split(text);
    let links = links::extract(path, parts.body, parts.body_first_line);

    if kind != Kind::Note {
        return ParsedFile {
            fm_json: None,
            columns: vec![None; fields.len()],
            items: Vec::new(),
            links,
            problems: Vec::new(),
        };
    }
    let frontmatter = match (encoding_problem, parts.yaml) {
        (Some(problem), _) => Err(problem),
        (None, Some(yaml)) => Frontmatter::read(yaml, fields),
        (None, None) => Ok(Frontmatter::empty(fields)),
    };
    let frontmatter = frontmatter.unwrap_or_else(|problem| Frontmatter {
        problems: vec![problem],
        ..Frontmatter::empty(fields)
    });
    ParsedFile {
        fm_json: Some(serde_json::json!(frontmatter.json).to_string()),
        columns: frontmatter.columns,
        items: frontmatter.items,
        links,
        problems: frontmatter.problems,
    }
}

/// The text with LF line endings, and the problem if `bytes` is not UTF-8.
fn decode(bytes: &[u8]) -> (Cow<'_, str>, Option<Problem>) {
    let text = with_lf(String::from_utf8_lossy(bytes));
    let problem = std::str::from_utf8(bytes).err().map(|error| {
        let valid = with_lf(String::from_utf8_lossy(&bytes[..error.valid_up_to()]));
        let line = 1 + valid.matches('\n').count() as u32;
        Problem::of_file(line, "the file is not valid UTF-8".to_string())
    });
    (text, problem)
}

/// YAML and Markdown also end a line at a lone CR. Using LF for all of them gives every step
/// the same line numbers, and avoids code in `pulldown-cmark` that takes quadratic time for
/// code fences after a lone CR.
fn with_lf(text: Cow<'_, str>) -> Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text
    }
}

struct Parts<'a> {
    /// The lines between the two `---` lines. `None` without frontmatter.
    yaml: Option<&'a str>,
    body: &'a str,
    body_first_line: u32,
}

fn split(text: &str) -> Parts<'_> {
    let is_fence = |line: &str| matches!(line, "---" | "---\n");
    let mut lines = text.split_inclusive('\n');
    if let Some(opening) = lines.next().filter(|line| is_fence(line)) {
        let yaml_start = opening.len();
        let mut line_start = yaml_start;
        for (line_number, line) in (YAML_FIRST_LINE..).zip(lines) {
            let line_end = line_start + line.len();
            if is_fence(line) {
                return Parts {
                    yaml: Some(&text[yaml_start..line_start]),
                    body: &text[line_end..],
                    body_first_line: line_number + 1,
                };
            }
            line_start = line_end;
        }
    }
    Parts {
        yaml: None,
        body: text,
        body_first_line: 1,
    }
}

impl Problem {
    fn of_file(line: u32, message: String) -> Self {
        Problem {
            line,
            field: None,
            message,
        }
    }
}

/// The indexed fields, in the form that [`ParsedFile`] describes.
struct Frontmatter {
    json: BTreeMap<String, serde_json::Value>,
    columns: Vec<Option<SqlValue>>,
    items: Vec<(usize, SqlValue)>,
    problems: Vec<Problem>,
}

/// Why a value does not have the type of its field.
struct Mismatch {
    line: u32,
    reason: String,
}

impl Frontmatter {
    fn empty(fields: &BTreeMap<String, FieldType>) -> Self {
        Frontmatter {
            json: BTreeMap::new(),
            columns: vec![None; fields.len()],
            items: Vec::new(),
            problems: Vec::new(),
        }
    }

    /// `Err` means that the frontmatter as a whole is invalid.
    fn read(yaml: &str, fields: &BTreeMap<String, FieldType>) -> Result<Self, Problem> {
        let mut frontmatter = Frontmatter::empty(fields);
        let mut events = YamlEvents(Parser::new_from_str(yaml));
        events.next()?; // StreamStart
        if let (Event::StreamEnd, _) = events.next()? {
            return Ok(frontmatter);
        }
        let (root, line) = events.next()?;
        if !matches!(root, Event::MappingStart(..)) {
            let message = format!(
                "frontmatter must be a mapping of keys to values, not {}",
                describe(&root)
            );
            return Err(Problem::of_file(line, message));
        }
        frontmatter.read_entries(&mut events, fields)?;
        events.next()?; // DocumentEnd
        match events.next()? {
            (Event::StreamEnd, _) => Ok(frontmatter),
            (_, line) => Err(Problem::of_file(
                line,
                "frontmatter must be a single YAML document".to_string(),
            )),
        }
    }

    fn read_entries(
        &mut self,
        events: &mut YamlEvents,
        fields: &BTreeMap<String, FieldType>,
    ) -> Result<(), Problem> {
        let mut seen_keys = HashSet::new();
        loop {
            let (key, key_line) = events.next()?;
            let name = match key {
                Event::MappingEnd => return Ok(()),
                Event::Scalar(text, ..) => nfc(&text),
                complex_key => {
                    events.skip_rest_of(&complex_key)?;
                    let (value, _) = events.next()?;
                    events.skip_rest_of(&value)?;
                    continue;
                }
            };
            if seen_keys.contains(&name) {
                let message = format!("the key `{name}` appears more than once");
                return Err(Problem::of_file(key_line, message));
            }
            let (value, value_line) = events.next()?;
            match fields.get(&name) {
                Some(field_type) => {
                    let index = fields.range::<String, _>(..&name).count();
                    self.read_field(events, index, &name, field_type, value, value_line)?;
                }
                None => events.skip_rest_of(&value)?,
            }
            seen_keys.insert(name);
        }
    }

    fn read_field(
        &mut self,
        events: &mut YamlEvents,
        index: usize,
        name: &str,
        field_type: &FieldType,
        value: Event,
        line: u32,
    ) -> Result<(), Problem> {
        let outcome = match (field_type, value) {
            (_, Event::Scalar(text, style, ..)) if is_null(&text, style) => return Ok(()),
            (FieldType::One(scalar), Event::Scalar(text, style, ..)) => scalar
                .read(&text, style == ScalarStyle::Plain)
                .map(|typed| (typed.sql, typed.json))
                .map_err(|reason| Mismatch { line, reason }),
            (FieldType::List(scalar), Event::SequenceStart(..)) => {
                events.read_list(scalar)?.map(|list| {
                    self.items
                        .extend(list.unique_items.into_iter().map(|item| (index, item)));
                    (SqlValue::Int(list.json.len() as i64), list.json.into())
                })
            }
            (field_type, other) => {
                events.skip_rest_of(&other)?;
                let expected = match field_type {
                    FieldType::One(_) => "a single value",
                    FieldType::List(_) => "a list",
                };
                let reason = format!("expected {expected}, not {}", describe(&other));
                Err(Mismatch { line, reason })
            }
        };
        match outcome {
            Ok((sql, json)) => {
                self.columns[index] = Some(sql);
                self.json.insert(name.to_string(), json);
            }
            Err(Mismatch { line, reason }) => self.problems.push(Problem {
                line,
                field: Some(name.to_string()),
                message: reason,
            }),
        }
        Ok(())
    }
}

#[derive(Default)]
struct List {
    json: Vec<serde_json::Value>,
    unique_items: Vec<SqlValue>,
}

struct YamlEvents<'a>(Parser<'a, StrInput<'a>>);

impl<'a> YamlEvents<'a> {
    /// The next event and the line in the file where it starts.
    fn next(&mut self) -> Result<(Event<'a>, u32), Problem> {
        let line_in_file = |yaml_line: usize| yaml_line as u32 + YAML_FIRST_LINE - 1;
        match self.0.next_event() {
            Some(Ok((event, span))) => Ok((event, line_in_file(span.start.line()))),
            Some(Err(error)) => Err(Problem::of_file(
                line_in_file(error.marker().line()),
                format!("invalid YAML: {}", error.info()),
            )),
            None => Ok((Event::StreamEnd, YAML_FIRST_LINE)),
        }
    }

    /// Skips the content of a node after its first event. A loop instead of recursion keeps
    /// deep nesting from overflowing the stack.
    fn skip_rest_of(&mut self, first: &Event) -> Result<(), Problem> {
        let depth_change = |event: &Event| match event {
            Event::SequenceStart(..) | Event::MappingStart(..) => 1,
            Event::SequenceEnd | Event::MappingEnd => -1,
            _ => 0,
        };
        let mut depth: i64 = depth_change(first);
        while depth > 0 {
            depth += depth_change(&self.next()?.0);
        }
        Ok(())
    }

    /// Reads up to the end of the list. The inner `Err` is the first item of a wrong type.
    fn read_list(&mut self, item_type: &Scalar) -> Result<Result<List, Mismatch>, Problem> {
        let mut list = List::default();
        let mut first_mismatch = None;
        let mut seen_items = HashSet::new();
        loop {
            let (item, line) = self.next()?;
            let typed = match &item {
                Event::SequenceEnd => return Ok(first_mismatch.map_or(Ok(list), Err)),
                Event::Scalar(text, style, ..) if !is_null(text, *style) => {
                    item_type.read(text, *style == ScalarStyle::Plain)
                }
                other => {
                    self.skip_rest_of(other)?;
                    Err(format!("expected a single value, not {}", describe(other)))
                }
            };
            match typed {
                Ok(typed) => {
                    // `SqlValue` holds an `f64`, so it cannot be hashed itself.
                    if seen_items.insert(format!("{:?}", typed.sql)) {
                        list.unique_items.push(typed.sql);
                    }
                    list.json.push(typed.json);
                }
                Err(reason) => {
                    first_mismatch.get_or_insert_with(|| Mismatch {
                        line,
                        reason: format!("in a list item: {reason}"),
                    });
                }
            }
        }
    }
}

fn is_null(text: &str, style: ScalarStyle) -> bool {
    style == ScalarStyle::Plain && matches!(text, "" | "~" | "null")
}

fn describe(event: &Event) -> &'static str {
    match event {
        Event::Scalar(text, style, ..) if is_null(text, *style) => "an empty value",
        Event::SequenceStart(..) => "a list",
        Event::MappingStart(..) => "a mapping",
        Event::Alias(_) => "an alias",
        _ => "a single value",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NFD_GA: &str = "\u{1100}\u{1161}";

    fn fields() -> BTreeMap<String, FieldType> {
        [
            ("count", "number"),
            ("date", r#"date("YYYY", "DD/MM/YYYY")"#),
            ("dates", r#"list(date("YYYY", "YYYY-MM-DD", "DD/MM/YYYY"))"#),
            ("done", "bool"),
            ("numbers", "list(number)"),
            ("tags", "list(string)"),
            ("title", "string"),
            ("가", "string"),
        ]
        .map(|(name, field_type)| (name.to_string(), FieldType::parse(field_type).unwrap()))
        .into()
    }

    fn parse_note(content: impl AsRef<[u8]>) -> ParsedFile {
        let parsed = parse("dir/a.md", Kind::Note, content.as_ref(), &fields());
        assert_eq!(parsed.columns.len(), fields().len());
        parsed
    }

    fn parse_yaml(yaml: &str) -> ParsedFile {
        parse_note(format!("---\n{yaml}\n---\n"))
    }

    fn column(parsed: &ParsedFile, name: &str) -> Option<SqlValue> {
        let index = fields().keys().position(|key| key == name).unwrap();
        parsed.columns[index].clone()
    }

    fn items(parsed: &ParsedFile, name: &str) -> Vec<SqlValue> {
        let index = fields().keys().position(|key| key == name).unwrap();
        let of_field = parsed.items.iter().filter(|(field, _)| *field == index);
        of_field.map(|(_, value)| value.clone()).collect()
    }

    fn text(s: &str) -> SqlValue {
        SqlValue::Text(s.to_string())
    }

    fn fm(parsed: &ParsedFile) -> &str {
        parsed.fm_json.as_deref().unwrap()
    }

    fn links(parsed: &ParsedFile) -> Vec<(u32, &str)> {
        let links = parsed.links.iter();
        links
            .map(|link| (link.line, link.target.as_str()))
            .collect()
    }

    #[track_caller]
    fn assert_no_fields(parsed: &ParsedFile) {
        assert_eq!(fm(parsed), "{}");
        assert!(parsed.columns.iter().all(Option::is_none));
        assert!(parsed.items.is_empty());
    }

    /// Checks that the frontmatter as a whole is invalid.
    #[track_caller]
    fn assert_invalid(parsed: &ParsedFile, line: u32, message: &str) {
        assert_no_fields(parsed);
        let [problem] = parsed.problems.as_slice() else {
            panic!("expected one problem, got {:?}", parsed.problems);
        };
        assert_eq!((problem.line, &problem.field), (line, &None), "{problem:?}");
        assert!(problem.message.contains(message), "{problem:?}");
    }

    /// Checks that `yaml` has one field, of the wrong type.
    #[track_caller]
    fn assert_mismatch(yaml: &str, line: u32, field: &str, message: &str) {
        let parsed = parse_yaml(yaml);
        assert_no_fields(&parsed);
        let expected = Problem {
            line,
            field: Some(field.to_string()),
            message: message.to_string(),
        };
        assert_eq!(parsed.problems, [expected], "{yaml:?}");
    }

    #[test]
    fn reads_every_type() {
        let parsed = parse_yaml(
            "title: A\ndate: 14/03/2026\ntags: [b, a]\ncount: 1.5\ndone: true\nother: x\nnumbers:\n- 1\n- -2",
        );
        assert_eq!(parsed.problems, []);
        assert_eq!(column(&parsed, "title"), Some(text("A")));
        assert_eq!(column(&parsed, "date"), Some(text("2026-03-14")));
        assert_eq!(column(&parsed, "tags"), Some(SqlValue::Int(2)));
        assert_eq!(column(&parsed, "count"), Some(SqlValue::Real(1.5)));
        assert_eq!(column(&parsed, "done"), Some(SqlValue::Int(1)));
        assert_eq!(column(&parsed, "dates"), None);
        assert_eq!(items(&parsed, "tags"), [text("b"), text("a")]);
        assert_eq!(
            items(&parsed, "numbers"),
            [SqlValue::Int(1), SqlValue::Int(-2)]
        );
        assert_eq!(
            fm(&parsed),
            r#"{"count":1.5,"date":"14/03/2026","done":true,"numbers":[1,-2],"tags":["b","a"],"title":"A"}"#
        );
    }

    #[test]
    fn list_items_are_unique_by_stored_value() {
        let parsed = parse_yaml("dates: ['2026-03-14', 2017, 14/03/2026, 2017]");
        assert_eq!(parsed.problems, []);
        assert_eq!(column(&parsed, "dates"), Some(SqlValue::Int(4)));
        assert_eq!(items(&parsed, "dates"), [text("2026-03-14"), text("2017")]);
        assert_eq!(
            fm(&parsed),
            r#"{"dates":["2026-03-14","2017","14/03/2026","2017"]}"#
        );
    }

    #[test]
    fn empty_list_is_present() {
        let parsed = parse_yaml("tags: []");
        assert_eq!(parsed.problems, []);
        assert_eq!(column(&parsed, "tags"), Some(SqlValue::Int(0)));
        assert_eq!(fm(&parsed), r#"{"tags":[]}"#);
    }

    #[test]
    fn scalar_style_decides_the_type() {
        for (yaml, expected) in [
            ("title: 1984", "1984"),
            ("title: true", "true"),
            ("title: 'null'", "null"),
            ("title: \"~\"", "~"),
            ("title: \"a: \\u00e9 # b\"", "a: é # b"),
            ("title: 'it''s'", "it's"),
            ("title: a # comment", "a"),
            ("title: a\n  b", "a b"),
            ("title: |-\n  a\n  b", "a\nb"),
            ("title: >-\n  null", "null"),
            ("title: &anchor a", "a"),
        ] {
            let parsed = parse_yaml(yaml);
            assert_eq!(parsed.problems, [], "{yaml:?}");
            assert_eq!(column(&parsed, "title"), Some(text(expected)), "{yaml:?}");
        }
        assert_mismatch("count: '1'", 2, "count", "expected a number");
        assert_mismatch("done: \"true\"", 2, "done", "expected `true` or `false`");
        for yaml in ["date: 2017", "date: '2017'"] {
            assert_eq!(column(&parse_yaml(yaml), "date"), Some(text("2017")));
        }
    }

    #[test]
    fn null_counts_as_missing() {
        for value in ["", " null", " ~", " # comment", " &anchor"] {
            let parsed = parse_yaml(&format!("title:{value}\ntags:{value}\ncount:{value}"));
            assert_eq!(parsed.problems, [], "{value:?}");
            assert_no_fields(&parsed);
        }
    }

    #[test]
    fn wrong_types_are_reported_at_the_value() {
        for (yaml, line, field, message) in [
            ("title: ''", 2, "title", "expected text that is not empty"),
            (
                "title: [a]",
                2,
                "title",
                "expected a single value, not a list",
            ),
            (
                "title:\n  a: b",
                3,
                "title",
                "expected a single value, not a mapping",
            ),
            (
                "x: &x a\ntitle: *x",
                3,
                "title",
                "expected a single value, not an alias",
            ),
            ("tags: a", 2, "tags", "expected a list, not a single value"),
            ("tags: {a: b}", 2, "tags", "expected a list, not a mapping"),
            (
                "date: 2026-03",
                2,
                "date",
                r#"expected a date as "YYYY" or "DD/MM/YYYY""#,
            ),
            (
                "date: 30/02/2026",
                2,
                "date",
                "expected a real calendar date",
            ),
            (
                "tags:\n  - a\n  - null",
                4,
                "tags",
                "in a list item: expected a single value, not an empty value",
            ),
            (
                "tags:\n  - a\n  -\n  - b",
                4,
                "tags",
                "in a list item: expected a single value, not an empty value",
            ),
            (
                "tags: [a, [b, [c]], d]",
                2,
                "tags",
                "in a list item: expected a single value, not a list",
            ),
            (
                "tags: [a, b: c]",
                2,
                "tags",
                "in a list item: expected a single value, not a mapping",
            ),
            (
                "tags: [&x a, *x]",
                2,
                "tags",
                "in a list item: expected a single value, not an alias",
            ),
        ] {
            assert_mismatch(yaml, line, field, message);
        }
    }

    #[test]
    fn a_list_reports_only_its_first_wrong_item() {
        assert_mismatch(
            "numbers:\n  - 1\n  - a\n  - b",
            4,
            "numbers",
            "in a list item: expected a number",
        );
    }

    #[test]
    fn a_wrong_type_does_not_affect_other_fields() {
        let parsed = parse_yaml("count: {a: [b]}\ntitle: A\ntags: [a, {b: c}]\ndone: true");
        assert_eq!(fm(&parsed), r#"{"done":true,"title":"A"}"#);
        assert!(parsed.items.is_empty());
        let lines: Vec<u32> = parsed.problems.iter().map(|problem| problem.line).collect();
        assert_eq!(lines, [2, 4]);
    }

    #[test]
    fn only_top_level_keys_are_read() {
        let parsed = parse_yaml(
            "other:\n  title: nested\n  tags: [a]\n? [title, b]\n: title\n'title': A\nlist:\n- title: b",
        );
        assert_eq!(parsed.problems, []);
        assert_eq!(fm(&parsed), r#"{"title":"A"}"#);
        assert!(parsed.items.is_empty());
    }

    #[test]
    fn keys_and_values_are_normalized_to_nfc() {
        for (key, value) in [("가", NFD_GA), (NFD_GA, "가"), (NFD_GA, NFD_GA)] {
            let parsed = parse_yaml(&format!("{key}: {value}\ntags: [{value}, 가]"));
            assert_eq!(parsed.problems, []);
            assert_eq!(column(&parsed, "가"), Some(text("가")));
            assert_eq!(items(&parsed, "tags"), [text("가")]);
            assert_eq!(fm(&parsed), r#"{"tags":["가","가"],"가":"가"}"#);
        }
        let parsed = parse_yaml(&format!("가: a\n{NFD_GA}: b"));
        assert_invalid(&parsed, 3, "the key `가` appears more than once");
    }

    #[test]
    fn frontmatter_may_be_empty_or_absent() {
        for content in [
            "",
            "---",
            "---\n---",
            "---\n---\n",
            "---\n\n# comment\n---\n",
            "text\n---\ntitle: A\n---\n",
            "\n---\ntitle: A\n---\n",
            " ---\ntitle: A\n---\n",
            "----\ntitle: A\n---\n",
            "--- \ntitle: A\n---\n",
        ] {
            let parsed = parse_note(content);
            assert_eq!(parsed.problems, [], "{content:?}");
            assert_no_fields(&parsed);
        }
    }

    #[test]
    fn frontmatter_without_a_closing_line_is_body() {
        let parsed = parse_note("---\ntitle: [\n--- \n----\n[[x]]\n");
        assert_eq!(parsed.problems, []);
        assert_no_fields(&parsed);
        assert_eq!(links(&parsed), [(5, "x")]);
    }

    #[test]
    fn bom_and_line_endings_do_not_change_the_result() {
        let content = "---\ntitle: |\n  a\n  b\ncount: x\n---\n[[y]]\n\n[[z]]";
        for content in [
            content.to_string(),
            content.replace('\n', "\r\n"),
            content.replace('\n', "\r"),
            content.replace("---\n", "---\r\n"),
        ] {
            for bom in ["", "\u{feff}"] {
                let parsed = parse_note(format!("{bom}{content}"));
                assert_eq!(column(&parsed, "title"), Some(text("a\nb\n")));
                assert_eq!(parsed.problems.len(), 1);
                assert_eq!(parsed.problems[0].line, 5);
                assert_eq!(links(&parsed), [(7, "y"), (9, "z")]);
            }
        }
    }

    #[test]
    fn closing_line_may_end_the_file() {
        let parsed = parse_note("---\ntitle: A\n---");
        assert_eq!(column(&parsed, "title"), Some(text("A")));
        assert_eq!(parsed.links, []);
    }

    #[test]
    fn links_in_frontmatter_are_ignored() {
        let parsed = parse_note("---\ntitle: '[[a]]'\n---\n[[b]] [t](c.md)");
        assert_eq!(links(&parsed), [(4, "b"), (4, "dir/c.md")]);
    }

    #[test]
    fn invalid_frontmatter_keeps_the_links() {
        for (yaml, line, message) in [
            // The parser gives valid events before each of these errors.
            ("title: A\ntags: [a, b", 4, "invalid YAML"),
            ("title: A\ncount: x\na: b: c", 4, "invalid YAML"),
            ("title: A\nx: *unknown", 3, "invalid YAML"),
            ("title: A\nx: 'open", 3, "invalid YAML"),
            // A tab continues the value above, so the error is at the start of that value.
            ("title: A\n\tx: y", 2, "invalid YAML"),
            ("title: A\nx: @y", 3, "invalid YAML"),
            ("title: A\nx: \"\0\"", 3, "invalid YAML"),
            (
                "title: A\nx: 1\nx: 2",
                4,
                "the key `x` appears more than once",
            ),
            ("title: A\n'title':", 3, "`title` appears more than once"),
            (
                "- title: A",
                2,
                "must be a mapping of keys to values, not a list",
            ),
            ("text", 2, "must be a mapping of keys to values"),
            (
                "title: A\n--- \ncount: 1",
                3,
                "must be a single YAML document",
            ),
        ] {
            let parsed = parse_note(format!("---\n{yaml}\n---\n\n[[z]]"));
            assert_invalid(&parsed, line, message);
            let link_line = yaml.lines().count() as u32 + 4;
            assert_eq!(links(&parsed), [(link_line, "z")], "{yaml:?}");
        }
    }

    #[test]
    fn duplicate_nested_keys_are_allowed() {
        assert_eq!(parse_yaml("x: {a: 1, a: 2}").problems, []);
    }

    #[test]
    fn invalid_utf8_keeps_the_links() {
        let parsed = parse_note(b"---\r\ntitle: \xff\r\n---\r\n[[y]]");
        assert_invalid(&parsed, 2, "not valid UTF-8");
        assert_eq!(links(&parsed), [(4, "y")]);

        let parsed = parse_note(b"---\ntitle: A\n---\n[[y]]\n\xe3\n[[z\xff]]");
        assert_invalid(&parsed, 5, "not valid UTF-8");
        assert_eq!(links(&parsed), [(4, "y"), (6, "z\u{fffd}")]);
    }

    #[test]
    fn excluded_file_has_only_links() {
        for content in [
            &b"---\ntitle: A\ntags: [a]\n---\n[[x]]"[..],
            b"---\ntitle: [\xff\n\n---\n[[x]]",
        ] {
            let parsed = parse("a.md", Kind::Excluded, content, &fields());
            assert_eq!(parsed.fm_json, None);
            assert_eq!(parsed.columns, vec![None; fields().len()]);
            assert!(parsed.items.is_empty());
            assert_eq!(parsed.problems, []);
            assert_eq!(links(&parsed), [(5, "x")]);
        }
    }

    #[test]
    fn hostile_input_is_fast() {
        let many = 50_000;
        for yaml in [
            "- ".repeat(many),
            "title: ".to_string() + &"[".repeat(many),
            "x: ".to_string() + &"{a: ".repeat(many),
            "x:\n".to_string() + &"- ".repeat(many) + "a",
            (0..1_000).map(|depth| " ".repeat(depth) + "x:\n").collect(),
            format!("x: &x [a]\ntags: [{}]", "*x, ".repeat(many)),
            format!("tags: [{}]", "a: b, ".repeat(many)),
            format!("title: {}", "가".repeat(many * 10)),
            format!("title: \"{}", "\n".repeat(many)),
            (0..many).map(|key| format!("k{key}: 1\n")).collect(),
        ] {
            parse_yaml(&yaml);
        }
        // Aliases are never expanded.
        let mut nested_aliases = "x0: &x0 [a, a]\n".to_string();
        for level in 1..100 {
            let below = level - 1;
            nested_aliases += &format!("x{level}: &x{level} [*x{below}, *x{below}]\n");
        }
        assert_eq!(parse_yaml(&nested_aliases).problems, []);
        // `pulldown-cmark` is slow for this body unless each lone CR becomes LF.
        parse_note("```a\r".repeat(many) + &"b".repeat(many));
    }
}
