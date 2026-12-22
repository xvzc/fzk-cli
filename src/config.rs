//! Parses and validates `fzk.toml`.
//!
//! Every string in `Config`, `Settings`, `TagRule`, and `Override` is NFC. `Config::parse`
//! normalizes them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::{fmt, fs, io};

use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use toml::Spanned;

use crate::error::{Error, Result};
use crate::field::{FieldType, Scalar};
use crate::text::nfc;

const FILE_NAME: &str = "fzk.toml";

/// The fields of a vault without `frontmatter.types`.
const DEFAULT_TYPES: [(&str, &str); 3] = [
    ("title", "string"),
    ("date", r#"date("YYYY-MM-DD")"#),
    ("tags", "list(string)"),
];

#[derive(Debug)]
pub struct Config {
    /// Paths relative to the vault root.
    pub exclude: BTreeSet<String>,
    /// Always contains `tags`.
    pub fields: BTreeMap<String, FieldType>,
    /// The fields that the user listed in `frontmatter.types`.
    pub type_checked: BTreeSet<String>,
    base: Settings,
    overrides: Vec<Override>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub required: Vec<String>,
    pub required_tags: Vec<String>,
    pub tag_values: Option<BTreeMap<String, TagRule>>,
    pub kebab_names: bool,
    pub warn_orphans: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TagRule {
    Values(Vec<String>),
    Kebab,
    Any,
}

/// `None` keeps the setting from `Config::base` or an earlier override.
#[derive(Debug)]
struct Override {
    path: String,
    required: Option<Vec<String>>,
    required_tags: Option<Vec<String>>,
    tag_values: Option<BTreeMap<String, TagRule>>,
    kebab_names: Option<bool>,
    warn_orphans: Option<bool>,
}

/// `fzk.toml` as written, before normalization and the rules that span several keys.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfig {
    exclude: Vec<Spanned<String>>,
    file_names: Option<FileNames>,
    orphans: Option<Orphans>,
    frontmatter: RawFrontmatter,
    tags: RawTags,
    #[serde(rename = "override")]
    overrides: Vec<RawOverride>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawFrontmatter {
    required: Option<Vec<Spanned<String>>>,
    types: Option<BTreeMap<Spanned<String>, Spanned<String>>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawTags {
    required: Option<Vec<String>>,
    values: Option<BTreeMap<Spanned<String>, TagRule>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOverride {
    path: Spanned<String>,
    file_names: Option<FileNames>,
    orphans: Option<Orphans>,
    #[serde(default)]
    frontmatter: RawOverrideFrontmatter,
    #[serde(default)]
    tags: RawTags,
}

/// An override cannot set `types`, because one index holds every note.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawOverrideFrontmatter {
    required: Option<Vec<Spanned<String>>>,
}

#[derive(Clone, Copy, Deserialize)]
enum FileNames {
    #[serde(rename = "kebab-case")]
    KebabCase,
    #[serde(rename = "off")]
    Off,
}

#[derive(Clone, Copy, Deserialize)]
enum Orphans {
    #[serde(rename = "warn")]
    Warn,
    #[serde(rename = "off")]
    Off,
}

impl<'de> Deserialize<'de> for TagRule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(TagRuleVisitor)
    }
}

struct TagRuleVisitor;

impl<'de> Visitor<'de> for TagRuleVisitor {
    type Value = TagRule;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(r#"a list of values, "kebab-case", or "any""#)
    }

    fn visit_str<E: de::Error>(self, rule: &str) -> std::result::Result<TagRule, E> {
        match rule {
            "kebab-case" => Ok(TagRule::Kebab),
            "any" => Ok(TagRule::Any),
            _ => Err(E::invalid_value(de::Unexpected::Str(rule), &self)),
        }
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<TagRule, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element::<String>()? {
            values.push(nfc(&value));
        }
        Ok(TagRule::Values(values))
    }
}

impl Config {
    /// Reads `fzk.toml` in `root` and parses it. A missing file equals `parse("")`.
    pub fn load(root: &Path) -> Result<Config> {
        let path = root.join(FILE_NAME);
        match fs::read_to_string(&path) {
            Ok(toml) => Config::parse(&toml),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Config::parse(""),
            Err(source) => Err(Error::Io { path, source }),
        }
    }

    /// Parses and validates the text of `fzk.toml`, and normalizes every string to NFC.
    pub fn parse(toml: &str) -> Result<Config> {
        let raw: RawConfig =
            toml::from_str(toml).map_err(|error| Error::Config(format!("{FILE_NAME}: {error}")))?;
        let source = Source(toml);

        let (fields, type_checked) = match raw.frontmatter.types {
            Some(types) => source.typed_fields(types)?,
            None => (default_fields(), BTreeSet::new()),
        };

        let top_level = source.settings_change(
            String::new(),
            raw.file_names,
            raw.orphans,
            raw.frontmatter.required,
            raw.tags,
            &fields,
        )?;
        let mut base = Settings {
            required: Vec::new(),
            required_tags: Vec::new(),
            tag_values: None,
            kebab_names: false,
            warn_orphans: false,
        };
        top_level.apply(&mut base);

        let overrides = raw
            .overrides
            .into_iter()
            .map(|raw| {
                source.settings_change(
                    source.directory_path("override.path", &raw.path)?,
                    raw.file_names,
                    raw.orphans,
                    raw.frontmatter.required,
                    raw.tags,
                    &fields,
                )
            })
            .collect::<Result<_>>()?;

        let exclude = raw
            .exclude
            .iter()
            .map(|path| source.file_path("exclude", path))
            .collect::<Result<_>>()?;

        Ok(Config {
            exclude,
            fields,
            type_checked,
            base,
            overrides,
        })
    }

    /// The top-level settings with every override that covers `path_nfc`, in file order.
    pub fn settings_for(&self, path_nfc: &str) -> Settings {
        let mut settings = self.base.clone();
        for change in self.overrides.iter().filter(|o| o.covers(path_nfc)) {
            change.apply(&mut settings);
        }
        settings
    }

    /// The position of the field in `fields`, which is `I` in its column name `fI`.
    pub fn field_index(&self, name: &str) -> Option<usize> {
        self.fields.keys().position(|field| field == name)
    }

    /// Canonical text of everything that decides what is indexed.
    pub fn fingerprint(&self) -> String {
        let fields: BTreeMap<&str, String> = self
            .fields
            .iter()
            .map(|(name, field_type)| (name.as_str(), field_type.to_string()))
            .collect();
        // JSON escapes every string, so no name or path can pose as a separator.
        serde_json::json!({ "fields": fields, "exclude": self.exclude }).to_string()
    }
}

impl Override {
    /// Whether the note is inside the directory `path`.
    fn covers(&self, path_nfc: &str) -> bool {
        path_nfc
            .strip_prefix(&self.path)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    fn apply(&self, settings: &mut Settings) {
        if let Some(required) = &self.required {
            settings.required.clone_from(required);
        }
        if let Some(required_tags) = &self.required_tags {
            settings.required_tags.clone_from(required_tags);
        }
        if let Some(tag_values) = &self.tag_values {
            settings.tag_values = Some(tag_values.clone());
        }
        if let Some(kebab_names) = self.kebab_names {
            settings.kebab_names = kebab_names;
        }
        if let Some(warn_orphans) = self.warn_orphans {
            settings.warn_orphans = warn_orphans;
        }
    }
}

/// The text of `fzk.toml`, for the line numbers in error messages.
struct Source<'a>(&'a str);

impl Source<'_> {
    fn error_at(&self, spanned: &Spanned<String>, message: impl fmt::Display) -> Error {
        let line = 1 + self.0[..spanned.span().start].matches('\n').count();
        Error::Config(format!("{FILE_NAME}: line {line}: {message}"))
    }

    /// The NFC form of a path to a file.
    fn file_path(&self, key: &str, raw: &Spanned<String>) -> Result<String> {
        let path = nfc(raw.get_ref());
        if is_vault_path(&path) {
            Ok(path)
        } else {
            Err(self.invalid_path(key, raw))
        }
    }

    /// The NFC form of a path to a directory, without the trailing `/` that it may have.
    fn directory_path(&self, key: &str, raw: &Spanned<String>) -> Result<String> {
        let written = nfc(raw.get_ref());
        let path = written.strip_suffix('/').unwrap_or(&written);
        if is_vault_path(path) {
            Ok(path.to_string())
        } else {
            Err(self.invalid_path(key, raw))
        }
    }

    fn invalid_path(&self, key: &str, raw: &Spanned<String>) -> Error {
        let value = raw.get_ref();
        self.error_at(
            raw,
            format!(
                "invalid `{key}` value `{value}`; paths are relative to the vault root, without a leading `/` or empty, `.`, or `..` components"
            ),
        )
    }

    /// Returns all fields, and the names of those that the user listed.
    fn typed_fields(
        &self,
        types: BTreeMap<Spanned<String>, Spanned<String>>,
    ) -> Result<(BTreeMap<String, FieldType>, BTreeSet<String>)> {
        let mut fields = BTreeMap::new();
        for (raw_name, raw_type) in &types {
            let name = nfc(raw_name.get_ref());
            if !is_field_name(&name) {
                return Err(self.error_at(
                    raw_name,
                    format!(
                        "invalid field name `{name}`; start with a letter or `_`, then use letters, digits, `_`, or `-`"
                    ),
                ));
            }
            let field_type = FieldType::parse(&nfc(raw_type.get_ref()))
                .map_err(|reason| self.error_at(raw_type, format!("field `{name}`: {reason}")))?;
            if name == "tags" && field_type != FieldType::List(Scalar::String) {
                return Err(self.error_at(raw_type, "`tags` must be `list(string)`"));
            }
            if fields.insert(name.clone(), field_type).is_some() {
                return Err(self.error_at(raw_name, format!("field `{name}` is listed twice")));
            }
        }
        let type_checked = fields.keys().cloned().collect();
        fields
            .entry("tags".to_string())
            .or_insert(FieldType::List(Scalar::String));
        Ok((fields, type_checked))
    }

    fn settings_change(
        &self,
        path: String,
        file_names: Option<FileNames>,
        orphans: Option<Orphans>,
        required: Option<Vec<Spanned<String>>>,
        tags: RawTags,
        fields: &BTreeMap<String, FieldType>,
    ) -> Result<Override> {
        Ok(Override {
            path,
            required: required
                .map(|names| self.required_fields(&names, fields))
                .transpose()?,
            required_tags: tags
                .required
                .map(|patterns| patterns.iter().map(|pattern| nfc(pattern)).collect()),
            tag_values: tags.values.map(|rules| self.tag_rules(rules)).transpose()?,
            kebab_names: file_names.map(|names| matches!(names, FileNames::KebabCase)),
            warn_orphans: orphans.map(|orphans| matches!(orphans, Orphans::Warn)),
        })
    }

    fn required_fields(
        &self,
        names: &[Spanned<String>],
        fields: &BTreeMap<String, FieldType>,
    ) -> Result<Vec<String>> {
        names
            .iter()
            .map(|raw_name| {
                let name = nfc(raw_name.get_ref());
                if fields.contains_key(&name) {
                    Ok(name)
                } else {
                    Err(self.error_at(
                        raw_name,
                        format!("required field `{name}` is not in `frontmatter.types`"),
                    ))
                }
            })
            .collect()
    }

    fn tag_rules(
        &self,
        rules: BTreeMap<Spanned<String>, TagRule>,
    ) -> Result<BTreeMap<String, TagRule>> {
        let mut normalized = BTreeMap::new();
        for (raw_prefix, rule) in rules {
            let prefix = nfc(raw_prefix.get_ref());
            if normalized.insert(prefix.clone(), rule).is_some() {
                return Err(self.error_at(
                    &raw_prefix,
                    format!("tag prefix `{prefix}` is listed twice"),
                ));
            }
        }
        Ok(normalized)
    }
}

fn default_fields() -> BTreeMap<String, FieldType> {
    DEFAULT_TYPES
        .into_iter()
        .map(|(name, written)| {
            let field_type = FieldType::parse(written).expect("a default type is valid");
            (name.to_string(), field_type)
        })
        .collect()
}

/// Whether `path` has the form of a path in the vault. Any other form matches no file.
fn is_vault_path(path: &str) -> bool {
    path.split('/')
        .all(|component| !matches!(component, "" | "." | ".."))
}

/// The `name` rule of the query grammar, which follows `fm.`.
fn is_field_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphabetic() || c.is_ascii_digit() || matches!(c, '_' | '-'))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const README: &str = include_str!("../README.md");

    fn parse(toml: &str) -> Config {
        Config::parse(toml).unwrap_or_else(|error| panic!("{toml:?} gave {error}"))
    }

    fn error_of(toml: &str) -> String {
        match Config::parse(toml) {
            Err(Error::Config(message)) => message,
            other => panic!("{toml:?} gave {other:?}"),
        }
    }

    /// The first TOML block under "## Configuration".
    fn readme_example() -> &'static str {
        let (_, section) = README.split_once("\n## Configuration\n").unwrap();
        let (_, block) = section.split_once("```toml\n").unwrap();
        block.split_once("```").unwrap().0
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn field_types(config: &Config) -> Vec<(&str, String)> {
        config
            .fields
            .iter()
            .map(|(name, field_type)| (name.as_str(), field_type.to_string()))
            .collect()
    }

    fn readme_tag_values() -> BTreeMap<String, TagRule> {
        let values = |items: &[&str]| TagRule::Values(strings(items));
        [
            ("domain", values(&["personal", "business"])),
            (
                "type",
                values(&["decision", "howto", "meeting", "reference", "daily"]),
            ),
            ("status", values(&["active", "archived", "superseded"])),
            ("project", TagRule::Kebab),
            ("area", TagRule::Kebab),
            ("topic", TagRule::Kebab),
        ]
        .into_iter()
        .map(|(prefix, rule)| (prefix.to_string(), rule))
        .collect()
    }

    fn settings(required: &[&str], required_tags: &[&str], warn_orphans: bool) -> Settings {
        Settings {
            required: strings(required),
            required_tags: strings(required_tags),
            tag_values: Some(readme_tag_values()),
            kebab_names: true,
            warn_orphans,
        }
    }

    #[test]
    fn readme_example_gives_fields_and_excluded_files() {
        let config = parse(readme_example());

        assert_eq!(
            config.exclude,
            BTreeSet::from(["README.md".to_string(), "REVIEW_LOG.md".to_string()])
        );
        assert_eq!(
            field_types(&config),
            [
                ("date", r#"date("YYYY-MM-DD")"#.to_string()),
                ("source", "string".to_string()),
                (
                    "source_date",
                    r#"date("YYYY", "YYYY-MM", "YYYY-MM-DD")"#.to_string()
                ),
                ("tags", "list(string)".to_string()),
                ("title", "string".to_string()),
            ]
        );
        assert!(config.type_checked.iter().eq(config.fields.keys()));
    }

    #[test]
    fn readme_example_gives_settings_by_folder() {
        let config = parse(readme_example());

        for (path, expected) in [
            (
                "daily/2026-12-23.md",
                settings(&["date", "tags"], &[], false),
            ),
            (
                "zettelkasten/fleeting/idea.md",
                settings(&["title", "date"], &[], false),
            ),
            (
                "zettelkasten/literature/book.md",
                settings(&["title", "date", "tags", "source"], &["domain/*"], true),
            ),
            (
                "zettelkasten/permanent/note.md",
                settings(&["title", "date", "tags"], &["domain/*"], true),
            ),
        ] {
            assert_eq!(config.settings_for(path), expected, "{path}");
        }
    }

    #[test]
    fn empty_text_gives_the_defaults() {
        let config = parse("");

        assert!(config.exclude.is_empty());
        assert!(config.type_checked.is_empty());
        assert_eq!(
            field_types(&config),
            [
                ("date", r#"date("YYYY-MM-DD")"#.to_string()),
                ("tags", "list(string)".to_string()),
                ("title", "string".to_string()),
            ]
        );
        assert_eq!(
            config.settings_for("daily/a.md"),
            Settings {
                required: Vec::new(),
                required_tags: Vec::new(),
                tag_values: None,
                kebab_names: false,
                warn_orphans: false,
            }
        );
    }

    #[test]
    fn tags_is_added_to_listed_types_without_a_type_check() {
        for toml in [
            "[frontmatter.types]",
            "[frontmatter.types]\nsource = 'string'",
        ] {
            let config = parse(toml);
            assert_eq!(config.fields["tags"], FieldType::List(Scalar::String));
            assert!(!config.type_checked.contains("tags"), "{toml:?}");
            assert!(!config.fields.contains_key("title"), "{toml:?}");
        }
        let listed = parse("[frontmatter.types]\ntags = 'list( string )'");
        assert!(listed.type_checked.contains("tags"));
    }

    #[test]
    fn field_names_follow_the_query_grammar() {
        for name in ["a", "_", "_a-1", "limit", "제목", "a1-"] {
            let config = parse(&format!("[frontmatter.types]\n'{name}' = 'string'"));
            assert!(config.fields.contains_key(name), "{name:?}");
        }
        for name in ["", "1a", "-a", "a b", "a.b", "fm.a", "a/b", "a١"] {
            let error = error_of(&format!("[frontmatter.types]\n'{name}' = 'string'"));
            assert!(
                error.contains(&format!("line 2: invalid field name `{name}`")),
                "{error}"
            );
        }
    }

    #[test]
    fn field_index_is_the_position_by_name() {
        let config = parse("");
        for (name, index) in [
            ("date", Some(0)),
            ("tags", Some(1)),
            ("title", Some(2)),
            ("Title", None),
            ("source", None),
        ] {
            assert_eq!(config.field_index(name), index, "{name}");
        }
    }

    #[test]
    fn unknown_keys_are_errors_with_their_line() {
        for (toml, key, line) in [
            ("excludes = []", "excludes", 1),
            ("\n[frontmatter]\nrequire = []", "require", 3),
            ("[tags]\nvalue = {}", "value", 2),
            ("[[override]]\npath = 'a'\nexclude = []", "exclude", 3),
            (
                "[[override]]\npath = 'a'\nfrontmatter.types = {}",
                "types",
                3,
            ),
            ("[[override]]\npath = 'a'\ntags.require = []", "require", 3),
            ("[[overrides]]\npath = 'a'", "overrides", 1),
        ] {
            let error = error_of(toml);
            assert!(error.starts_with("fzk.toml: "), "{error}");
            assert!(error.contains(&format!("unknown field `{key}`")), "{error}");
            assert!(error.contains(&format!("line {line}")), "{error}");
        }
    }

    #[test]
    fn invalid_values_are_errors_that_name_the_value_and_line() {
        for (toml, value, line) in [
            ("file_names = 'snake_case'", "snake_case", 1),
            ("orphans = 'error'", "`error`", 1),
            ("[[override]]\npath = 'a'\norphans = 'on'", "`on`", 3),
            ("[tags.values]\ntopic = 'kebab'", "\"kebab\"", 2),
            ("[tags.values]\ntopic = 1", "integer `1`", 2),
            ("[tags.values]\ntopic = { kebab = true }", "map", 2),
            ("[tags.values]\ntopic = [1]", "integer `1`", 2),
            (
                "[[override]]\npath = 'a'\n[override.tags.values]\ntopic = 'all'",
                "\"all\"",
                4,
            ),
            ("[[override]]\norphans = 'off'", "missing field `path`", 1),
            ("exclude = 'README.md'", "README.md", 1),
            ("orphans = ", "string values must be quoted", 1),
            ("orphans = 'off'\norphans = 'warn'", "duplicate key", 2),
            ("[frontmatter.types]\nn = 'int'", "unknown type `int`", 2),
            (
                "[frontmatter.types]\nn = 'list(list(bool))'",
                "cannot contain a list",
                2,
            ),
            (
                "[frontmatter.types]\nd = 'date(\"MM-DD\")'",
                "needs `YYYY`",
                2,
            ),
            (
                "[frontmatter.types]\ntags = 'string'",
                "`tags` must be `list(string)`",
                2,
            ),
            (
                "[frontmatter.types]\ntags = 'list(number)'",
                "`tags` must be `list(string)`",
                2,
            ),
        ] {
            let error = error_of(toml);
            assert!(error.contains(value), "{toml:?} gave {error}");
            assert!(error.contains(&format!("line {line}")), "{error}");
        }
    }

    #[test]
    fn required_fields_must_be_indexed() {
        for (toml, name, line) in [
            ("[frontmatter]\nrequired = ['source']", "source", 2),
            (
                "[frontmatter]\nrequired = [\n  'date',\n  'title',\n]\n[frontmatter.types]\ndate = 'string'",
                "title",
                4,
            ),
            (
                "[[override]]\npath = 'a'\nfrontmatter.required = ['Title']",
                "Title",
                3,
            ),
        ] {
            assert_eq!(
                error_of(toml),
                format!(
                    "fzk.toml: line {line}: required field `{name}` is not in `frontmatter.types`"
                )
            );
        }
        parse("[frontmatter]\nrequired = ['tags']\n[frontmatter.types]");
    }

    #[test]
    fn overrides_apply_in_order_and_replace_only_what_they_name() {
        let config = parse(
            r#"
            orphans = "warn"
            [frontmatter]
            required = ["title"]
            [tags]
            required = ["domain/*"]
            [tags.values]
            domain = ["a"]
            topic = "any"

            [[override]]
            path = "para"
            file_names = "kebab-case"
            orphans = "off"
            frontmatter.required = ["date"]

            [[override]]
            path = "para/areas/"
            orphans = "warn"
            tags.required = []
            tags.values = { area = "kebab-case" }
            "#,
        );

        let top_level = config.settings_for("a.md");
        assert_eq!(top_level.required, ["title"]);
        assert_eq!(top_level.required_tags, ["domain/*"]);
        assert!(top_level.warn_orphans && !top_level.kebab_names);

        let para = config.settings_for("para/a.md");
        assert_eq!(
            para,
            Settings {
                required: strings(&["date"]),
                kebab_names: true,
                warn_orphans: false,
                ..top_level.clone()
            }
        );

        assert_eq!(
            config.settings_for("para/areas/x/a.md"),
            Settings {
                required_tags: Vec::new(),
                tag_values: Some(BTreeMap::from([("area".to_string(), TagRule::Kebab)])),
                warn_orphans: true,
                ..para
            }
        );
    }

    #[test]
    fn override_path_is_a_directory_prefix() {
        for path in ["daily", "daily/"] {
            let config = parse(&format!("[[override]]\npath = '{path}'\norphans = 'warn'"));
            for (note, covered) in [
                ("daily/a.md", true),
                ("daily/2026/a.md", true),
                ("daily-x/a.md", false),
                ("daily.md", false),
                ("daily", false),
                ("a/daily/a.md", false),
                ("Daily/a.md", false),
            ] {
                assert_eq!(
                    config.settings_for(note).warn_orphans,
                    covered,
                    "{path:?} on {note:?}"
                );
            }
        }
    }

    #[test]
    fn paths_that_can_never_match_are_errors() {
        let forms = [
            "", "/", "/a", "./a", "a/./b", ".", "..", "../x", "a/..", "a//b", "a//",
        ];
        let exclude_only = ["a/"];
        for path in forms.into_iter().chain(exclude_only) {
            assert_eq!(
                error_of(&format!("\nexclude = ['{path}']")),
                invalid_path_message(2, "exclude", path)
            );
        }
        for path in forms {
            assert_eq!(
                error_of(&format!("[[override]]\npath = '{path}'")),
                invalid_path_message(2, "override.path", path)
            );
        }
    }

    fn invalid_path_message(line: usize, key: &str, value: &str) -> String {
        format!(
            "fzk.toml: line {line}: invalid `{key}` value `{value}`; paths are relative to the vault root, without a leading `/` or empty, `.`, or `..` components"
        )
    }

    #[test]
    fn relative_paths_are_accepted() {
        let config = parse(
            r#"
            exclude = ["회의록.md", "영역/홈랩/색인.md", ".hidden.md", "a..b/...md"]
            [[override]]
            path = "영역/홈랩/"
            orphans = "warn"
            [[override]]
            path = "일일 기록"
            file_names = "kebab-case"
            "#,
        );

        assert_eq!(config.exclude.len(), 4);
        assert!(config.exclude.contains("영역/홈랩/색인.md"));
        assert!(config.settings_for("영역/홈랩/a.md").warn_orphans);
        assert!(config.settings_for("일일 기록/a.md").kebab_names);
    }

    #[test]
    fn nfd_strings_are_normalized() {
        // "가" in NFD.
        let ga = "\u{1100}\u{1161}";
        let config = parse(&format!(
            r#"
            exclude = ["{ga}.md"]
            [frontmatter]
            required = ["{ga}"]
            [frontmatter.types]
            "{ga}" = 'date("YYYY{ga}")'
            [tags]
            required = ["{ga}/*"]
            [tags.values]
            "{ga}" = ["{ga}"]
            [[override]]
            path = "{ga}/"
            orphans = "warn"
            "#
        ));

        assert!(config.exclude.contains("가.md"));
        assert_eq!(config.fields["가"].to_string(), r#"date("YYYY가")"#);
        assert!(config.type_checked.contains("가"));
        let settings = config.settings_for("가/a.md");
        assert_eq!(settings.required, ["가"]);
        assert_eq!(settings.required_tags, ["가/*"]);
        assert_eq!(
            settings.tag_values,
            Some(BTreeMap::from([(
                "가".to_string(),
                TagRule::Values(strings(&["가"]))
            )]))
        );
        assert!(settings.warn_orphans);
    }

    #[test]
    fn names_that_become_equal_in_nfc_are_errors() {
        let ga = "\u{1100}\u{1161}";
        let fields = format!("[frontmatter.types]\n'가' = 'string'\n'{ga}' = 'string'");
        assert!(error_of(&fields).contains("field `가` is listed twice"));

        let prefixes = format!("[tags.values]\n'가' = 'any'\n'{ga}' = 'any'");
        assert!(error_of(&prefixes).contains("tag prefix `가` is listed twice"));
    }

    #[test]
    fn fingerprint_ignores_layout_order_and_check_settings() {
        let fingerprint = parse(
            "exclude = ['a.md', 'b.md']\n[frontmatter.types]\nx = 'bool'\ny = 'list(string)'",
        )
        .fingerprint();
        let same = parse(
            r#"
            # comment
            file_names = "kebab-case"
            orphans = "warn"
            exclude = [
                "b.md",
                "a.md",
                "a.md",
            ]
            [frontmatter]
            required = ["x"]
            types = { y = "list( string )", x = " bool ", tags = "list(string)" }
            [tags]
            required = ["domain/*"]
            values = { domain = "any" }
            [[override]]
            path = "daily"
            orphans = "off"
            "#,
        );
        assert_eq!(same.fingerprint(), fingerprint);

        assert_eq!(
            parse("").fingerprint(),
            parse(concat!(
                "[frontmatter.types]\n",
                "title = 'string'\ndate = 'date(\"YYYY-MM-DD\")'\ntags = 'list(string)'"
            ))
            .fingerprint()
        );
    }

    #[test]
    fn fingerprint_changes_with_fields_types_and_excluded_files() {
        let fingerprints: Vec<String> = [
            "",
            "exclude = ['a.md']",
            "exclude = ['b.md']",
            "[frontmatter.types]",
            "[frontmatter.types]\nx = 'string'",
            "[frontmatter.types]\ny = 'string'",
            "[frontmatter.types]\nx = 'number'",
            "[frontmatter.types]\nx = 'list(string)'",
            "[frontmatter.types]\nx = 'date(\"YYYY\")'",
            "[frontmatter.types]\nx = 'date(\"YYYY\", \"YYYY-MM\")'",
            "[frontmatter.types]\nx = 'date(\"YYYY-MM\", \"YYYY\")'",
        ]
        .into_iter()
        .map(|toml| parse(toml).fingerprint())
        .collect();

        let distinct: BTreeSet<&String> = fingerprints.iter().collect();
        assert_eq!(distinct.len(), fingerprints.len(), "{fingerprints:#?}");
    }

    #[test]
    fn fingerprint_keeps_strings_with_separators_apart() {
        for (left, right) in [
            (r#"exclude = ['a","b']"#, "exclude = ['a', 'b']"),
            (r#"exclude = ["a\nb"]"#, "exclude = ['a', 'b']"),
            ("exclude = ['a,b']", "exclude = ['a', 'b']"),
            (r#"exclude = ['a\']"#, r#"exclude = ['a\\']"#),
            (r#"exclude = ['],"fields":{}']"#, "exclude = []"),
            (
                "[frontmatter.types]\nx = 'date(\"YYYY\\n\")'",
                "[frontmatter.types]\nx = 'date(\"YYYY\", \"YYYY\")'",
            ),
        ] {
            assert_ne!(
                parse(left).fingerprint(),
                parse(right).fingerprint(),
                "{left:?} and {right:?}"
            );
        }
    }

    /// A new empty directory that is removed on drop, also when a test fails.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = format!("fzk-config-{}-{name}", std::process::id());
            let path = std::env::temp_dir().join(unique);
            fs::create_dir(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_reads_the_file_in_the_root() {
        let root = TempDir::new("read");
        fs::write(root.0.join("fzk.toml"), "exclude = ['a.md']").unwrap();

        let config = Config::load(&root.0).unwrap();

        assert!(config.exclude.contains("a.md"));
    }

    #[test]
    fn load_without_a_file_gives_the_defaults() {
        let root = TempDir::new("missing");

        let config = Config::load(&root.0).unwrap();

        assert_eq!(config.fingerprint(), parse("").fingerprint());
    }

    #[test]
    fn load_reports_a_file_that_cannot_be_read() {
        let root = TempDir::new("unreadable");
        let path = root.0.join("fzk.toml");
        fs::create_dir(&path).unwrap();

        match Config::load(&root.0) {
            Err(Error::Io { path: reported, .. }) => assert_eq!(reported, path),
            other => panic!("{other:?}"),
        }
    }
}
