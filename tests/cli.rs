//! Runs the binary on whole vaults and compares it with what `README.md` promises.

mod common;

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use common::{Outcome, Vault, outcome};

/// The example in `README.md`.
const README_CONFIG: &str = r#"
exclude = ["README.md", "REVIEW_LOG.md"]
file_names = "kebab-case"
orphans = "warn"

[frontmatter]
required = ["title", "date", "tags"]

[frontmatter.types]
title = 'string'
date = 'date("YYYY-MM-DD")'
tags = 'list(string)'
source = 'string'
source_date = 'date("YYYY", "YYYY-MM", "YYYY-MM-DD")'

[tags]
required = ["domain/*"]

[tags.values]
domain = ["personal", "business"]
type = ["decision", "howto", "meeting", "reference", "daily"]
status = ["active", "archived", "superseded"]
project = "kebab-case"
area = "kebab-case"
topic = "kebab-case"

[[override]]
path = "daily/"
orphans = "off"
frontmatter.required = ["date", "tags"]
tags.required = []

[[override]]
path = "zettelkasten/fleeting/"
orphans = "off"
frontmatter.required = ["title", "date"]
tags.required = []

[[override]]
path = "zettelkasten/literature/"
frontmatter.required = ["title", "date", "tags", "source"]
"#;

/// The commands whose output shows the whole index.
const READERS: [&[&str]; 3] = [&["list", "--format", "json"], &["tags"], &["check"]];

fn vault_with(name: &str, files: &[(&str, &str)]) -> Vault {
    let vault = Vault::empty(name);
    for (path, content) in files {
        vault.write(path, content);
    }
    vault
}

fn run(vault: &Vault, args: &[&str]) -> Outcome {
    outcome(vault.command(args).output().unwrap())
}

/// The stdout of a run that must succeed without a word on stderr.
fn stdout_of(vault: &Vault, args: &[&str]) -> String {
    let (code, stdout, stderr) = run(vault, args);
    assert_eq!((code, stderr.as_str()), (0, ""), "{args:?}");
    stdout
}

fn assert_clean(vault: &Vault) {
    let clean = (0, String::new(), String::new());
    assert_eq!(run(vault, &["check"]), clean);
}

fn query(vault: &Vault, query: &str) -> Vec<String> {
    let stdout = stdout_of(vault, &["list", "--query", query]);
    stdout.lines().map(str::to_string).collect()
}

/// The file names without `.md` that a query prints, in order and separated by spaces.
fn names(vault: &Vault, text: &str) -> String {
    let stem = |path: &String| {
        let name = path.rsplit('/').next().unwrap();
        name.strip_suffix(".md").unwrap().to_string()
    };
    let names: Vec<String> = query(vault, text).iter().map(stem).collect();
    names.join(" ")
}

fn assert_names(vault: &Vault, cases: &[(&str, &str)]) {
    for (text, expected) in cases {
        assert_eq!(names(vault, text), *expected, "{text}");
    }
}

fn assert_failure(vault: &Vault, args: &[&str]) -> String {
    let (code, stdout, stderr) = run(vault, args);
    assert_eq!((code, stdout.as_str()), (2, ""), "{args:?}: {stderr}");
    assert!(stderr.starts_with("error: "), "{args:?}: {stderr}");
    stderr
}

/// The location, such as `a.md:3` or `a.md`, and the rule of each finding.
fn findings(vault: &Vault) -> Vec<(String, String)> {
    let (code, stdout, stderr) = run(vault, &["check"]);
    assert_ne!(code, 2, "{stderr}");
    let parse = |line: &str| {
        let (location, rest) = line.split_once(": ").unwrap();
        let rule = rest.split_once('[').unwrap().1.split_once(']').unwrap().0;
        (location.to_string(), rule.to_string())
    };
    stdout.lines().map(parse).collect()
}

fn assert_findings(vault: &Vault, expected: &[(&str, &str)]) {
    let expected: Vec<(String, String)> = expected
        .iter()
        .map(|(location, rule)| (location.to_string(), rule.to_string()))
        .collect();
    assert_eq!(findings(vault), expected);
}

fn nfd(text: &str) -> String {
    text.nfd().collect()
}

fn set_modified(vault: &Vault, path: &str, time: SystemTime) {
    let file = File::options()
        .write(true)
        .open(vault.0.join(path))
        .unwrap();
    file.set_modified(time).unwrap();
}

/// Writes a file that looks as if it had last been edited long ago, each time at another
/// second. A file edited just now is always read again, which would hide mistakes in the
/// detection of changes.
fn write_settled(vault: &Vault, path: &str, content: &str) {
    static EDITS: AtomicU64 = AtomicU64::new(0);
    let edit = EDITS.fetch_add(1, Ordering::Relaxed);
    vault.write(path, content);
    let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + edit);
    set_modified(vault, path, time);
}

/// The paths of all files that are not hidden, spelled as on disk and sorted.
fn paths_on_disk(vault: &Vault) -> Vec<String> {
    fn collect(root: &Path, dir: &Path, paths: &mut Vec<String>) {
        for item in fs::read_dir(dir).unwrap() {
            let path = item.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
            if path.file_name().unwrap().as_encoded_bytes()[0] == b'.' {
                continue;
            } else if path.is_dir() {
                collect(root, &path, paths);
            } else {
                paths.push(relative.to_string());
            }
        }
    }
    let mut paths = Vec::new();
    collect(&vault.0, &vault.0, &mut paths);
    paths.sort();
    paths
}

fn read_all(vault: &Vault) -> Vec<Outcome> {
    READERS.iter().map(|args| run(vault, args)).collect()
}

/// Compares the index, which has seen every change so far, with a new one. The old index
/// stays in place for the next change.
fn assert_matches_fresh_index(vault: &Vault, change: &str) {
    let updated = read_all(vault);
    let (index, kept) = (vault.0.join(".fzk"), vault.0.join(".fzk-kept"));
    fs::rename(&index, &kept).unwrap();
    let (code, _, stderr) = run(vault, &["index", "--force"]);
    assert_eq!(code, 0, "{change}: {stderr}");
    let fresh = read_all(vault);
    fs::remove_dir_all(&index).unwrap();
    fs::rename(&kept, &index).unwrap();
    for ((args, updated), fresh) in READERS.iter().zip(updated).zip(fresh) {
        assert_ne!(fresh.0, 2, "{change}: {args:?}: {fresh:?}");
        assert_eq!(updated, fresh, "{change}: {args:?}");
    }
}

#[test]
fn clean_vault_with_the_readme_config_has_no_findings() {
    let note = |fields: &str, body: &str| format!("---\n{fields}\n---\n{body}\n");
    let vault = Vault::empty("clean-readme");
    for (path, content) in [
        ("fzk.toml", README_CONFIG.to_string()),
        (
            "README.md",
            "[Log](REVIEW_LOG.md) and [[vpc-peering]]\n".to_string(),
        ),
        ("REVIEW_LOG.md", "[Readme](./README.md)\n".to_string()),
        (".obsidian/Hidden_Note.md", "[[missing]]\n".to_string()),
        ("assets/diagram.png", String::new()),
        (
            "daily/2026-12-22.md",
            note("date: 2026-12-22\ntags: [type/daily]", ""),
        ),
        (
            "daily/2026-12-23.md",
            note("date: 2026-12-23\ntags: []", ""),
        ),
        (
            "zettelkasten/fleeting/quick-idea.md",
            note("title: Quick idea\ndate: 2026-12-22", ""),
        ),
        (
            "zettelkasten/literature/tcp-illustrated.md",
            note(
                "title: TCP/IP Illustrated\ndate: 2026-12-22\ntags: [domain/personal, type/reference]\nsource: https://example.com/tcp\nsource_date: 1994",
                "See [[vpc-peering|peering]].",
            ),
        ),
        (
            "zettelkasten/permanent/vpc-peering.md",
            note(
                "title: 1984\ndate: \"2026-12-22\"\ntags:\n  - domain/business\n  - topic/infra/aws\nsource_date: 2017-03",
                "![[diagram.png]] ![d](../../assets/diagram.png) [[인덱싱-성능#결과]]",
            ),
        ),
        (
            "zettelkasten/permanent/인덱싱-성능.md",
            note(
                "title: 인덱싱 성능\ndate: 2026-12-22\ntags: [domain/personal, topic/한글]",
                "`[[missing]]`",
            ),
        ),
        (
            "para/projects/fzk-cli/fzk-cli.md",
            note(
                "title: fzk\ndate: 2026-12-22\ntags: [domain/personal, project/fzk-cli, status/active, type/decision]",
                "[[homelab]]",
            ),
        ),
        (
            "para/areas/homelab/homelab.md",
            note(
                "title: Homelab\ndate: 2026-12-22\ntags: [domain/personal, area/homelab, type/howto]",
                "",
            ),
        ),
        (
            "para/resources/nix.md",
            note(
                "title: Nix\ndate: 2026-12-22\ntags: [domain/personal, topic/nix]",
                "[fzk](../projects/fzk-cli/fzk-cli.md) [[old-meeting]]",
            ),
        ),
        (
            "para/archives/old-meeting.md",
            note(
                "title: Meeting\ndate: 2020-02-29\ntags: [domain/business, type/meeting, status/superseded]",
                "",
            ),
        ),
    ] {
        vault.write(path, &content);
    }
    assert_clean(&vault);
    assert_eq!(query(&vault, "").len(), 10);
}

#[test]
fn clean_vault_with_another_config_has_no_findings() {
    let vault = vault_with(
        "clean-other",
        &[
            (
                "fzk.toml",
                r#"
file_names = "off"
orphans = "off"
frontmatter.required = ["name", "rating", "done", "days"]

[frontmatter.types]
name = 'string'
rating = 'number'
done = 'bool'
days = 'list(date("DD.MM.YYYY"))'

[tags.values]
mood = "any"
"#,
            ),
            (
                "Reading List/My Book.md",
                "---\nname: Book\nrating: 4.5\ndone: false\ndays: [24.12.2026]\ntags: [mood/Very Happy]\nother: {a: [1]}\n---\n",
            ),
        ],
    );
    assert_clean(&vault);
}

#[test]
fn vault_without_config_has_only_the_rules_that_always_apply() {
    let vault = vault_with(
        "no-config",
        &[
            (".git/HEAD", ""),
            ("My Note.md", "---\ndate: someday\ntags: Any Tag\n---\n"),
            ("empty.md", ""),
            (
                "typed.md",
                "---\ntitle: T\ndate: 2026-12-01\ntags: [Go]\n---\n",
            ),
        ],
    );
    assert_clean(&vault);
    assert_names(
        &vault,
        &[
            ("", "My Note empty typed"),
            ("exists(fm.date) or exists(fm.tags)", "typed"),
            (
                "fm.title = 'T' and fm.date = '2026-12-01' and fm.tags has 'Go'",
                "typed",
            ),
        ],
    );
    assert_failure(&vault, &["list", "--query", "exists(fm.source)"]);

    vault.write("sub/empty.md", "---\ntitle: [\n---\n[[missing]]\n");
    let rules: BTreeSet<String> = findings(&vault).into_iter().map(|(_, rule)| rule).collect();
    let always = ["broken-link", "duplicate-name", "syntax"];
    assert_eq!(rules, always.map(str::to_string).into());
}

#[test]
fn broken_vault_reports_every_rule() {
    let hub = "---\ntitle: Hub\ndate: 2026-12-01\ntags: [domain/personal]\n---\n";
    let linked = format!("{hub}[[hub]]\n");
    let vault = vault_with(
        "broken",
        &[
            ("fzk.toml", README_CONFIG),
            ("README.md", "[gone](gone.md)\n"),
            ("daily/Bad_Day.md", "---\ndate: 2026-02-30\n---\n"),
            (
                "para/areas/broken-links.md",
                &format!(
                    "{linked}[[no-such-note|text]]\n![[no-such-image.png]]\n[a](../no-such-file.md) ![b](no-such-picture.png)\n"
                ),
            ),
            ("para/areas/twin.md", &linked),
            ("para/projects/twin.md", &linked),
            ("zettelkasten/literature/no-source.md", &linked),
            (
                "zettelkasten/permanent/bad-tags.md",
                "---\ntitle: T\ndate: 2026-12-01\ntags: [topic/Bad_Case, mood/happy, status/open, project]\n---\n[[hub]]\n",
            ),
            (
                "zettelkasten/permanent/bad-yaml.md",
                "---\ntitle: T\ndate: [2026-12-01\n---\n[[hub]]\n",
            ),
            ("zettelkasten/permanent/hub.md", hub),
            (
                "zettelkasten/permanent/lonely.md",
                "---\ndate: 2026-12-01\ntags: [domain/personal]\n---\n",
            ),
            (
                "zettelkasten/permanent/wrong-types.md",
                "---\ntitle: [T]\ndate: 22/12/2026\ntags: domain/personal\nsource: \"\"\nsource_date: 2026-13\n---\n[[hub]]\n",
            ),
        ],
    );
    let expected = "\
README.md:1: error[broken-link]: no note or attachment at `gone.md`
daily/Bad_Day.md:2: error[frontmatter-type]: `date`: expected a real calendar date
daily/Bad_Day.md: error[file-name]: file name `Bad_Day.md` is not kebab-case
daily/Bad_Day.md: error[frontmatter-required]: missing required field `tags`
para/areas/broken-links.md:7: error[broken-link]: no note or attachment is named `no-such-note`
para/areas/broken-links.md:8: error[broken-link]: no note or attachment is named `no-such-image.png`
para/areas/broken-links.md:9: error[broken-link]: no note or attachment at `para/areas/no-such-picture.png`
para/areas/broken-links.md:9: error[broken-link]: no note or attachment at `para/no-such-file.md`
para/areas/twin.md: error[duplicate-name]: same file name as `para/projects/twin.md`
para/projects/twin.md: error[duplicate-name]: same file name as `para/areas/twin.md`
zettelkasten/literature/no-source.md: error[frontmatter-required]: missing required field `source`
zettelkasten/permanent/bad-tags.md: error[tag-required]: no tag matches `domain/*`
zettelkasten/permanent/bad-tags.md: error[tag-value]: tag `mood/happy`: prefix `mood` is not allowed; allowed prefixes: `area`, `domain`, `project`, `status`, `topic`, `type`
zettelkasten/permanent/bad-tags.md: error[tag-value]: tag `project`: `project/` takes a kebab-case value
zettelkasten/permanent/bad-tags.md: error[tag-value]: tag `status/open`: `status/` takes one of `active`, `archived`, `superseded`
zettelkasten/permanent/bad-tags.md: error[tag-value]: tag `topic/Bad_Case`: `topic/` takes a kebab-case value
zettelkasten/permanent/bad-yaml.md:4: error[syntax]: invalid YAML: while parsing a flow sequence, expected ',' or ']'
zettelkasten/permanent/lonely.md: error[frontmatter-required]: missing required field `title`
zettelkasten/permanent/lonely.md: warning[orphan]: no links to or from other notes
zettelkasten/permanent/wrong-types.md:2: error[frontmatter-type]: `title`: expected a single value, not a list
zettelkasten/permanent/wrong-types.md:3: error[frontmatter-type]: `date`: expected a date as \"YYYY-MM-DD\"
zettelkasten/permanent/wrong-types.md:4: error[frontmatter-type]: `tags`: expected a list, not a single value
zettelkasten/permanent/wrong-types.md:5: error[frontmatter-type]: `source`: expected text that is not empty
zettelkasten/permanent/wrong-types.md:6: error[frontmatter-type]: `source_date`: expected a real calendar date
";
    assert_eq!(
        run(&vault, &["check"]),
        (
            1,
            expected.to_string(),
            "23 errors, 1 warning\n".to_string()
        )
    );
}

/// `wrong` has only values of the wrong type, and `epsilon` has no frontmatter.
fn vault_for_queries(name: &str) -> Vault {
    vault_with(
        name,
        &[
            (
                "fzk.toml",
                r#"
[frontmatter.types]
title = 'string'
count = 'number'
done = 'bool'
date = 'date("YYYY-MM-DD")'
when = 'date("YYYY", "YYYY-MM", "YYYY-MM-DD")'
scores = 'list(number)'
flags = 'list(bool)'
days = 'list(date("YYYY-MM-DD"))'
"#,
            ),
            (
                "para/alpha.md",
                "---\ntitle: Alpha\ncount: 1\ndone: true\ndate: 2026-11-30\nwhen: 2017\ntags: [topic/go, status/archived]\nscores: [1, 2.5]\nflags: [true]\ndays: [2026-01-01]\n---\n[[beta]] [[missing]]\n",
            ),
            (
                "para/beta.md",
                "---\ntitle: It's\ncount: 2.5\ndone: false\ndate: 2026-12-01\nwhen: 2017-01-01\ntags: [topic/infra/aws, topic/go/std]\n---\n[g](../zettel/gamma.md)\n",
            ),
            (
                "zettel/delta.md",
                "---\ntitle: Alphabet\ntags: []\n---\n[[delta]]\n",
            ),
            ("zettel/epsilon.md", "`[[beta]]` [[missing]]\n"),
            (
                "zettel/gamma.md",
                "---\ntitle: a*b\ncount: -3\ndate: 2026-12-24\nwhen: 2017-03\ntags: [topic/nix]\n---\n",
            ),
            (
                "zettel/wrong.md",
                "---\ntitle: [Alpha]\ncount: many\ndone: yes\ndate: 2026-13-01\nwhen: 17\ntags: topic/go\n---\n",
            ),
        ],
    )
}

#[test]
fn queries_select_and_sort_notes() {
    let vault = vault_for_queries("queries");
    assert_names(
        &vault,
        &[
            ("", "alpha beta delta epsilon gamma wrong"),
            // Comparisons.
            ("fm.count = 1", "alpha"),
            ("fm.count = 1.0", "alpha"),
            ("fm.count != 1", "beta gamma"),
            ("fm.count < 1", "gamma"),
            ("fm.count <= 1", "alpha gamma"),
            ("fm.count > 1", "beta"),
            ("fm.count >= 1", "alpha beta"),
            ("fm.count = -3", "gamma"),
            ("fm.done = true", "alpha"),
            ("fm.done != true", "beta"),
            ("fm.done in (true, false)", "alpha beta"),
            ("fm.title = 'It''s'", "beta"),
            ("fm.title in ('It''s', 'Alpha')", "alpha beta"),
            ("fm.count in (1, 2.5)", "alpha beta"),
            ("path = 'para/alpha.md'", "alpha"),
            ("path in ('para/alpha.md', 'alpha.md')", "alpha"),
            // Missing fields.
            ("not fm.count = 1", "beta delta epsilon gamma wrong"),
            ("not fm.count != 1", "alpha delta epsilon wrong"),
            ("not fm.count in (1, 2.5)", "delta epsilon gamma wrong"),
            ("not fm.title like 'Alpha*'", "beta epsilon gamma wrong"),
            ("not fm.tags has 'topic/*'", "delta epsilon wrong"),
            (
                "not date_format(fm.when, 'MM') = '01'",
                "alpha delta epsilon gamma wrong",
            ),
            // Patterns.
            ("fm.title like 'Alpha*'", "alpha delta"),
            ("fm.title like '*pha*t'", "delta"),
            ("fm.title like 'Alpha'", "alpha"),
            ("fm.title = 'a*b'", "gamma"),
            ("fm.title = 'Alpha*'", ""),
            ("fm.title in ('Alpha*', 'a*b')", "gamma"),
            ("fm.title like '?lpha'", ""),
            ("fm.title like '[A]lpha'", ""),
            ("fm.title like '%lpha'", ""),
            ("path like 'para/*'", "alpha beta"),
            ("path like '*a.md'", "alpha beta delta gamma"),
            // Lists.
            ("fm.tags has 'topic/go'", "alpha"),
            ("fm.tags has 'topic/go*'", "alpha beta"),
            ("fm.tags has any ('topic/nix', 'topic/go/*')", "beta gamma"),
            ("fm.tags has all ('topic/*', 'status/archived')", "alpha"),
            ("fm.tags has all ('topic/go', 'topic/nix')", ""),
            ("fm.scores has 2.5", "alpha"),
            ("fm.scores has any (7, 1)", "alpha"),
            ("fm.flags has true", "alpha"),
            ("fm.days has '2026-01-01'", "alpha"),
            // Presence.
            ("exists(fm.count)", "alpha beta gamma"),
            ("exists(fm.tags)", "alpha beta delta gamma"),
            ("not exists(fm.title)", "epsilon wrong"),
            // Dates.
            ("fm.date = '2026-12-01'", "beta"),
            ("fm.date > '2026-12-01'", "gamma"),
            ("fm.date in ('2026-11-30', '2026-12-24')", "alpha gamma"),
            ("fm.when < '2017-01-01'", "alpha"),
            ("fm.when = '2017-01-01'", "beta"),
            ("date_format(fm.date, 'YYYY-MM') = '2026-12'", "beta gamma"),
            ("date_format(fm.date, 'YYYY-MM') != '2026-12'", "alpha"),
            (
                "date_format(fm.date, 'YYYY-MM') >= '2026-11'",
                "alpha beta gamma",
            ),
            ("date_format(fm.date, 'DD/MM/YYYY') = '24/12/2026'", "gamma"),
            ("date_format(fm.date, 'MM') in ('10', '11')", "alpha"),
            (
                "date_format(fm.date, 'YYYY') like '20*'",
                "alpha beta gamma",
            ),
            ("date_format(fm.when, 'YYYY') = '2017'", "alpha beta gamma"),
            ("date_format(fm.when, 'YYYY-MM') like '*'", "beta gamma"),
            ("date_format(fm.when, 'DD') like '*'", "beta"),
            // Links.
            ("links_to('beta')", "alpha"),
            ("links_to('missing')", "alpha epsilon"),
            ("links_to('gamma')", ""),
            ("linked_by('alpha')", "beta"),
            ("linked_by('beta')", ""),
            ("orphan()", "delta epsilon gamma wrong"),
            ("broken_links()", "alpha epsilon"),
            // Precedence and letter case.
            ("fm.count = 1 or fm.count = 2.5 and fm.done = true", "alpha"),
            (
                "(fm.count = -3 or fm.count = 2.5) and fm.done = false",
                "beta",
            ),
            (
                "fm.count = -3 or fm.count = 2.5 and fm.done = true",
                "gamma",
            ),
            ("not fm.count = 1 and fm.count > 0", "beta"),
            (
                "not (fm.count = 1 or fm.count > 0)",
                "delta epsilon gamma wrong",
            ),
            (
                "NOT Exists(fm.title) AND Orphan() Order By path DESC Limit 1",
                "wrong",
            ),
            ("fm.tags HAS ANY ('topic/go') OR fm.done = TRUE", "alpha"),
            ("Date_Format(fm.date, 'MM') IN ('11')", "alpha"),
            // Order and limit.
            ("order by fm.count", "gamma alpha beta delta epsilon wrong"),
            (
                "order by fm.count desc",
                "beta alpha gamma delta epsilon wrong",
            ),
            (
                "order by fm.when asc",
                "alpha beta gamma delta epsilon wrong",
            ),
            ("order by fm.when desc limit 2", "gamma beta"),
            (
                "order by fm.done, fm.count desc",
                "beta alpha gamma delta epsilon wrong",
            ),
            ("limit 2", "alpha beta"),
            ("limit 0", ""),
            ("exists(fm.count) order by path desc limit 2", "gamma beta"),
        ],
    );
}

#[test]
fn invalid_queries_fail() {
    let vault = vault_for_queries("invalid-queries");
    for text in [
        // The order of the parts, and `by`.
        "limit 1 order by path",
        "order path",
        "order by path fm.count = 1",
        "limit -1",
        "limit",
        "fm.count = ",
        "(fm.count = 1",
        "fm.count = 1 fm.count = 2",
        // Quotes.
        "fm.title = Alpha",
        "fm.title = \"Alpha\"",
        "fm.title = 'It's'",
        "fm.count = '1'",
        "fm.title = 1",
        "fm.done = 'true'",
        "fm.date = 2026-12-01",
        // Dates that are not full or not real.
        "fm.date = '2026-12'",
        "fm.when = '2017'",
        "fm.date > '2026-02-30'",
        "fm.days has '2026'",
        "date_format(fm.date, 'x') = '1'",
        "date_format(fm.title, 'YYYY') = '1'",
        // Operators on other types.
        "fm.tags = 'a'",
        "fm.tags like 'a'",
        "fm.title has 'a'",
        "fm.count like '1*'",
        "order by fm.tags",
        // Unknown names.
        "fm.unknown = 'a'",
        "exists(fm.unknown)",
        "order by fm.unknown",
        "title = 'Alpha'",
        "links_to('nobody')",
        "linked_by('nobody')",
        "linked_by('missing')",
        "unknown()",
    ] {
        assert_failure(&vault, &["list", "--query", text]);
    }
}

#[test]
fn links_resolve_as_documented() {
    let cases: [(&str, &[u32]); 35] = [
        ("[[target]]", &[]),
        ("[[target|text]]", &[]),
        ("[[target#heading]]", &[]),
        ("[[target#heading|text]]", &[]),
        ("[[other/folder/target]]", &[]),
        ("[[target.md]]", &[]),
        ("[[#heading]]", &[]),
        ("[[README]]", &[]),
        ("![[target]]", &[]),
        ("![[picture.png]]", &[]),
        ("[[missing]]", &[1]),
        ("[[missing|text]]", &[1]),
        ("[[missing#heading]]", &[1]),
        ("![[missing]]", &[1]),
        ("![[missing.png]]", &[1]),
        ("text\r\n\r\n- [[missing]]\r\n", &[3]),
        ("| a |\n|---|\n| [[target\\|t]] [[missing\\|t]] |", &[3]),
        // Code.
        ("`[[missing]]` ``[x](missing.md)``", &[]),
        ("```\n[[missing]]\n```", &[]),
        ("~~~md\n![[missing.png]]\n~~~", &[]),
        ("- item\n\n  ```\n  [[missing]]\n  ```\n  [[missing]]", &[6]),
        ("    [[missing]]", &[]),
        ("```\n[[missing]]", &[]),
        // Markdown links.
        ("[t](../notes/target.md)", &[]),
        ("[t](../notes/target.md#heading)", &[]),
        ("[t](../notes/with%20space.md)", &[]),
        ("[t](<../notes/with space.md>)", &[]),
        ("![t](../files/picture.png)", &[]),
        ("[t](https://example.com/missing.md)", &[]),
        ("![t](https://example.com/missing.png)", &[]),
        ("[t](missing.pdf)", &[]),
        ("[t](target.md)", &[1]),
        ("[t](missing.md)", &[1]),
        ("![t](missing.png)", &[1]),
        ("[t][ref]\n\n[ref]: missing.md", &[1]),
    ];
    let vault = vault_with(
        "links",
        &[
            ("fzk.toml", "exclude = ['README.md']"),
            (
                "README.md",
                "[[missing]]\n\n[t](missing.md) [t](notes/target.md)\n",
            ),
            ("notes/target.md", ""),
            ("notes/with space.md", ""),
            ("files/picture.png", ""),
        ],
    );
    let mut expected = vec!["README.md:1".to_string(), "README.md:3".to_string()];
    for (i, (body, lines)) in cases.iter().enumerate() {
        let path = format!("cases/case-{i:02}.md");
        vault.write(&path, body);
        expected.extend(lines.iter().map(|line| format!("{path}:{line}")));
    }
    let (locations, rules): (Vec<_>, BTreeSet<_>) = findings(&vault).into_iter().unzip();
    assert_eq!(locations, expected);
    assert_eq!(rules, ["broken-link".to_string()].into());

    assert_names(
        &vault,
        &[
            (
                "links_to('target')",
                "case-00 case-01 case-02 case-03 case-04 case-05 case-08 case-16",
            ),
            ("path like 'notes/*' and orphan()", "with space"),
            // An excluded file is not a note, so its links do not make one.
            ("path like 'cases/*' and linked_by('target')", ""),
            ("path = 'README.md'", ""),
        ],
    );
    assert_failure(&vault, &["list", "--query", "linked_by('README')"]);
}

#[test]
fn frontmatter_types_accept_the_documented_values() {
    let types: [(&str, &[&str], &[&str]); 9] = [
        (
            "string",
            &["Text", "1984", "'1'", "true", "2026-12-01", "한글"],
            &["\"\"", "[a]", "{a: b}"],
        ),
        ("number", &["1", "-2", "2.5", "0"], &["one", "[1]", "1.2.3"]),
        ("bool", &["true", "false"], &["yes", "1", "maybe"]),
        (
            r#"date("YYYY-MM-DD")"#,
            &["2026-12-01", "\"2026-12-01\"", "2024-02-29"],
            &[
                "2026-02-29",
                "2026-13-01",
                "2026-12",
                "2026-1-1",
                "2026-12-01 10:00",
            ],
        ),
        (
            r#"date("YYYY", "YYYY-MM", "YYYY-MM-DD")"#,
            &["2017", "2017-03", "2017-03-31"],
            &["17", "2017-00", "2017-04-31", "20170331"],
        ),
        (
            r#"date("DD.MM.YYYY")"#,
            &["24.12.2026"],
            &["2026-12-24", "12.24.2026"],
        ),
        (
            "list(string)",
            &["[a, b]", "[]", "\n  - a\n  - b", "[1984, true]"],
            &["a", "[a, [b]]", "[a, \"\"]", "{a: b}"],
        ),
        ("list(number)", &["[1, 2.5]"], &["[1, x]", "1"]),
        (r#"list(date("YYYY"))"#, &["[2017]"], &["[17]"]),
    ];
    let mut config = "[frontmatter.types]\n".to_string();
    for (i, (name, ..)) in types.iter().enumerate() {
        config.push_str(&format!("f{i} = '{name}'\n"));
    }
    let vault = vault_with("types", &[("fzk.toml", &config)]);

    let mut invalid = Vec::new();
    let mut valid = Vec::new();
    for (i, (_, accepted, rejected)) in types.iter().enumerate() {
        for (j, value) in accepted.iter().enumerate() {
            let path = format!("f{i}-good-{j}.md");
            vault.write(&path, &format!("---\nf{i}: {value}\n---\n"));
            valid.push(path);
        }
        for (j, value) in rejected.iter().enumerate() {
            let path = format!("f{i}-bad-{j}.md");
            vault.write(&path, &format!("---\nf{i}: {value}\n---\n"));
            invalid.push(format!("{path}:2"));
        }
        // A missing value passes.
        vault.write(&format!("f{i}-missing.md"), &format!("---\nf{i}:\n---\n"));
    }
    let (locations, rules): (Vec<_>, BTreeSet<_>) = findings(&vault).into_iter().unzip();
    assert_eq!(locations, invalid);
    assert_eq!(rules, ["frontmatter-type".to_string()].into());

    let any_field: Vec<String> = (0..types.len())
        .map(|i| format!("exists(fm.f{i})"))
        .collect();
    assert_eq!(query(&vault, &any_field.join(" or ")), valid);
}

#[test]
fn invalid_yaml_is_reported() {
    let vault = vault_with("yaml", &[("fzk.toml", "")]);
    for (yaml, line) in [
        ("title: \"a\" b", 2),
        ("title: @a", 2),
        ("title: a: b", 2),
        ("title: a\ntitle: b", 3),
        ("title: a\n  date: b", 3),
        ("- title", 2),
        ("title", 2),
        ("other: ]", 2),
    ] {
        vault.write("a.md", &format!("---\n{yaml}\n---\n"));
        assert_findings(&vault, &[(&format!("a.md:{line}"), "syntax")]);
        assert_eq!(query(&vault, "exists(fm.title)"), [""; 0], "{yaml}");
    }
}

#[test]
fn json_has_the_valid_indexed_fields() {
    let vault = vault_with(
        "json",
        &[
            (
                "fzk.toml",
                "[frontmatter.types]\nn = 'number'\nb = 'bool'\nd = 'date(\"DD.MM.YYYY\")'\ns = 'string'\nw = 'number'\n",
            ),
            (
                "a \"b\".md",
                "---\ntags: [x, x]\nn: 2.5\nb: true\nd: 24.12.2026\ns: \"a\\\"\\n<b>\"\nw: wrong\nother: 1\n---\n",
            ),
            ("empty.md", ""),
        ],
    );
    let stdout = stdout_of(&vault, &["list", "--format", "json"]);
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        json!([
            {
                "path": "a \"b\".md",
                "fm": {"tags": ["x", "x"], "n": 2.5, "b": true, "d": "24.12.2026", "s": "a\"\n<b>"},
            },
            {"path": "empty.md", "fm": {}},
        ])
    );
    assert_eq!(stdout_of(&vault, &["tags"]), "x\t1\n");
}

#[test]
fn invalid_config_fails() {
    let vault = vault_with("invalid-config", &[("note.md", "")]);
    for config in [
        "unknown = 1",
        "frontmatter.unknown = 1",
        "tags.unknown = 1",
        "not toml",
        "file_names = 'snake_case'",
        "orphans = 'error'",
        "exclude = ['/a.md']",
        "exclude = ['./a.md']",
        "frontmatter.required = ['source']",
        "frontmatter.required = ['title']\nfrontmatter.types.date = 'date(\"YYYY\")'",
        "frontmatter.types.a = 'text'",
        "frontmatter.types.a = 'date'",
        "frontmatter.types.a = 'list(list(string))'",
        "tags.values.a = 'kebab'",
        "[[override]]\norphans = 'off'",
        "[[override]]\npath = '/daily/'",
        "[[override]]\npath = './daily/'",
        "[[override]]\npath = 'daily/'\nunknown = 1",
        "[[override]]\npath = 'daily/'\nexclude = []",
        "[[override]]\npath = 'daily/'\nfrontmatter.types.a = 'string'",
        "[[override]]\npath = 'daily/'\nfrontmatter.required = ['source']",
    ] {
        vault.write("fzk.toml", config);
        let stderr = assert_failure(&vault, &["check"]);
        assert!(stderr.contains("fzk.toml"), "{config}: {stderr}");
    }
    for command in ["index", "list", "tags"] {
        assert_failure(&vault, &[command]);
    }
}

#[test]
fn overrides_apply_in_order() {
    let vault = vault_with(
        "overrides",
        &[
            (
                "fzk.toml",
                r#"
file_names = "kebab-case"
orphans = "warn"
frontmatter.required = ["title"]
tags.required = ["a/*"]
tags.values.a = "any"

[[override]]
path = "x/"
orphans = "off"
frontmatter.required = []

[[override]]
path = "x/y"
frontmatter.required = ["date"]
tags.required = []

[[override]]
path = "x/"
file_names = "off"
tags.values.b = "any"

[[override]]
path = "x/y/z/"
orphans = "warn"
"#,
            ),
            ("Root_1.md", ""),
            ("x/In_2.md", "---\ntags: [a/1]\n---\n"),
            ("x/y/In_3.md", "---\ntags: [b/1]\n---\n"),
            ("x/y/z/In_4.md", "---\ndate: 2026-12-01\n---\n"),
            ("xx/out-5.md", "---\ntitle: T\ntags: [a/1]\n---\n"),
        ],
    );
    assert_findings(
        &vault,
        &[
            ("Root_1.md", "file-name"),
            ("Root_1.md", "frontmatter-required"),
            ("Root_1.md", "orphan"),
            ("Root_1.md", "tag-required"),
            ("x/In_2.md", "tag-value"),
            ("x/y/In_3.md", "frontmatter-required"),
            ("x/y/z/In_4.md", "orphan"),
            ("xx/out-5.md", "orphan"),
        ],
    );
}

#[test]
fn names_and_tags_follow_their_rules() {
    let good_names = ["a", "a-b", "a1-2b", "2026-12-22", "인덱싱-성능"];
    let bad_names = ["Upper", "a_b", "a--b", "-a", "a-", "a b", "a.b", "É"];
    let vault = vault_with(
        "names",
        &[(
            "fzk.toml",
            "file_names = 'kebab-case'\n[tags.values]\nlist = ['one', 'two']\nkebab = 'kebab-case'\nany = 'any'\n",
        )],
    );
    for name in good_names.iter().chain(&bad_names) {
        vault.write(&format!("{name}.md"), "");
    }
    let mut expected: Vec<(String, String)> = bad_names
        .iter()
        .map(|name| (format!("{name}.md"), "file-name".to_string()))
        .collect();
    expected.sort();
    assert_eq!(findings(&vault), expected);

    for name in bad_names {
        fs::remove_file(vault.0.join(format!("{name}.md"))).unwrap();
    }
    for (tag, is_allowed) in [
        ("list/one", true),
        ("list/three", false),
        ("list/one/more", false),
        ("list", false),
        ("kebab/a-b", true),
        ("kebab/a-b/한글/3", true),
        ("kebab/a/B", false),
        ("kebab/a//b", false),
        ("kebab/a_b", false),
        ("any/Thing At_All/x", true),
        ("other/one", false),
        ("other", false),
    ] {
        vault.write("a.md", &format!("---\ntags: [{tag}]\n---\n"));
        let expected: &[(&str, &str)] = if is_allowed {
            &[]
        } else {
            &[("a.md", "tag-value")]
        };
        assert_findings(&vault, expected);
    }
}

#[test]
fn walk_and_root_follow_the_rules() {
    let vault = vault_with(
        "walk",
        &[
            (".git/HEAD", ""),
            (".gitignore", "ignored.md\n"),
            (".hidden/a.md", "[[missing]]\n"),
            (".hidden.md", "[[missing]]\n"),
            ("ignored.md", ""),
            ("sub/fzk.toml", ""),
            ("sub/note.md", ""),
            ("sub/repo/.git", ""),
            ("sub/repo/inner.md", ""),
        ],
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("note.md", vault.0.join("sub/link.md")).unwrap();
        std::os::unix::fs::symlink("sub", vault.0.join("linked")).unwrap();
    }
    for (cwd, expected) in [
        ("", "ignored.md\nsub/note.md\nsub/repo/inner.md\n"),
        ("sub", "note.md\nrepo/inner.md\n"),
        // `fzk.toml` wins over a nearer `.git`.
        ("sub/repo", "note.md\nrepo/inner.md\n"),
    ] {
        let mut command = vault.command(&["list"]);
        command.current_dir(vault.0.join(cwd));
        let expected = (0, expected.to_string(), String::new());
        assert_eq!(outcome(command.output().unwrap()), expected, "{cwd}");
    }
    for root in ["", "sub"] {
        let index = vault.0.join(root).join(".fzk");
        assert!(index.join("index.db").is_file());
        assert_eq!(fs::read_to_string(index.join(".gitignore")).unwrap(), "*\n");
    }
    let outside = vault.command(&["list"]).current_dir("/").output().unwrap();
    assert_eq!(outcome(outside).0, 2);
}

#[test]
fn vault_dir_can_be_named() {
    let outside = Vault::empty("named-outside");
    let one = vault_with("named-one", &[("fzk.toml", ""), ("sub/one.md", "")]);
    let two = vault_with("named-two", &[("fzk.toml", ""), ("two.md", "")]);
    let git = vault_with("named-git", &[(".git/HEAD", ""), ("git.md", "")]);
    let one_dir = one.0.to_str().unwrap();
    let relative = format!("../{}", one.0.file_name().unwrap().to_str().unwrap());

    let cases: [(&Vault, &[&str], &str); 5] = [
        (&outside, &["-C", one_dir, "list"], "sub/one.md\n"),
        (&outside, &["list", "-C", one_dir], "sub/one.md\n"),
        (&outside, &["-C", &relative, "list"], "sub/one.md\n"),
        (
            &outside,
            &["-C", git.0.to_str().unwrap(), "list"],
            "git.md\n",
        ),
        // The option wins over the current folder.
        (&two, &["-C", one_dir, "list"], "sub/one.md\n"),
    ];
    for (cwd, args, expected) in cases {
        assert_eq!(stdout_of(cwd, args), expected, "{args:?}");
    }

    // A folder inside a vault is not its root, and there is no fallback to the current folder.
    let sub = format!("{one_dir}/sub");
    let stderr = assert_failure(&two, &["-C", &sub, "list"]);
    assert!(
        stderr.contains(&format!("{sub} is not a vault root")),
        "{stderr}"
    );
    let missing = format!("{one_dir}/missing");
    let stderr = assert_failure(&two, &["-C", &missing, "list"]);
    assert!(stderr.contains(&missing), "{stderr}");
    assert!(!one.0.join("sub/.fzk").exists());
    assert_eq!(fs::read_dir(&outside.0).unwrap().count(), 0);
}

#[test]
fn tags_count_only_matching_notes() {
    let vault = vault_for_queries("tag-queries");
    let all =
        "status/archived\t1\ntopic/go\t1\ntopic/go/std\t1\ntopic/infra/aws\t1\ntopic/nix\t1\n";
    assert_eq!(stdout_of(&vault, &["tags"]), all);
    for (query, expected) in [
        ("", all),
        ("path like '*'", all),
        ("path like 'zettel/*'", "topic/nix\t1\n"),
        // The other tags of a matching note count too.
        (
            "fm.tags has 'topic/go'",
            "status/archived\t1\ntopic/go\t1\n",
        ),
        (
            "path like 'para/*' and not fm.count = 1",
            "topic/go/std\t1\ntopic/infra/aws\t1\n",
        ),
        (
            "linked_by('beta') or fm.count = 1",
            "status/archived\t1\ntopic/go\t1\n",
        ),
        ("path like 'none/*'", ""),
    ] {
        assert_eq!(
            stdout_of(&vault, &["tags", "--query", query]),
            expected,
            "{query}"
        );
    }
    for query in [
        "order by path",
        "limit 1",
        "fm.count = 1 order by path",
        "fm.count = 1 limit 1",
        "fm.count = 1 orphan()",
        "fm.unknown = 'a'",
        "links_to('nobody')",
    ] {
        assert_failure(&vault, &["tags", "--query", query]);
    }
}

#[test]
fn usage_errors_exit_with_2() {
    let vault = vault_with("usage", &[("fzk.toml", "")]);
    for args in [
        &[][..],
        &["unknown"],
        &["list", "--format", "xml"],
        &["list", "--tag", "a"],
        &["check", "--no-refresh"],
        &["tags", "--format", "json"],
    ] {
        let (code, stdout, stderr) = run(&vault, args);
        assert_eq!((code, stdout.as_str()), (2, ""), "{args:?}");
        assert!(!stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn korean_text_matches_in_either_spelling() {
    let config = r#"
exclude = ["일지/제외.md"]
frontmatter.required = ["제목"]
orphans = "warn"

[frontmatter.types]
"제목" = 'string'

[tags.values]
"주제" = ["한글", "검색"]

[[override]]
path = "일지/"
orphans = "off"
frontmatter.required = []
"#;
    let note = |title: &str, tag: &str, body: &str| {
        format!("---\n제목: {title}\ntags: [주제/{tag}]\n---\n{body}\n")
    };
    let vault = Vault::empty("korean");
    let decomposed = nfd("둘째-노트.md");
    vault.write(
        "노트/첫-노트.md",
        &note(
            "가나다",
            "한글",
            "[[둘째-노트]] [둘째](둘째-노트.md) ![[그림.png]]",
        ),
    );
    vault.write(
        &format!("노트/{decomposed}"),
        &nfd(&note("라마바", "한글", "[[첫-노트]] [첫](첫-노트.md)")),
    );
    vault.write(&format!("파일/{}", nfd("그림.png")), "");
    vault.write(&format!("일지/{}", nfd("제외.md")), "");
    vault.write("일지/오늘.md", "");

    let on_disk = paths_on_disk(&vault);
    assert!(
        on_disk.contains(&"노트/첫-노트.md".to_string())
            && on_disk.contains(&format!("노트/{decomposed}")),
        "the file system changed the spelling: {on_disk:?}"
    );

    for config in [config.to_string(), nfd(config)] {
        vault.write("fzk.toml", &config);
        assert_clean(&vault);
        assert_eq!(stdout_of(&vault, &["tags"]), "주제/한글\t2\n");
        // Paths are printed as on disk.
        let mut listed = query(&vault, "");
        listed.sort();
        let notes: Vec<String> = on_disk
            .iter()
            .filter(|path| path.ends_with(".md") && !path.ends_with(&nfd("제외.md")))
            .cloned()
            .collect();
        assert_eq!(listed, notes);

        for (text, expected) in [
            ("links_to('첫-노트')", "둘째-노트"),
            ("links_to('둘째-노트')", "첫-노트"),
            ("linked_by('첫-노트')", "둘째-노트"),
            ("linked_by('둘째-노트')", "첫-노트"),
            ("fm.제목 = '가나다'", "첫-노트"),
            ("fm.제목 like '라*'", "둘째-노트"),
            ("fm.tags has '주제/한글'", "둘째-노트 첫-노트"),
            ("fm.tags has '주제/*' order by fm.제목", "첫-노트 둘째-노트"),
            ("path like '노트/둘째*'", "둘째-노트"),
            ("path = '노트/둘째-노트.md'", "둘째-노트"),
            ("orphan()", "오늘"),
        ] {
            for text in [text.to_string(), nfd(text)] {
                let found: String = names(&vault, &text).nfc().collect();
                assert_eq!(found, expected, "{text}");
            }
        }
    }

    vault.write(&format!("일지/{}", nfd("첫-노트.md")), "");
    let rules: Vec<String> = findings(&vault).into_iter().map(|(_, rule)| rule).collect();
    assert_eq!(rules, ["duplicate-name", "duplicate-name"]);
}

const INCREMENTAL_CONFIG: &str = r#"
exclude = ["README.md"]
file_names = "kebab-case"
orphans = "warn"
frontmatter.required = ["title"]

[frontmatter.types]
title = 'string'
date = 'date("YYYY", "YYYY-MM-DD")'

[tags.values]
topic = "kebab-case"
"#;

#[test]
fn each_change_gives_the_same_results_as_a_new_index() {
    let vault = Vault::empty("incremental");
    let write = |path: &str, content: &str| write_settled(&vault, path, content);
    let rename = |from: &str, to: &str| {
        fs::create_dir_all(vault.0.join(to).parent().unwrap()).unwrap();
        fs::rename(vault.0.join(from), vault.0.join(to)).unwrap();
    };
    let remove = |path: &str| fs::remove_file(vault.0.join(path)).unwrap();
    let assert_locations = |expected: &[(&str, &str)]| assert_findings(&vault, expected);

    let hub = "---\ntitle: Hub\ntags: [topic/go]\n---\n";
    write("fzk.toml", INCREMENTAL_CONFIG);
    write("README.md", "[a](a/spoke.md)\n");
    write("a/hub.md", hub);
    write(
        "a/spoke.md",
        "---\ntitle: Spoke\n---\n[[hub]] ![[picture.png]]\n",
    );
    write("picture.png", "");
    assert_matches_fresh_index(&vault, "first run");
    assert_locations(&[]);

    write(
        "b/new.md",
        "---\ntitle: New\ntags: [topic/go, topic/nix]\n---\n[[spoke]] [[later]]\n",
    );
    assert_matches_fresh_index(&vault, "add");
    assert_locations(&[("b/new.md:5", "broken-link")]);
    assert_eq!(stdout_of(&vault, &["tags"]), "topic/go\t2\ntopic/nix\t1\n");

    write("a/later.md", "---\ntitle: Later\n---\n");
    assert_matches_fresh_index(&vault, "add a missing target");
    assert_locations(&[]);

    write("b/new.md", "---\ntags: [topic/Rust]\n---\n[[gone]]\n");
    assert_matches_fresh_index(&vault, "edit");
    assert_locations(&[
        ("a/later.md", "orphan"),
        ("b/new.md:4", "broken-link"),
        ("b/new.md", "frontmatter-required"),
        ("b/new.md", "orphan"),
        ("b/new.md", "tag-value"),
    ]);
    remove("b/new.md");
    remove("a/later.md");
    assert_matches_fresh_index(&vault, "delete");
    assert_locations(&[]);

    rename("a/hub.md", "a/center.md");
    assert_matches_fresh_index(&vault, "rename");
    assert_locations(&[
        ("a/center.md", "orphan"),
        ("a/spoke.md:4", "broken-link"),
        ("a/spoke.md", "orphan"),
    ]);
    rename("a/center.md", "c/d/hub.md");
    assert_matches_fresh_index(&vault, "rename back in another folder");
    assert_locations(&[]);

    rename("a", "moved");
    assert_matches_fresh_index(&vault, "move a folder");
    assert_locations(&[("README.md:1", "broken-link")]);
    rename("moved", "a");

    write("e/hub.md", hub);
    assert_matches_fresh_index(&vault, "duplicate");
    assert_locations(&[
        ("c/d/hub.md", "duplicate-name"),
        ("e/hub.md", "duplicate-name"),
    ]);
    remove("c/d/hub.md");
    assert_matches_fresh_index(&vault, "delete one duplicate");
    assert_locations(&[]);

    remove("picture.png");
    assert_matches_fresh_index(&vault, "delete an attachment");
    assert_locations(&[("a/spoke.md:4", "broken-link")]);
    write("files/picture.png", "");
    assert_matches_fresh_index(&vault, "add an attachment");
    assert_locations(&[]);

    // The name is the same for APFS, but the spelling on disk changes.
    write("a/한글.md", "---\ntitle: 한글\n---\n[[hub]]\n");
    assert_matches_fresh_index(&vault, "add a Korean name");
    rename("a/한글.md", &nfd("a/한글.md"));
    assert_matches_fresh_index(&vault, "decompose a Korean name");
    let notes: Vec<String> = paths_on_disk(&vault)
        .into_iter()
        .filter(|path| path.ends_with(".md") && path != "README.md")
        .collect();
    let mut listed = query(&vault, "");
    listed.sort();
    assert_eq!(listed, notes);

    write("fzk.toml", &INCREMENTAL_CONFIG.replace("\"README.md\"", ""));
    assert_matches_fresh_index(&vault, "change `exclude`");
    assert_eq!(names(&vault, "path = 'README.md'"), "README");
    write(
        "fzk.toml",
        &INCREMENTAL_CONFIG.replace("title = 'string'", "title = 'number'"),
    );
    assert_matches_fresh_index(&vault, "change a type");
    assert_eq!(names(&vault, "exists(fm.title)"), "");
    write("fzk.toml", "file_names = 'kebab-case'\n");
    assert_matches_fresh_index(&vault, "remove most settings");
    remove("fzk.toml");
    fs::create_dir(vault.0.join(".git")).unwrap();
    assert_matches_fresh_index(&vault, "remove `fzk.toml`");
}

#[test]
fn only_changed_files_are_indexed_again() {
    let vault = Vault::empty("changed-files");
    write_settled(&vault, "fzk.toml", INCREMENTAL_CONFIG);
    for name in ["a", "b", "c"] {
        write_settled(&vault, &format!("{name}.md"), "");
    }
    let assert_indexed = |expected: &str| {
        let (code, stdout, stderr) = run(&vault, &["index"]);
        assert_eq!((code, stdout.as_str()), (0, ""));
        assert!(stderr.starts_with(expected), "{expected}: {stderr}");
    };
    // `fzk.toml` counts as an attachment.
    assert_indexed("indexed 4 changed, 0 removed in ");
    assert_indexed("indexed 0 changed, 0 removed in ");
    write_settled(&vault, "a.md", "edited");
    fs::remove_file(vault.0.join("b.md")).unwrap();
    assert_indexed("indexed 1 changed, 1 removed in ");
    let config = INCREMENTAL_CONFIG.replace("orphans = \"warn\"", "");
    write_settled(&vault, "fzk.toml", &config);
    assert_indexed("indexed 0 changed, 0 removed in ");
    write_settled(&vault, "fzk.toml", &config.replace("README.md", "c.md"));
    assert_indexed("indexed 3 changed, 0 removed in ");
    write_settled(&vault, "fzk.toml", "frontmatter.types.title = 'string'");
    assert_indexed("indexed 3 changed, 0 removed in ");
}

/// SplitMix64, so that each seed always gives the same changes.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((mixed ^ (mixed >> 31)) % limit as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// One of few names, so that links often meet their target and names often collide.
    fn stem(&mut self) -> String {
        let stem = self.pick(&["a", "b", "c", "d", "Bad_Name", "README", "한글", "노트"]);
        self.spelled(stem)
    }

    fn spelled(&mut self, text: &str) -> String {
        if self.below(2) == 0 {
            text.to_string()
        } else {
            nfd(text)
        }
    }

    fn path(&mut self) -> String {
        let dir = self.pick(&["", "x/", "x/y/", "z/"]);
        let extension = self.pick(&[".md", ".md", ".md", ".png"]);
        format!("{dir}{}{extension}", self.stem())
    }

    fn content(&mut self) -> String {
        let title = self.pick(&["title: T\n", "title: [T]\n", "title: [\n", "제목: 가\n", ""]);
        let date = self.pick(&[
            "date: 2017\n",
            "date: 2026-12-01\n",
            "date: 2026-13-01\n",
            "",
        ]);
        let tag = self.pick(&["topic/go", "topic/Go", "mood/x", "topic/한글"]);
        let tags = self.spelled(tag);
        let mut content = format!("---\n{title}{date}tags: [{tags}, topic/nix]\n---\n");
        for _ in 0..self.below(4) {
            let target = self.stem();
            content.push_str(&match self.below(4) {
                0 => format!("![[{target}.png]]\n"),
                1 => format!("[t](x/{target}.md)\n"),
                _ => format!("[[{target}]]\n"),
            });
        }
        content
    }

    fn config(&mut self) -> String {
        let exclude = self.pick(&["README.md", "x/한글.md", "z/a.md"]);
        let title = self.pick(&[
            "title = 'string'",
            "\"제목\" = 'string'\ntitle = 'list(string)'",
        ]);
        let date = self.pick(&["date(\"YYYY\")", "date(\"YYYY\", \"YYYY-MM-DD\")"]);
        let orphans = self.pick(&["warn", "off"]);
        format!(
            "exclude = [\"{exclude}\"]\norphans = \"{orphans}\"\nfrontmatter.required = [\"title\"]\n[frontmatter.types]\n{title}\ndate = '{date}'\n[tags.values]\ntopic = \"kebab-case\"\n"
        )
    }

    /// Changes the vault once and says how.
    fn change(&mut self, vault: &Vault) -> String {
        let mut files = paths_on_disk(vault);
        files.retain(|path| path != "fzk.toml");
        let kind = if files.is_empty() { 0 } else { self.below(10) };
        let to = self.path();
        let target = vault.0.join(&to);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        match kind {
            0..=2 => {
                write_settled(vault, &to, &self.content());
                format!("write {to}")
            }
            3 => {
                // Edited just now, unlike the other files.
                vault.write(&to, &self.content());
                format!("write {to} now")
            }
            4 | 5 => {
                let path = self.pick(&files);
                fs::remove_file(vault.0.join(path)).unwrap();
                format!("remove {path}")
            }
            6 | 7 => {
                let from = self.pick(&files);
                fs::rename(vault.0.join(from), &target).unwrap();
                format!("rename {from} to {to}")
            }
            8 => {
                let from = self.pick(&files);
                let content = fs::read_to_string(vault.0.join(from)).unwrap();
                write_settled(vault, &to, &content);
                format!("copy {from} to {to}")
            }
            _ => {
                write_settled(vault, "fzk.toml", &self.config());
                "change fzk.toml".to_string()
            }
        }
    }
}

fn run_random_changes(seed: u64) {
    let vault = Vault::empty(&format!("random-{seed}"));
    let mut random = Random(seed);
    write_settled(&vault, "fzk.toml", &random.config());
    let mut history = Vec::new();
    for _ in 0..25 {
        // Several changes at once now and then.
        for _ in 0..=random.below(3) {
            history.push(random.change(&vault));
        }
        assert_matches_fresh_index(&vault, &format!("seed {seed}: {history:#?}"));
    }
}

#[test]
fn random_changes_match_a_new_index_1() {
    run_random_changes(1);
}

#[test]
fn random_changes_match_a_new_index_2() {
    run_random_changes(2);
}

#[test]
fn random_changes_match_a_new_index_3() {
    run_random_changes(3);
}

#[test]
fn same_size_edit_within_the_window_is_seen() {
    const WINDOW: Duration = Duration::from_secs(2);
    let vault = vault_with("racy", &[("fzk.toml", "")]);
    for age in [Duration::ZERO, Duration::from_millis(500)] {
        // A slow machine can leave the window before the index is written. Such a run shows
        // nothing, so it is repeated.
        let was_in_window = (0..50).any(|_| {
            let modified = SystemTime::now() - age;
            for tag in ["one", "two", "six"] {
                vault.write("a.md", &format!("---\ntags: [{tag}]\n---\n"));
                set_modified(&vault, "a.md", modified);
                let stdout = stdout_of(&vault, &["tags"]);
                if modified.elapsed().unwrap() >= WINDOW {
                    return false;
                }
                assert_eq!(stdout, format!("{tag}\t1\n"));
            }
            true
        });
        assert!(was_in_window, "every run took more than {WINDOW:?}");
    }
}

#[test]
fn force_sees_an_edit_that_keeps_time_and_size() {
    let vault = vault_with("hidden-edit", &[("fzk.toml", "")]);
    let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for tag in ["one", "two"] {
        vault.write("a.md", &format!("---\ntags: [{tag}]\n---\n"));
        set_modified(&vault, "a.md", time);
        assert_eq!(run(&vault, &["index", "--force"]).0, 0);
        assert_eq!(stdout_of(&vault, &["tags"]), format!("{tag}\t1\n"));
    }
}

/// Notes that link to each other, some of them broken or without a title.
fn write_many_notes(vault: &Vault, count: usize) {
    vault.write("fzk.toml", INCREMENTAL_CONFIG);
    for i in 0..count {
        let title = if i % 7 == 0 { "" } else { "title: T\n" };
        let next = (i * 31 + 1) % (count + count / 10);
        let content = format!(
            "---\n{title}date: 2026-12-01\ntags: [topic/t{}, topic/all]\n---\n[[note-{next}]]\n{}\n",
            i % 50,
            "Some text in the note. ".repeat(20),
        );
        write_settled(vault, &format!("dir-{}/note-{i}.md", i % 20), &content);
    }
}

#[test]
fn killed_index_leaves_a_usable_vault() {
    let vault = Vault::empty("killed");
    write_many_notes(&vault, 1500);
    let index_dir = vault.0.join(".fzk");
    let started = Instant::now();
    assert_eq!(run(&vault, &["index"]).0, 0);
    let full_run = started.elapsed();
    let expected = read_all(&vault);

    let size_of = |file: &str| fs::metadata(index_dir.join(file)).map_or(0, |file| file.len());
    let index_size = size_of("index.db");
    // The results must be right wherever the signal lands, so the points need no precision.
    // The log grows while the transaction is written.
    let mut points: Vec<Box<dyn Fn(Duration) -> bool>> = vec![
        Box::new(|_| index_dir.exists()),
        Box::new(|_| size_of("index.db-wal") > 0),
        Box::new(|_| size_of("index.db-wal") > index_size / 2),
    ];
    for step in 0..6 {
        points.push(Box::new(move |elapsed| elapsed >= full_run * step / 6));
    }
    let kill_at = |is_reached: &dyn Fn(Duration) -> bool, args: &[&str]| {
        let mut command = vault.command(args);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let started = Instant::now();
        let mut child = command.spawn().unwrap();
        while !is_reached(started.elapsed()) && child.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_micros(200));
        }
        child.kill().unwrap();
        // Without an exit code, the signal has ended it.
        child.wait().unwrap().code().is_none()
    };

    let mut has_interrupted = false;
    for (i, is_reached) in points.iter().enumerate() {
        fs::remove_dir_all(&index_dir).unwrap();
        has_interrupted |= kill_at(is_reached, &["index"]);
        let first = i % READERS.len();
        assert_eq!(run(&vault, READERS[first]), expected[first], "point {i}");
        assert_eq!(read_all(&vault), expected, "new index, point {i}");

        has_interrupted |= kill_at(is_reached, &["index", "--force"]);
        // The index from before the killed run is still there.
        let (code, stdout, stderr) = run(&vault, &["tags", "--no-refresh"]);
        assert_eq!((code, &stdout), (0, &expected[1].1), "point {i}: {stderr}");
        assert_eq!(read_all(&vault), expected, "existing index, point {i}");
    }
    assert!(has_interrupted, "every run ended before the signal");
}

/// Runs all commands at the same time.
fn run_together(commands: Vec<Command>) -> Vec<Outcome> {
    thread::scope(|scope| {
        let runs: Vec<_> = commands
            .into_iter()
            .map(|mut command| scope.spawn(move || outcome(command.output().unwrap())))
            .collect();
        runs.into_iter().map(|run| run.join().unwrap()).collect()
    })
}

/// Six processes of each kind.
fn mixed_commands() -> Vec<&'static [&'static str]> {
    let kinds: [&[&str]; 5] = [
        &["index"],
        &["index", "--force"],
        READERS[0],
        READERS[1],
        READERS[2],
    ];
    kinds.repeat(6)
}

#[test]
fn processes_at_once_give_whole_output() {
    let vault = Vault::empty("processes");
    write_many_notes(&vault, 200);
    let expected = read_all(&vault);
    let index_dir = vault.0.join(".fzk");
    for round in 0..6 {
        let is_new = round % 2 == 0;
        if is_new {
            fs::remove_dir_all(&index_dir).unwrap();
        }
        let mut all_args = mixed_commands();
        if !is_new {
            all_args.extend([&["tags", "--no-refresh"][..]; 6]);
        }
        let commands = all_args.iter().map(|args| vault.command(args)).collect();
        for (args, found) in all_args.iter().zip(run_together(commands)) {
            let context = format!("{args:?}, new vault: {is_new}: {}", found.2);
            match READERS.iter().position(|reader| reader == args) {
                Some(reader) => assert_eq!(found, expected[reader], "{context}"),
                None if args[0] == "tags" => {
                    assert_eq!((found.0, &found.1), (0, &expected[1].1), "{context}");
                }
                None => assert_eq!((found.0, found.1.as_str()), (0, ""), "{context}"),
            }
        }
        assert_eq!(read_all(&vault), expected);
    }
}

#[test]
fn processes_at_once_see_whole_changes() {
    let vault = Vault::empty("changing");
    write_many_notes(&vault, 100);
    // Each file changes in one step between two states, so a reader must see one of the
    // four combinations.
    let set_state = |file: &str, content: Option<&str>| {
        let path = vault.0.join(file);
        match content {
            Some(content) => {
                vault.write(".next", content);
                fs::rename(vault.0.join(".next"), path).unwrap();
            }
            None => fs::remove_file(path).unwrap(),
        }
    };
    let edited = [
        "---\ntags: [topic/one]\n---\n[[note-1]]\n",
        "---\ntitle: T\ntags: [topic/a, topic/b]\n---\n[[gone]]\n[[gone-too]]\n",
    ];
    let twin = "---\ntitle: T\n---\n";
    set_state("edited.md", Some(edited[0]));
    let mut allowed: [Vec<Outcome>; 3] = Default::default();
    for with_twin in [true, false] {
        for content in edited {
            set_state("edited.md", Some(content));
            if with_twin {
                set_state("note-5.md", Some(twin));
            }
            for (allowed, found) in allowed.iter_mut().zip(read_all(&vault)) {
                allowed.push(found);
            }
        }
        if with_twin {
            set_state("note-5.md", None);
        }
    }

    for round in 0..4 {
        if round % 2 == 0 {
            fs::remove_dir_all(vault.0.join(".fzk")).unwrap();
        }
        let is_done = AtomicBool::new(false);
        let all_args = mixed_commands();
        let commands = all_args.iter().map(|args| vault.command(args)).collect();
        let results = thread::scope(|scope| {
            scope.spawn(|| {
                while !is_done.load(Ordering::Relaxed) {
                    set_state("edited.md", Some(edited[1]));
                    set_state("note-5.md", Some(twin));
                    set_state("edited.md", Some(edited[0]));
                    set_state("note-5.md", None);
                }
            });
            let results = run_together(commands);
            is_done.store(true, Ordering::Relaxed);
            results
        });
        for (args, found) in all_args.iter().zip(results) {
            match READERS.iter().position(|reader| reader == args) {
                Some(reader) => assert!(
                    allowed[reader].contains(&found),
                    "{args:?} gave a state that never existed: {found:?}"
                ),
                None => assert_eq!(
                    (found.0, found.1.as_str()),
                    (0, ""),
                    "{args:?}: {}",
                    found.2
                ),
            }
        }
        assert_matches_fresh_index(&vault, "after the last change");
    }
}

#[test]
fn processes_at_once_survive_moving_folders() {
    let vault = Vault::empty("moving");
    write_many_notes(&vault, 200);
    let is_done = AtomicBool::new(false);
    let all_args = mixed_commands();
    let commands = all_args.iter().map(|args| vault.command(args)).collect();
    let results = thread::scope(|scope| {
        scope.spawn(|| {
            let (here, there) = (vault.0.join("dir-3"), vault.0.join("dir-4/moved"));
            while !is_done.load(Ordering::Relaxed) {
                fs::rename(&here, &there).unwrap();
                vault.write("brief/note-3.md", "[[note-1]]");
                fs::rename(&there, &here).unwrap();
                fs::remove_dir_all(vault.0.join("brief")).unwrap();
            }
        });
        let results = run_together(commands);
        is_done.store(true, Ordering::Relaxed);
        results
    });
    // A walk can miss a folder that moves, so only the form of the output is fixed.
    for (args, (code, stdout, stderr)) in all_args.iter().zip(results) {
        assert_ne!(code, 2, "{args:?}: {stderr}");
        assert!(
            stdout.is_empty() || stdout.ends_with('\n'),
            "{args:?}: {stdout}"
        );
        if *args == READERS[0] {
            let notes: Vec<Value> = serde_json::from_str(&stdout).unwrap();
            let paths: BTreeSet<&str> = notes
                .iter()
                .map(|note| note["path"].as_str().unwrap())
                .collect();
            assert_eq!(paths.len(), notes.len(), "a note is listed twice: {stdout}");
        }
    }
    assert_matches_fresh_index(&vault, "after the last move");
}

#[test]
fn damaged_index_is_reported_and_rebuilt() {
    const PAGE: usize = 4096;
    let vault = Vault::empty("damaged");
    write_many_notes(&vault, 150);
    let expected = read_all(&vault);
    let index = vault.0.join(".fzk/index.db");
    let good = fs::read(&index).unwrap();
    let pages = good.len() / PAGE;
    assert!(pages > 10);

    let mut damages: Vec<(String, Vec<u8>, bool)> = vec![
        ("short garbage".to_string(), b"garbage".to_vec(), true),
        (
            "long garbage".to_string(),
            b"garbage ".repeat(good.len() / 8),
            true,
        ),
        ("empty".to_string(), Vec::new(), false),
        ("cut in the header".to_string(), good[..50].to_vec(), true),
        (
            "cut after the header".to_string(),
            good[..100].to_vec(),
            true,
        ),
    ];
    for page in [1, 2, pages / 2, pages - 1] {
        let cut = good[..page * PAGE].to_vec();
        damages.push((format!("cut to {page} pages"), cut, false));
    }
    damages.push((
        "cut in a page".to_string(),
        good[..good.len() / 2 + 7].to_vec(),
        false,
    ));
    for page in (0..pages).step_by(pages / 10) {
        let mut damaged = good.clone();
        // Keep the file header, which would show the damage at once.
        let start = if page == 0 { 100 } else { page * PAGE };
        damaged[start..(page + 1) * PAGE].fill(0xAA);
        damages.push((format!("page {page} overwritten"), damaged, false));
    }

    let damage = |content: &[u8]| {
        for file in ["index.db-wal", "index.db-shm"] {
            let _ = fs::remove_file(vault.0.join(".fzk").join(file));
        }
        fs::write(&index, content).unwrap();
    };
    for (name, content, must_fail) in damages {
        for (args, expected) in READERS.iter().zip(&expected) {
            damage(&content);
            let found = run(&vault, args);
            // Damage in a part that the command does not read can stay unseen.
            if must_fail || found != *expected {
                assert_eq!(found.0, 2, "{name}: {args:?}: {found:?}");
                assert!(
                    found.2.starts_with("error: ") && found.2.contains("`fzk index --force`"),
                    "{name}: {args:?}: {}",
                    found.2
                );
            }
        }
        damage(&content);
        let (code, _, stderr) = run(&vault, &["index", "--force"]);
        assert_eq!(code, 0, "{name}: {stderr}");
        assert_eq!(read_all(&vault), expected, "{name}");
    }
}

#[test]
fn force_rebuilds_an_index_with_a_damaged_header() {
    let vault = vault_with("damaged-header", &[("fzk.toml", ""), ("a.md", "")]);
    assert_eq!(run(&vault, &["index"]).0, 0);
    let index = vault.0.join(".fzk/index.db");
    let good = fs::read(&index).unwrap();
    let mut failures = Vec::new();
    // The write version, the schema format, and the auto-vacuum setting.
    for range in [18..19, 44..48, 52..56] {
        let mut damaged = good.clone();
        damaged[range.clone()].fill(0xFF);
        fs::write(&index, damaged).unwrap();
        let (code, _, stderr) = run(&vault, &["index", "--force"]);
        if code != 0 {
            failures.push(format!("bytes {range:?}: {stderr}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
