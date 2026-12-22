//! Runs each command once through the binary, on a small vault.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = r#"
orphans = "warn"

[frontmatter]
required = ["title"]

[frontmatter.types]
title = 'string'
date = 'date("YYYY-MM-DD")'
tags = 'list(string)'
"#;

const PEERING: &str = "---
title: Peering
date: 2026-12-02
tags: [topic/infra/aws, topic/go]
---
See [[routing]].
";

const ROUTING: &str = "---
title: Routing
date: 2026-11-30
tags: [topic/infra/aws, status/archived]
---
See [[vpc-peering]].
";

const LONELY: &str = "---
title: Lonely
date: 2026-12-10
---
";

struct Vault(PathBuf);

impl Vault {
    /// `name` must be unique among the tests.
    fn new(name: &str) -> Vault {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("smoke-{name}-{}", std::process::id()));
        fs::create_dir_all(root.join("notes")).unwrap();
        let vault = Vault(root);
        vault.write("fzk.toml", CONFIG);
        vault.write("notes/vpc-peering.md", PEERING);
        vault.write("notes/routing.md", ROUTING);
        vault.write("notes/lonely.md", LONELY);
        vault
    }

    fn write(&self, path: &str, content: &str) {
        fs::write(self.0.join(path), content).unwrap();
    }

    /// Runs in a folder below the root, so that every command has to find the root.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fzk"));
        command.args(args).current_dir(self.0.join("notes"));
        command
    }

    /// The exit code, stdout, and stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        read_output(self.command(args).output().unwrap())
    }

    /// Runs with a stdout that nobody reads.
    fn run_with_closed_pipe(&self, args: &[&str]) -> (i32, String, String) {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        let mut command = self.command(args);
        command.stdout(writer).stderr(Stdio::piped());
        read_output(command.spawn().unwrap().wait_with_output().unwrap())
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_output(output: Output) -> (i32, String, String) {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn index_prints_a_summary() {
    let vault = Vault::new("index");
    for args in [&["index"][..], &["index", "--force"]] {
        let (code, stdout, stderr) = vault.run(args);
        assert_eq!((code, stdout.as_str()), (0, ""), "{stderr}");
        // `fzk.toml` is indexed as an attachment.
        assert!(
            stderr.starts_with("indexed 4 changed, 0 removed in "),
            "{stderr}"
        );
    }
}

#[test]
fn list_prints_paths_or_json() {
    let vault = Vault::new("list");
    let paths = "notes/lonely.md\nnotes/routing.md\nnotes/vpc-peering.md\n";
    let success = |stdout: &str| (0, stdout.to_string(), String::new());
    assert_eq!(vault.run(&["list"]), success(paths));
    assert_eq!(
        vault.run(&[
            "list",
            "--format",
            "json",
            "--query",
            "fm.title = 'Peering'"
        ]),
        success(
            r#"[
{"path":"notes/vpc-peering.md","fm":{"date":"2026-12-02","tags":["topic/infra/aws","topic/go"],"title":"Peering"}}
]
"#
        )
    );
    assert_eq!(
        vault.run(&["list", "--format", "json", "--query", "limit 0"]),
        success("[]\n")
    );
}

#[test]
fn readme_queries_select_notes() {
    let vault = Vault::new("queries");
    for (query, expected) in [
        (
            "fm.tags has 'topic/infra/*' and not fm.tags has 'status/archived'",
            "notes/vpc-peering.md\n",
        ),
        (
            "fm.date > '2026-12-01' and fm.tags has any ('topic/go', 'topic/nix')",
            "notes/vpc-peering.md\n",
        ),
        (
            "links_to('vpc-peering') or orphan() order by fm.date desc limit 20",
            "notes/lonely.md\nnotes/routing.md\n",
        ),
        (
            "date_format(fm.date, 'YYYY-MM') = '2026-12'",
            "notes/lonely.md\nnotes/vpc-peering.md\n",
        ),
    ] {
        assert_eq!(
            vault.run(&["list", "--query", query]),
            (0, expected.to_string(), String::new()),
            "{query}"
        );
    }
}

#[test]
fn tags_prints_counts() {
    let vault = Vault::new("tags");
    let expected = "status/archived\t1\ntopic/go\t1\ntopic/infra/aws\t2\n";
    assert_eq!(
        vault.run(&["tags"]),
        (0, expected.to_string(), String::new())
    );
}

#[test]
fn check_fails_only_on_errors() {
    let vault = Vault::new("check");
    let warning = "notes/lonely.md: warning[orphan]: no links to or from other notes\n";
    assert_eq!(
        vault.run(&["check"]),
        (0, warning.to_string(), "0 errors, 1 warning\n".to_string())
    );

    vault.write(
        "notes/lonely.md",
        "---\ntitle: Lonely\n---\n[[a\u{1b}[31m]]\n",
    );
    let error =
        r"notes/lonely.md:4: error[broken-link]: no note or attachment is named `a\u{1b}[31m`";
    assert_eq!(
        vault.run(&["check"]),
        (
            1,
            format!("{error}\n{warning}"),
            "1 error, 1 warning\n".to_string()
        )
    );

    let (code, _, stderr) = vault.run_with_closed_pipe(&["check"]);
    assert_eq!((code, stderr.as_str()), (1, "1 error, 1 warning\n"));
}

#[test]
fn failures_exit_with_2() {
    let vault = Vault::new("failures");
    let query_error = "error: unknown field `fm.dat` at column 1
  fm.dat > '2026-12-01'
  ^^^^^^
help: queryable fields are fm.date, fm.tags, fm.title
";
    assert_eq!(
        vault.run(&["list", "--query", "fm.dat > '2026-12-01'"]),
        (2, String::new(), query_error.to_string())
    );
    assert!(
        !vault.0.join(".fzk").exists(),
        "a query must be checked before the index is refreshed"
    );
    assert_eq!(
        vault.run(&["list", "--query", "linked_by('nobody')"]),
        (
            2,
            String::new(),
            "error: no note is named `nobody` at column 11
  linked_by('nobody')
            ^^^^^^^^
"
            .to_string()
        )
    );
    assert_eq!(vault.run(&["list", "--unknown"]).0, 2);

    vault.write("fzk.toml", "unknown = 1\n");
    let (code, stdout, stderr) = vault.run(&["check"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.starts_with("error: fzk.toml: "), "{stderr}");
}

#[test]
fn no_refresh_needs_a_current_index() {
    let vault = Vault::new("no-refresh");
    for command in ["list", "tags"] {
        let (code, stdout, stderr) = vault.run(&[command, "--no-refresh"]);
        assert_eq!((code, stdout.as_str()), (2, ""));
        assert!(stderr.contains("run `fzk index`"), "{stderr}");
    }
    assert!(!vault.0.join(".fzk").exists());

    assert_eq!(vault.run(&["index"]).0, 0);
    vault.write("notes/new.md", "");
    for command in ["list", "tags"] {
        let (code, stdout, stderr) = vault.run(&[command, "--no-refresh"]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout.lines().count(), 3, "{stdout}");
        assert!(stderr.starts_with("index updated "), "{stderr}");
    }

    vault.write("fzk.toml", "exclude = ['notes/new.md']\n");
    let (code, stdout, stderr) = vault.run(&["list", "--no-refresh"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.contains("run `fzk index`"), "{stderr}");
}

#[test]
fn closed_pipe_is_quiet() {
    let vault = Vault::new("closed-pipe");
    for args in [
        &["list"][..],
        &["list", "--format", "json"],
        &["tags"],
        &["--help"],
    ] {
        assert_eq!(
            vault.run_with_closed_pipe(args),
            (0, String::new(), String::new()),
            "{args:?}"
        );
    }
}
