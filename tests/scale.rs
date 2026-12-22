//! Times the commands on a generated vault. Run it with a release build:
//! `FZK_SCALE=100000 cargo nextest run --release --run-ignored only --no-capture`

use std::collections::BTreeSet;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_NOTES: usize = 2_000;
const SEED: u64 = 0x5eed_f2c4;
const NOTES_PER_FOLDER: usize = 200;
const TOPICS: u64 = 200;
const QUERIED_TOPIC: &str = "topic/subject-7";
const QUERIED_MONTH: (u64, u64) = (2026, 6);
const EDITED_NOTES: usize = 100;
const RUNS: usize = 5;
const FULL_BUILD_RUNS: usize = 3;
const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3_600);

/// The example configuration in `README.md`.
const CONFIG: &str = r#"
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

const ENGLISH: &[&str] = &[
    "index", "query", "cache", "latency", "network", "routing", "peering", "storage", "schema",
    "parser", "thread", "memory", "cluster", "gateway", "policy", "release", "meeting", "design",
    "review", "metric", "vector", "stream", "commit", "branch", "deploy", "backup", "replica",
    "shard", "token", "kernel", "socket", "buffer",
];
const KOREAN: &[&str] = &[
    "색인",
    "질의",
    "캐시",
    "지연",
    "네트워크",
    "라우팅",
    "저장소",
    "스키마",
    "분석",
    "스레드",
    "메모리",
    "클러스터",
    "게이트웨이",
    "정책",
    "배포",
    "회의",
    "설계",
    "검토",
    "지표",
    "벡터",
    "흐름",
    "커밋",
    "브랜치",
    "백업",
    "복제",
    "분할",
    "토큰",
    "커널",
    "소켓",
    "버퍼",
    "성능",
    "구조",
];

/// SplitMix64, so that a note depends only on the seed and its number.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn word(&mut self, words: &'static [&'static str]) -> &'static str {
        words[self.below(words.len() as u64) as usize]
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Folder {
    Permanent,
    Literature,
    Fleeting,
    Daily,
    Project,
    Area,
}

fn folder_of(number: usize) -> (Folder, String) {
    let folder = number / NOTES_PER_FOLDER;
    let (kind, parent) = match folder % 10 {
        0..=4 => (Folder::Permanent, "zettelkasten/permanent"),
        5 => (Folder::Literature, "zettelkasten/literature"),
        6 => (Folder::Fleeting, "zettelkasten/fleeting"),
        7 => (Folder::Daily, "daily"),
        8 => (Folder::Project, "para/projects"),
        _ => (Folder::Area, "para/areas"),
    };
    (kind, format!("{parent}/group-{folder}"))
}

/// Has no links, and no note links to it. Only in folders where `check` warns about it.
fn is_orphan(number: usize) -> bool {
    number % 250 == 100 && folder_of(number).0 == Folder::Permanent
}

fn has_broken_link(number: usize) -> bool {
    number % 1_000 == 3
}

/// The random state of a note, and the words of its language.
fn note_random(number: usize) -> (Random, &'static [&'static str]) {
    let mut random = Random(SEED ^ (number as u64).wrapping_mul(0xd134_2543_de82_ef95));
    let words = if random.below(2) == 0 {
        ENGLISH
    } else {
        KOREAN
    };
    (random, words)
}

/// The file name without `.md`. The number makes it unique.
fn name_of(number: usize) -> String {
    let (mut random, words) = note_random(number);
    format!("{}-{}-{number}", random.word(words), random.word(words))
}

struct Note {
    path: String,
    content: String,
    tags: [String; 3],
    month: (u64, u64),
    link_targets: BTreeSet<usize>,
}

fn note(number: usize, notes: usize) -> Note {
    let (mut random, words) = note_random(number);
    let name = format!("{}-{}-{number}", random.word(words), random.word(words));
    let (folder, folder_path) = folder_of(number);

    let month = (2024 + random.below(3), 1 + random.below(12));
    let date = format!("{}-{:02}-{:02}", month.0, month.1, 1 + random.below(28));
    let kind = ["decision", "howto", "meeting", "reference", "daily"][random.below(5) as usize];
    let tags = [
        format!(
            "domain/{}",
            ["personal", "business"][random.below(2) as usize]
        ),
        format!("type/{kind}"),
        format!("topic/subject-{}", random.below(TOPICS)),
    ];

    let mut content = format!(
        "---\ntitle: {}\ndate: {date}\ntags: [{}]\n",
        name.replace('-', " "),
        tags.join(", "),
    );
    if folder == Folder::Literature {
        let source_month = 1 + random.below(12);
        writeln!(
            content,
            "source: https://example.com/{number}\nsource_date: 2025-{source_month:02}"
        )
        .unwrap();
    }
    content.push_str("---\n\n");

    let mut link_targets = BTreeSet::new();
    let mut links = Vec::new();
    if !is_orphan(number) {
        if has_broken_link(number) {
            links.push(format!("missing-note-{number}"));
        }
        while links.len() < 4 {
            let target = random.below(notes as u64) as usize;
            if target != number && !is_orphan(target) {
                link_targets.insert(target);
                links.push(name_of(target));
            }
        }
    }
    for position in 0..150 {
        content.push_str(random.word(words));
        content.push(if position % 15 == 14 { '\n' } else { ' ' });
        if position % 35 == 20
            && let Some(link) = links.pop()
        {
            write!(content, "[[{link}]] ").unwrap();
        }
    }
    assert!(links.is_empty());
    content.push('\n');

    Note {
        path: format!("{folder_path}/{name}.md"),
        content,
        tags,
        month,
        link_targets,
    }
}

/// What the commands must report for the generated vault.
#[derive(Default)]
struct Expected {
    orphans: usize,
    broken: usize,
    with_queried_topic: usize,
    in_queried_month: usize,
    linking_to_first: usize,
    tags: BTreeSet<String>,
}

impl Expected {
    fn add(&mut self, number: usize, note: &Note) {
        self.orphans += usize::from(is_orphan(number));
        self.broken += usize::from(has_broken_link(number));
        self.with_queried_topic += usize::from(note.tags.iter().any(|tag| tag == QUERIED_TOPIC));
        self.in_queried_month += usize::from(note.month == QUERIED_MONTH);
        self.linking_to_first += usize::from(note.link_targets.contains(&0));
        self.tags.extend(note.tags.iter().cloned());
    }

    fn merge(&mut self, other: Expected) {
        self.orphans += other.orphans;
        self.broken += other.broken;
        self.with_queried_topic += other.with_queried_topic;
        self.in_queried_month += other.in_queried_month;
        self.linking_to_first += other.linking_to_first;
        self.tags.extend(other.tags);
    }
}

fn write_file(path: &Path, content: &str, modified: SystemTime) {
    fs::write(path, content).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// A folder with the vault and, next to it, the output of the last command. It is removed
/// on drop, also when the test fails.
struct Bench(PathBuf);

impl Bench {
    fn new() -> Bench {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("scale-{}", std::process::id()));
        fs::create_dir_all(path.join("vault")).unwrap();
        Bench(path)
    }

    fn vault(&self) -> PathBuf {
        self.0.join("vault")
    }

    fn generate(&self, notes: usize) -> Expected {
        let vault = self.vault();
        let modified = SystemTime::now() - DAY;
        write_file(&vault.join("fzk.toml"), CONFIG, modified);
        write_file(&vault.join("README.md"), "# Vault\n", modified);
        for number in (0..notes).step_by(NOTES_PER_FOLDER) {
            fs::create_dir_all(vault.join(folder_of(number).1)).unwrap();
        }
        let writers = thread::available_parallelism().unwrap().get();
        let mut expected = Expected::default();
        thread::scope(|scope| {
            let handles: Vec<_> = (0..writers)
                .map(|first| {
                    let vault = &vault;
                    scope.spawn(move || {
                        let mut part = Expected::default();
                        for number in (first..notes).step_by(writers) {
                            let note = note(number, notes);
                            write_file(&vault.join(&note.path), &note.content, modified);
                            part.add(number, &note);
                        }
                        part
                    })
                })
                .collect();
            for handle in handles {
                expected.merge(handle.join().unwrap());
            }
        });
        expected
    }

    /// Gives 100 notes a new title, so that both their size and their time change.
    fn edit(&self, notes: usize, round: usize) {
        let step = (notes / EDITED_NOTES).max(1);
        // Old enough that the next refresh does not read the files once more.
        let modified = SystemTime::now() - HOUR;
        for number in (0..notes).step_by(step).take(EDITED_NOTES) {
            let path = self.vault().join(note(number, notes).path);
            let content = fs::read_to_string(&path).unwrap();
            let title = format!("title: edited round {round}\n");
            let start = content.find("title: ").unwrap();
            let end = start + content[start..].find('\n').unwrap() + 1;
            let edited = format!("{}{title}{}", &content[..start], &content[end..]);
            write_file(&path, &edited, modified);
        }
    }

    /// Runs `command` in the vault with its output in files, and returns the elapsed time.
    fn time(&self, mut command: Command, expected_code: i32) -> Duration {
        command
            .current_dir(self.vault())
            .stdout(File::create(self.0.join("stdout")).unwrap())
            .stderr(File::create(self.0.join("stderr")).unwrap());
        let started = Instant::now();
        let status = command.status().unwrap();
        let elapsed = started.elapsed();
        assert_eq!(status.code(), Some(expected_code), "{}", self.stderr());
        elapsed
    }

    fn stdout(&self) -> String {
        fs::read_to_string(self.0.join("stdout")).unwrap()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.0.join("stderr")).unwrap()
    }

    fn index_bytes(&self) -> u64 {
        fs::read_dir(self.vault().join(".fzk"))
            .unwrap()
            .map(|file| file.unwrap().metadata().unwrap().len())
            .sum()
    }

    /// The maximum resident set size in bytes, where `/usr/bin/time -l` reports it.
    fn peak_memory(&self, args: &[&str]) -> Option<u64> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let mut command = Command::new("/usr/bin/time");
        command.arg("-l").arg(env!("CARGO_BIN_EXE_fzk")).args(args);
        self.time(command, 0);
        let report = self.stderr();
        let line = report
            .lines()
            .find(|line| line.ends_with("maximum resident set size"))?;
        line.split_whitespace().next()?.parse().ok()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("could not remove {}: {error}", self.0.display());
        }
    }
}

fn fzk(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fzk"));
    command.args(args);
    command
}

/// The limits of the design for 100,000 and 500,000 notes.
#[derive(Clone, Copy)]
struct Limit(f64, f64);

impl Limit {
    fn seconds(self, notes: usize) -> Option<f64> {
        match notes {
            100_000 => Some(self.0),
            500_000 => Some(self.1),
            _ => None,
        }
    }
}

struct Report {
    notes: usize,
    missed: Vec<String>,
}

impl Report {
    fn row(&mut self, operation: &str, mut times: Vec<Duration>, limit: Option<Limit>) {
        times.sort_unstable();
        let seconds = |index: usize| times[index].as_secs_f64();
        let median = seconds(times.len() / 2);
        let verdict = match limit.and_then(|limit| limit.seconds(self.notes)) {
            None => "-".to_string(),
            Some(limit) if median <= limit => format!("<= {limit} s: pass"),
            Some(limit) => {
                self.missed
                    .push(format!("{operation}: {median:.3} s > {limit} s"));
                format!("<= {limit} s: FAIL")
            }
        };
        println!(
            "{operation:<52} median {median:>8.3} s  range {:.3}..{:.3} s  {verdict}",
            seconds(0),
            seconds(times.len() - 1),
        );
    }
}

/// One untimed warm-up run, then `RUNS` timed runs. `check_output` sees every run.
fn measure(
    bench: &Bench,
    args: &[&str],
    expected_code: i32,
    check_output: impl Fn(&Bench),
) -> Vec<Duration> {
    let run = || {
        let elapsed = bench.time(fzk(args), expected_code);
        check_output(bench);
        elapsed
    };
    run();
    (0..RUNS).map(|_| run()).collect()
}

#[test]
#[ignore = "a benchmark; set FZK_SCALE and use a release build"]
fn scale() {
    let notes = env::var("FZK_SCALE").map_or(DEFAULT_NOTES, |value| {
        value.parse().expect("FZK_SCALE must be a number of notes")
    });
    // Fewer notes leave too few link targets.
    assert!(notes >= 10, "FZK_SCALE must be at least 10");
    let mut report = Report {
        notes,
        missed: Vec::new(),
    };

    let bench = Bench::new();
    let started = Instant::now();
    let expected = bench.generate(notes);
    println!(
        "{notes} notes generated in {:.1} s: {} folders, {} orphans, {} broken links",
        started.elapsed().as_secs_f64(),
        notes.div_ceil(NOTES_PER_FOLDER),
        expected.orphans,
        expected.broken,
    );

    let full_build = ["index", "--force"];
    let indexed = |bench: &Bench| {
        // `fzk.toml` is indexed as an attachment, and `README.md` as an excluded file.
        let summary = format!("indexed {} changed, 0 removed in ", notes + 2);
        assert!(bench.stderr().starts_with(&summary), "{}", bench.stderr());
    };
    let first_build = bench.time(fzk(&full_build), 0);
    indexed(&bench);
    println!("first build (warm-up): {:.3} s", first_build.as_secs_f64());
    let times = (0..FULL_BUILD_RUNS)
        .map(|_| {
            let elapsed = bench.time(fzk(&full_build), 0);
            indexed(&bench);
            elapsed
        })
        .collect();
    report.row("index --force", times, Some(Limit(5.0, 30.0)));

    let lines =
        |count: usize| move |bench: &Bench| assert_eq!(bench.stdout().lines().count(), count);

    let times = measure(&bench, &["list"], 0, lines(notes));
    report.row("list, nothing changed", times, Some(Limit(1.0, 4.0)));

    let one_tag = format!("fm.tags has '{QUERIED_TOPIC}'");
    let times = measure(
        &bench,
        &["list", "--query", &one_tag],
        0,
        lines(expected.with_queried_topic),
    );
    report.row("list, one tag, with refresh", times, None);

    let limited = format!("{one_tag} limit 20");
    let times = measure(
        &bench,
        &["list", "--no-refresh", "--query", &limited],
        0,
        lines(expected.with_queried_topic.min(20)),
    );
    report.row(
        "list --no-refresh, one tag, limit 20",
        times,
        Some(Limit(0.2, 0.8)),
    );

    let times = measure(
        &bench,
        &[
            "list",
            "--no-refresh",
            "--query",
            "orphan() or broken_links()",
        ],
        0,
        lines(expected.orphans + expected.broken),
    );
    report.row(
        "list --no-refresh, orphan() or broken_links()",
        times,
        Some(Limit(0.6, 3.0)),
    );

    let links_to = format!("links_to('{}')", name_of(0));
    let times = measure(
        &bench,
        &["list", "--no-refresh", "--query", &links_to],
        0,
        lines(expected.linking_to_first),
    );
    report.row("list --no-refresh, links_to", times, None);

    let month = format!(
        "date_format(fm.date, 'YYYY-MM') = '{}-{:02}'",
        QUERIED_MONTH.0, QUERIED_MONTH.1
    );
    let times = measure(
        &bench,
        &["list", "--no-refresh", "--query", &month],
        0,
        lines(expected.in_queried_month),
    );
    report.row("list --no-refresh, date_format", times, None);

    let times = measure(&bench, &["tags"], 0, lines(expected.tags.len()));
    report.row("tags, with refresh", times, None);

    // Orphans are warnings, so only broken links make `check` fail.
    let check_code = i32::from(expected.broken > 0);
    let times = measure(&bench, &["check"], check_code, |bench| {
        let findings = bench.stdout();
        let count = |rule: &str| findings.lines().filter(|line| line.contains(rule)).count();
        assert_eq!(count(": error[broken-link]: "), expected.broken);
        assert_eq!(count(": warning[orphan]: "), expected.orphans);
        assert_eq!(
            findings.lines().count(),
            expected.broken + expected.orphans,
            "{findings}"
        );
    });
    report.row("check, nothing changed", times, Some(Limit(2.0, 10.0)));

    println!(
        "index size: {:.1} MiB",
        bench.index_bytes() as f64 / f64::from(1 << 20)
    );
    for args in [&full_build[..], &["list"]] {
        if let Some(bytes) = bench.peak_memory(args) {
            println!(
                "peak memory of `fzk {}`: {:.1} MiB",
                args.join(" "),
                bytes as f64 / f64::from(1 << 20)
            );
        }
    }

    // Last, because it changes the vault. Round 0 is the warm-up.
    let edited = EDITED_NOTES.min(notes);
    let mut times: Vec<Duration> = (0..=RUNS)
        .map(|round| {
            bench.edit(notes, round);
            let elapsed = bench.time(fzk(&["list"]), 0);
            lines(notes)(&bench);
            let query = format!("fm.title = 'edited round {round}'");
            bench.time(fzk(&["list", "--no-refresh", "--query", &query]), 0);
            lines(edited)(&bench);
            elapsed
        })
        .collect();
    times.remove(0);
    report.row("list after 100 edits", times, Some(Limit(1.5, 5.0)));

    assert!(
        report.missed.is_empty(),
        "missed targets:\n{}",
        report.missed.join("\n")
    );
}
