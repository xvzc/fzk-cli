//! Evaluates the vault rules against the index.

use std::collections::{BTreeMap, HashMap};

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::config::{Config, Settings, TagRule};
use crate::db::{self, BROKEN_LINK, ORPHAN};
use crate::error::{Error, Result};
use crate::note::Problem;
use crate::text::{is_kebab, pattern_match};
use crate::vault::Kind;

/// Limits a duplicate name message, so that many files with one name do not make the
/// report grow with the square of their number.
const MAX_NAMED_DUPLICATES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub path: String,
    pub line: Option<u32>,
    pub severity: Severity,
    pub rule: &'static str,
    pub message: String,
}

impl Finding {
    fn error(path: &str, line: Option<u32>, rule: &'static str, message: String) -> Finding {
        Finding {
            path: path.to_string(),
            line,
            severity: Severity::Error,
            rule,
            message,
        }
    }

    /// Findings about a whole file come after those about its lines.
    fn sort_key(&self) -> (&str, bool, Option<u32>, &str, &str) {
        (
            &self.path,
            self.line.is_none(),
            self.line,
            self.rule,
            &self.message,
        )
    }
}

/// What the index holds about one note.
struct IndexedNote {
    path: String,
    path_nfc: String,
    key: String,
    frontmatter: Map<String, Value>,
    problems: Vec<Problem>,
    is_orphan: bool,
}

/// Returns the findings sorted by path, line, and rule.
pub fn run(conn: &Connection, config: &Config) -> Result<Vec<Finding>> {
    // One read transaction, so that another process cannot change the index between the
    // queries.
    let snapshot = conn.unchecked_transaction()?;
    if !db::is_current(&snapshot, config)? {
        return Err(Error::Index(
            "the index was rebuilt with another configuration; run `fzk check` again".to_string(),
        ));
    }

    let mut findings = Vec::new();
    find_broken_links(&snapshot, &mut findings)?;
    find_duplicate_names(&snapshot, &mut findings)?;
    find_note_violations(&snapshot, config, &mut findings)?;

    findings.sort_unstable_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    // Repeated links, tags, and required entries give identical findings.
    findings.dedup();
    Ok(findings)
}

fn find_broken_links(conn: &Connection, findings: &mut Vec<Finding>) -> Result<()> {
    let mut statement = conn.prepare(&format!(
        "SELECT s.path, l.line, l.target, l.by_path FROM link l JOIN file s ON s.id = l.src
         WHERE {BROKEN_LINK}"
    ))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let target: String = row.get(2)?;
        let message = if row.get(3)? {
            format!("no note or attachment at `{target}`")
        } else {
            format!("no note or attachment is named `{target}`")
        };
        findings.push(Finding::error(
            &path,
            Some(row.get(1)?),
            "broken-link",
            message,
        ));
    }
    Ok(())
}

fn find_duplicate_names(conn: &Connection, findings: &mut Vec<Finding>) -> Result<()> {
    let note = Kind::Note as i64;
    let mut statement = conn.prepare(
        "SELECT key, path FROM file WHERE kind = ?1 AND key IN
             (SELECT key FROM file WHERE kind = ?1 GROUP BY key HAVING count(*) > 1)
         ORDER BY key, path",
    )?;
    let duplicates = statement
        .query_map([note], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;

    for same_name in duplicates.chunk_by(|(a, _), (b, _)| a == b) {
        for (_, path) in same_name {
            let named: Vec<String> = same_name
                .iter()
                .filter(|(_, other)| other != path)
                .take(MAX_NAMED_DUPLICATES)
                .map(|(_, other)| format!("`{other}`"))
                .collect();
            let mut message = format!("same file name as {}", named.join(", "));
            let unnamed = same_name.len() - 1 - named.len();
            if unnamed > 0 {
                message.push_str(&format!(" and {unnamed} more"));
            }
            findings.push(Finding::error(path, None, "duplicate-name", message));
        }
    }
    Ok(())
}

/// Applies the rules that look at one note at a time.
fn find_note_violations(
    conn: &Connection,
    config: &Config,
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let mut problems = load_problems(conn)?;
    let mut statement = conn.prepare(&format!(
        "SELECT n.id, n.path, n.path_nfc, n.key, n.fm, {ORPHAN} FROM file n WHERE n.kind = ?"
    ))?;
    let mut rows = statement.query([Kind::Note as i64])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(1)?;
        let stored: String = row.get(4)?;
        let frontmatter = serde_json::from_str(&stored).map_err(|error| {
            Error::Index(format!(
                "{path}: invalid frontmatter in the index ({error}); run `fzk index --force`"
            ))
        })?;
        let note = IndexedNote {
            path,
            path_nfc: row.get(2)?,
            key: row.get(3)?,
            frontmatter,
            problems: problems.remove(&row.get(0)?).unwrap_or_default(),
            is_orphan: row.get(5)?,
        };
        let settings = config.settings_for(&note.path_nfc);

        check_file_name(&note, &settings, findings);
        check_orphan(&note, &settings, findings);
        // Invalid frontmatter has no fields, so the rules about them would only repeat it.
        if !check_syntax(&note, findings) {
            check_field_types(&note, config, findings);
            check_required_fields(&note, &settings, findings);
            check_required_tags(&note, &settings, config, findings);
            check_tag_values(&note, &settings, findings);
        }
    }
    Ok(())
}

/// By file id.
fn load_problems(conn: &Connection) -> Result<HashMap<i64, Vec<Problem>>> {
    let mut statement = conn.prepare("SELECT note, line, field, message FROM problem")?;
    let mut rows = statement.query([])?;
    let mut problems: HashMap<i64, Vec<Problem>> = HashMap::new();
    while let Some(row) = rows.next()? {
        problems.entry(row.get(0)?).or_default().push(Problem {
            line: row.get(1)?,
            field: row.get(2)?,
            message: row.get(3)?,
        });
    }
    Ok(problems)
}

/// Returns whether the frontmatter as a whole is invalid.
fn check_syntax(note: &IndexedNote, findings: &mut Vec<Finding>) -> bool {
    let mut is_invalid = false;
    for problem in note.problems.iter().filter(|p| p.field.is_none()) {
        is_invalid = true;
        findings.push(Finding::error(
            &note.path,
            Some(problem.line),
            "syntax",
            problem.message.clone(),
        ));
    }
    is_invalid
}

fn check_field_types(note: &IndexedNote, config: &Config, findings: &mut Vec<Finding>) {
    for problem in &note.problems {
        let Some(field) = &problem.field else {
            continue;
        };
        if config.type_checked.contains(field) {
            findings.push(Finding::error(
                &note.path,
                Some(problem.line),
                "frontmatter-type",
                format!("`{field}`: {}", problem.message),
            ));
        }
    }
}

fn check_required_fields(note: &IndexedNote, settings: &Settings, findings: &mut Vec<Finding>) {
    for field in &settings.required {
        // A field with a problem is in the file, although its value is not stored.
        let is_present = note.frontmatter.contains_key(field)
            || note
                .problems
                .iter()
                .any(|p| p.field.as_ref() == Some(field));
        if !is_present {
            findings.push(Finding::error(
                &note.path,
                None,
                "frontmatter-required",
                format!("missing required field `{field}`"),
            ));
        }
    }
}

fn tags(note: &IndexedNote) -> impl Iterator<Item = &str> {
    note.frontmatter
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn check_required_tags(
    note: &IndexedNote,
    settings: &Settings,
    config: &Config,
    findings: &mut Vec<Finding>,
) {
    // A `tags` value that is not valid is not stored, so no pattern can match.
    let invalid_tags = note
        .problems
        .iter()
        .filter(|p| p.field.as_deref() == Some("tags"))
        .min_by_key(|p| (p.line, &p.message));
    // The `frontmatter-type` finding already reports that mistake.
    if invalid_tags.is_some() && config.type_checked.contains("tags") {
        return;
    }
    for pattern in &settings.required_tags {
        if !tags(note).any(|tag| pattern_match(pattern, tag)) {
            let mut message = format!("no tag matches `{pattern}`");
            if let Some(problem) = invalid_tags {
                message.push_str(&format!(
                    ", because `tags` is not valid: {}",
                    problem.message
                ));
            }
            findings.push(Finding::error(
                &note.path,
                invalid_tags.map(|problem| problem.line),
                "tag-required",
                message,
            ));
        }
    }
}

fn check_tag_values(note: &IndexedNote, settings: &Settings, findings: &mut Vec<Finding>) {
    let Some(rules) = &settings.tag_values else {
        return;
    };
    for tag in tags(note) {
        if let Some(message) = tag_value_violation(tag, rules) {
            findings.push(Finding::error(&note.path, None, "tag-value", message));
        }
    }
}

/// Why `tag` is not allowed, with what is allowed instead.
fn tag_value_violation(tag: &str, rules: &BTreeMap<String, TagRule>) -> Option<String> {
    let (prefix, value) = tag.split_once('/').unwrap_or((tag, ""));
    let Some(rule) = rules.get(prefix) else {
        let allowed = quoted_list(rules.keys());
        return Some(format!(
            "tag `{tag}`: prefix `{prefix}` is not allowed; allowed prefixes: {allowed}"
        ));
    };
    let is_allowed = !value.is_empty()
        && match rule {
            TagRule::Values(values) => values.iter().any(|allowed| allowed == value),
            TagRule::Kebab => value.split('/').all(is_kebab),
            TagRule::Any => true,
        };
    if is_allowed {
        return None;
    }
    let expected = match rule {
        TagRule::Values(values) => format!("one of {}", quoted_list(values)),
        TagRule::Kebab => "a kebab-case value".to_string(),
        TagRule::Any => "a value".to_string(),
    };
    Some(format!("tag `{tag}`: `{prefix}/` takes {expected}"))
}

fn quoted_list<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    let quoted: Vec<String> = items.into_iter().map(|item| format!("`{item}`")).collect();
    if quoted.is_empty() {
        "none".to_string()
    } else {
        quoted.join(", ")
    }
}

fn check_file_name(note: &IndexedNote, settings: &Settings, findings: &mut Vec<Finding>) {
    if settings.kebab_names && !is_kebab(&note.key) {
        let name = note.path.rsplit('/').next().unwrap_or(&note.path);
        findings.push(Finding::error(
            &note.path,
            None,
            "file-name",
            format!("file name `{name}` is not kebab-case"),
        ));
    }
}

fn check_orphan(note: &IndexedNote, settings: &Settings, findings: &mut Vec<Finding>) {
    if settings.warn_orphans && note.is_orphan {
        findings.push(Finding {
            path: note.path.clone(),
            line: None,
            severity: Severity::Warning,
            rule: "orphan",
            message: "no links to or from other notes".to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;
    use crate::text::nfc;

    const README: &str = include_str!("../README.md");

    /// An in-memory index and the configuration that it was built with.
    struct Index {
        conn: Connection,
        config: Config,
    }

    impl Index {
        fn new(toml: &str) -> Index {
            let config = Config::parse(toml).unwrap();
            let conn = Connection::open_in_memory().unwrap();
            db::create_tables(&conn, &config).unwrap();
            db::create_indexes(&conn).unwrap();
            db::mark_current(&conn, &config).unwrap();
            Index { conn, config }
        }

        fn add_file(&self, path: &str, kind: Kind, fm: Option<&str>) {
            let path_nfc = nfc(path);
            let name = path_nfc.rsplit('/').next().unwrap();
            let key = name.strip_suffix(".md").unwrap_or(name);
            self.conn
                .execute(
                    "INSERT INTO file (path, mtime_ns, size, recheck, kind, key, path_nfc, fm)
                     VALUES (?1, 0, 0, 0, ?2, ?3, ?4, ?5)",
                    params![path, kind as i64, key, path_nfc, fm],
                )
                .unwrap();
        }

        fn note(&self, path: &str, fm: &str) {
            self.add_file(path, Kind::Note, Some(fm));
        }

        fn excluded(&self, path: &str) {
            self.add_file(path, Kind::Excluded, None);
        }

        fn attachment(&self, path: &str) {
            self.add_file(path, Kind::Attachment, None);
        }

        fn link(&self, src: &str, line: u32, target: &str, by_path: bool) {
            let added = self
                .conn
                .execute(
                    "INSERT INTO link (src, line, target, by_path)
                     SELECT id, ?2, ?3, ?4 FROM file WHERE path = ?1",
                    params![src, line, target, by_path],
                )
                .unwrap();
            assert_eq!(added, 1, "{src}");
        }

        fn problem(&self, path: &str, line: u32, field: Option<&str>, message: &str) {
            let added = self
                .conn
                .execute(
                    "INSERT INTO problem (note, line, field, message)
                     SELECT id, ?2, ?3, ?4 FROM file WHERE path = ?1",
                    params![path, line, field, message],
                )
                .unwrap();
            assert_eq!(added, 1, "{path}");
        }

        fn findings(&self) -> Vec<Finding> {
            // Fails the test if the check writes.
            self.conn.pragma_update(None, "query_only", true).unwrap();
            let findings = run(&self.conn, &self.config).unwrap();
            assert!(self.conn.is_autocommit());
            self.conn.pragma_update(None, "query_only", false).unwrap();
            findings
        }

        /// Each finding as one line, in the form of the `fzk check` output.
        fn report(&self) -> Vec<String> {
            self.findings()
                .into_iter()
                .map(|finding| {
                    let line = finding
                        .line
                        .map_or(String::new(), |line| format!(":{line}"));
                    let severity = match finding.severity {
                        Severity::Error => "error",
                        Severity::Warning => "warning",
                    };
                    format!(
                        "{}{line}: {severity}[{}]: {}",
                        finding.path, finding.rule, finding.message
                    )
                })
                .collect()
        }
    }

    fn readme_example() -> &'static str {
        let (_, section) = README.split_once("\n## Configuration\n").unwrap();
        let (_, block) = section.split_once("```toml\n").unwrap();
        block.split_once("```").unwrap().0
    }

    fn tagged(tags: &[&str]) -> String {
        serde_json::json!({ "tags": tags }).to_string()
    }

    const NO_FINDINGS: [&str; 0] = [];

    #[test]
    fn readme_example_accepts_a_valid_vault() {
        let index = Index::new(readme_example());
        index.note(
            "daily/2026-12-23.md",
            r#"{"date":"2026-12-23","tags":["type/daily"]}"#,
        );
        index.note(
            "zettelkasten/fleeting/idea.md",
            r#"{"date":"2026-12-23","title":"Idea"}"#,
        );
        index.note(
            "zettelkasten/literature/book.md",
            r#"{"date":"2026-12-22","source":"A book","source_date":"2017",
                "tags":["domain/personal","topic/infra/network"],"title":"Book"}"#,
        );
        index.note(
            "zettelkasten/permanent/인덱싱-성능.md",
            r#"{"date":"2026-12-21","tags":["domain/business","topic/인덱싱-성능"],
                "title":"인덱싱 성능"}"#,
        );
        index.note(
            "para/projects/home-lab.md",
            r#"{"date":"2026-12-20","title":"Home lab","tags":["domain/personal",
                "type/decision","status/active","project/home-lab","area/infra"]}"#,
        );
        index.excluded("README.md");
        index.excluded("REVIEW_LOG.md");
        index.attachment("img/diagram.png");
        index.link("zettelkasten/literature/book.md", 8, "인덱싱-성능", false);
        index.link("para/projects/home-lab.md", 9, "인덱싱-성능", false);
        index.link("para/projects/home-lab.md", 10, "diagram.png", false);
        index.link("README.md", 3, "REVIEW_LOG.md", true);
        index.link("REVIEW_LOG.md", 1, "README", false);

        assert_eq!(index.report(), NO_FINDINGS);
    }

    #[test]
    fn empty_configuration_reports_only_the_rules_that_always_apply() {
        let index = Index::new("");
        index.note("My Note.md", &tagged(&["anything"]));
        index.note("empty.md", "{}");
        index.note("a/twin.md", "{}");
        index.note("b/twin.md", "{}");
        index.note("yaml.md", "{}");
        index.problem("yaml.md", 3, None, "invalid YAML");
        index.problem("empty.md", 2, Some("date"), "expected a date");
        index.link("My Note.md", 4, "missing", false);

        assert_eq!(
            index.report(),
            [
                "My Note.md:4: error[broken-link]: no note or attachment is named `missing`",
                "a/twin.md: error[duplicate-name]: same file name as `b/twin.md`",
                "b/twin.md: error[duplicate-name]: same file name as `a/twin.md`",
                "yaml.md:3: error[syntax]: invalid YAML",
            ]
        );
    }

    #[test]
    fn broken_links_are_reported_by_name_and_by_path_from_notes_and_excluded_files() {
        let index = Index::new("exclude = ['README.md']");
        index.note("dir/a.md", "{}");
        index.excluded("README.md");
        index.attachment("dir/pic.png");
        for (src, target, by_path) in [
            ("dir/a.md", "a", false),
            ("dir/a.md", "README", false),
            ("dir/a.md", "pic.png", false),
            ("dir/a.md", "dir/pic.png", true),
            ("README.md", "dir/a.md", true),
        ] {
            index.link(src, 1, target, by_path);
        }
        assert_eq!(index.report(), NO_FINDINGS);

        index.link("dir/a.md", 7, "b", false);
        index.link("dir/a.md", 7, "b", false);
        index.link("dir/a.md", 9, "dir/b.md", true);
        index.link("README.md", 2, "없는-노트", false);
        index.link("README.md", 3, "gone.png", true);
        assert_eq!(
            index.report(),
            [
                "README.md:2: error[broken-link]: no note or attachment is named `없는-노트`",
                "README.md:3: error[broken-link]: no note or attachment at `gone.png`",
                "dir/a.md:7: error[broken-link]: no note or attachment is named `b`",
                "dir/a.md:9: error[broken-link]: no note or attachment at `dir/b.md`",
            ]
        );
    }

    #[test]
    fn links_to_a_duplicate_name_are_not_broken() {
        let index = Index::new("");
        index.note("a/twin.md", "{}");
        index.note("b/twin.md", "{}");
        index.note("c.md", "{}");
        index.link("c.md", 1, "twin", false);

        let rules: Vec<_> = index.findings().iter().map(|f| f.rule).collect();
        assert_eq!(rules, ["duplicate-name", "duplicate-name"]);
    }

    #[test]
    fn excluded_files_and_attachments_are_not_duplicates() {
        let index = Index::new("exclude = ['README.md']");
        index.excluded("README.md");
        index.note("docs/README.md", "{}");
        index.attachment("a/pic.png");
        index.attachment("b/pic.png");

        assert_eq!(index.report(), NO_FINDINGS);
    }

    #[test]
    fn nfc_and_nfd_spellings_are_the_same_name() {
        let index = Index::new("");
        let nfd = "b/\u{1100}\u{1161}.md";
        index.note("a/가.md", "{}");
        index.note(nfd, "{}");

        assert_eq!(
            index.report(),
            [
                format!("a/가.md: error[duplicate-name]: same file name as `{nfd}`"),
                format!("{nfd}: error[duplicate-name]: same file name as `a/가.md`"),
            ]
        );
    }

    #[test]
    fn a_duplicate_name_message_names_a_limited_number_of_files() {
        let index = Index::new("");
        for dir in ["a", "b", "c", "d", "e", "f"] {
            index.note(&format!("{dir}/x.md"), "{}");
        }

        let report = index.report();
        assert_eq!(report.len(), 6);
        assert_eq!(
            report[0],
            "a/x.md: error[duplicate-name]: same file name as `b/x.md`, `c/x.md`, `d/x.md` and 2 more"
        );
        assert_eq!(
            report[5],
            "f/x.md: error[duplicate-name]: same file name as `a/x.md`, `b/x.md`, `c/x.md` and 2 more"
        );
    }

    #[test]
    fn syntax_problem_hides_field_and_tag_findings_only() {
        let index = Index::new(
            r#"
            file_names = "kebab-case"
            orphans = "warn"
            [frontmatter]
            required = ["title"]
            [frontmatter.types]
            title = "string"
            [tags]
            required = ["domain/*"]
            [tags.values]
            domain = "any"
            "#,
        );
        index.note("Bad Name.md", "{}");
        index.problem("Bad Name.md", 2, None, "invalid YAML");
        index.link("Bad Name.md", 5, "missing", false);

        let rules: Vec<_> = index.findings().iter().map(|f| f.rule).collect();
        assert_eq!(rules, ["syntax", "broken-link", "file-name", "orphan"]);
    }

    #[test]
    fn required_fields_are_reported_once_each() {
        let index = Index::new("[frontmatter]\nrequired = ['title', 'date', 'title', 'tags']");
        index.note("ok.md", r#"{"date":"2026-12-23","tags":[],"title":"A"}"#);
        index.note("missing.md", r#"{"date":"2026-12-23"}"#);

        assert_eq!(
            index.report(),
            [
                "missing.md: error[frontmatter-required]: missing required field `tags`",
                "missing.md: error[frontmatter-required]: missing required field `title`",
            ]
        );
    }

    #[test]
    fn required_field_with_a_wrong_type_is_reported_by_the_type_rule_only_when_listed() {
        let required = "[frontmatter]\nrequired = ['date']\n";
        for (types, expected) in [
            (
                "[frontmatter.types]\ndate = 'date(\"YYYY-MM-DD\")'",
                &["a.md:3: error[frontmatter-type]: `date`: expected a date"][..],
            ),
            ("", &[]),
        ] {
            let index = Index::new(&format!("{required}{types}"));
            index.note("a.md", "{}");
            index.problem("a.md", 3, Some("date"), "expected a date");

            assert_eq!(index.report(), expected, "{types:?}");
        }
    }

    #[test]
    fn only_listed_types_are_checked() {
        let index = Index::new("[frontmatter.types]\ncount = 'number'");
        index.note("a.md", r#"{"count":1}"#);
        assert_eq!(index.report(), NO_FINDINGS);

        index.note("b.md", "{}");
        index.problem("b.md", 2, Some("count"), "expected a number");
        // `tags` is indexed without being listed.
        index.problem("b.md", 3, Some("tags"), "expected a list");
        assert_eq!(
            index.report(),
            ["b.md:2: error[frontmatter-type]: `count`: expected a number"]
        );
    }

    #[test]
    fn each_required_tag_pattern_is_reported_once() {
        let index = Index::new("[tags]\nrequired = ['domain/*', 'type/daily', 'domain/*']");
        index.note("ok.md", &tagged(&["domain/a", "type/daily"]));
        index.note("other.md", &tagged(&["domain", "type/daily-x"]));
        index.note("untagged.md", "{}");

        assert_eq!(
            index.report(),
            [
                "other.md: error[tag-required]: no tag matches `domain/*`",
                "other.md: error[tag-required]: no tag matches `type/daily`",
                "untagged.md: error[tag-required]: no tag matches `domain/*`",
                "untagged.md: error[tag-required]: no tag matches `type/daily`",
            ]
        );
    }

    #[test]
    fn tags_that_are_not_valid_are_reported_once() {
        let required = "[tags]\nrequired = ['domain/*']\n";
        for (types, expected) in [
            (
                "",
                "a.md:3: error[tag-required]: no tag matches `domain/*`, \
                 because `tags` is not valid: expected a list",
            ),
            (
                "[frontmatter.types]\ntags = 'list(string)'",
                "a.md:3: error[frontmatter-type]: `tags`: expected a list",
            ),
        ] {
            let index = Index::new(&format!("{required}{types}"));
            index.note("a.md", "{}");
            index.problem("a.md", 4, Some("tags"), "expected text");
            index.problem("a.md", 3, Some("tags"), "expected a list");

            let report = index.report();
            assert_eq!(report[0], expected, "{types:?}");
            let tag_required = report.iter().filter(|f| f.contains("[tag-required]"));
            assert_eq!(tag_required.count(), usize::from(types.is_empty()));
        }
    }

    #[test]
    fn problem_of_another_field_does_not_explain_a_missing_tag() {
        let index = Index::new(
            "[tags]\nrequired = ['domain/*']\n[frontmatter.types]\ntags = 'list(string)'",
        );
        index.note("a.md", &tagged(&["type/daily"]));
        index.problem("a.md", 2, Some("date"), "expected a date");

        assert_eq!(
            index.report(),
            ["a.md: error[tag-required]: no tag matches `domain/*`"]
        );
    }

    #[test]
    fn tag_values_allow_what_the_rule_of_the_prefix_allows() {
        let index = Index::new(
            "[tags.values]\nstatus = ['active', 'done']\ntopic = 'kebab-case'\nref = 'any'",
        );
        index.note(
            "ok.md",
            &tagged(&[
                "status/done",
                "topic/go",
                "topic/infra/vpc-2",
                "topic/인덱싱-성능",
                "ref/Any Thing//x",
            ]),
        );
        assert_eq!(index.report(), NO_FINDINGS);

        for (tag, message) in [
            (
                "area/x",
                "prefix `area` is not allowed; allowed prefixes: `ref`, `status`, `topic`",
            ),
            (
                "loose",
                "prefix `loose` is not allowed; allowed prefixes: `ref`, `status`, `topic`",
            ),
            ("status/old", "`status/` takes one of `active`, `done`"),
            ("status/done/x", "`status/` takes one of `active`, `done`"),
            ("status", "`status/` takes one of `active`, `done`"),
            ("topic", "`topic/` takes a kebab-case value"),
            ("topic/", "`topic/` takes a kebab-case value"),
            ("topic/Go", "`topic/` takes a kebab-case value"),
            ("topic/infra/Net", "`topic/` takes a kebab-case value"),
            ("topic/a//b", "`topic/` takes a kebab-case value"),
            ("topic/인덱싱 성능", "`topic/` takes a kebab-case value"),
            ("ref", "`ref/` takes a value"),
            ("ref/", "`ref/` takes a value"),
        ] {
            index.conn.execute("DELETE FROM file", []).unwrap();
            index.note("a.md", &tagged(&[tag, tag]));

            assert_eq!(
                index.report(),
                [format!("a.md: error[tag-value]: tag `{tag}`: {message}")]
            );
        }
    }

    #[test]
    fn file_names_must_be_kebab_case_when_turned_on() {
        let index = Index::new("file_names = 'kebab-case'");
        let nfd = "dir/\u{1100}\u{1161}-2.md";
        for path in ["2026-12-23.md", "인덱싱-성능.md", nfd, "My Dir/ok.md"] {
            index.note(path, "{}");
        }
        index.excluded("REVIEW_LOG.md");
        index.attachment("Image 1.PNG");
        assert_eq!(index.report(), NO_FINDINGS);

        index.note("dir/My Note.md", "{}");
        index.note("인덱싱_성능.md", "{}");
        assert_eq!(
            index.report(),
            [
                "dir/My Note.md: error[file-name]: file name `My Note.md` is not kebab-case",
                "인덱싱_성능.md: error[file-name]: file name `인덱싱_성능.md` is not kebab-case",
            ]
        );
    }

    #[test]
    fn orphans_are_warnings() {
        let index = Index::new("orphans = 'warn'");
        index.note("a.md", "{}");
        index.note("b.md", "{}");
        index.note("alone.md", "{}");
        index.excluded("README.md");
        index.link("a.md", 1, "b", false);
        index.link("alone.md", 1, "alone", false);
        index.link("README.md", 1, "alone", false);

        assert_eq!(
            index.report(),
            ["alone.md: warning[orphan]: no links to or from other notes"]
        );
    }

    #[test]
    fn overrides_turn_each_setting_on_and_off_in_order() {
        let index = Index::new(
            r#"
            [frontmatter]
            required = ["title"]
            [tags]
            required = ["domain/*"]

            [[override]]
            path = "on"
            file_names = "kebab-case"
            orphans = "warn"
            tags.values = { domain = ["a"] }

            [[override]]
            path = "on/off"
            file_names = "off"
            orphans = "off"
            frontmatter.required = []
            tags.required = []
            tags.values = { domain = "any" }

            [[override]]
            path = "on/off/again"
            orphans = "warn"
            frontmatter.required = ["date"]

            [[override]]
            path = "가"
            orphans = "warn"
            "#,
        );
        for path in [
            "Top.md",
            "on/On.md",
            "on/off/Off.md",
            "on/off/again/Again.md",
        ] {
            index.note(path, &tagged(&["domain/b"]));
        }
        // Overrides match the NFC path.
        let nfd = "\u{1100}\u{1161}/nfd.md";
        index.note(nfd, r#"{"title":"A","tags":["domain/b"]}"#);

        assert_eq!(
            index.report(),
            [
                "Top.md: error[frontmatter-required]: missing required field `title`".to_string(),
                "on/On.md: error[file-name]: file name `On.md` is not kebab-case".to_string(),
                "on/On.md: error[frontmatter-required]: missing required field `title`".to_string(),
                "on/On.md: warning[orphan]: no links to or from other notes".to_string(),
                "on/On.md: error[tag-value]: tag `domain/b`: `domain/` takes one of `a`"
                    .to_string(),
                "on/off/again/Again.md: error[frontmatter-required]: missing required field `date`"
                    .to_string(),
                "on/off/again/Again.md: warning[orphan]: no links to or from other notes"
                    .to_string(),
                format!("{nfd}: warning[orphan]: no links to or from other notes"),
            ]
        );
    }

    #[test]
    fn findings_are_sorted_by_path_line_and_rule() {
        let index = Index::new("orphans = 'warn'\nfile_names = 'kebab-case'");
        index.note("b/Z.md", "{}");
        index.note("a/Y.md", "{}");
        index.link("b/Z.md", 1, "x", false);
        index.link("a/Y.md", 10, "x", false);
        index.link("a/Y.md", 2, "x", false);

        let order: Vec<_> = index
            .findings()
            .into_iter()
            .map(|f| (f.path, f.line, f.rule))
            .collect();
        let expected = [
            ("a/Y.md", Some(2), "broken-link"),
            ("a/Y.md", Some(10), "broken-link"),
            ("a/Y.md", None, "file-name"),
            ("a/Y.md", None, "orphan"),
            ("b/Z.md", Some(1), "broken-link"),
            ("b/Z.md", None, "file-name"),
            ("b/Z.md", None, "orphan"),
        ]
        .map(|(path, line, rule)| (path.to_string(), line, rule));
        assert_eq!(order, expected);
    }

    #[test]
    fn index_built_with_another_configuration_is_an_error() {
        let index = Index::new("");
        let other = Config::parse("exclude = ['a.md']").unwrap();

        match run(&index.conn, &other) {
            Err(Error::Index(message)) => assert!(message.contains("`fzk check`"), "{message}"),
            other => panic!("{other:?}"),
        }
    }
}
