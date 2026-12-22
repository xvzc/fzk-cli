//! Runs each command once through the binary, on a small vault.

mod common;

use std::io;
use std::process::{Command, Stdio};

use common::{Outcome, Vault, outcome};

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

/// `name` must be unique among the tests.
fn small_vault(name: &str) -> Vault {
    let vault = Vault::empty(&format!("smoke-{name}"));
    vault.write("fzk.toml", CONFIG);
    vault.write("notes/vpc-peering.md", PEERING);
    vault.write("notes/routing.md", ROUTING);
    vault.write("notes/lonely.md", LONELY);
    vault
}

/// Runs in a folder below the root, so that every command has to find the root.
fn command(vault: &Vault, args: &[&str]) -> Command {
    let mut command = vault.command(args);
    command.current_dir(vault.0.join("notes"));
    command
}

fn run(vault: &Vault, args: &[&str]) -> Outcome {
    outcome(command(vault, args).output().unwrap())
}

/// Runs with a stdout that nobody reads.
fn run_with_closed_pipe(vault: &Vault, args: &[&str]) -> Outcome {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let mut command = command(vault, args);
    command.stdout(writer).stderr(Stdio::piped());
    outcome(command.spawn().unwrap().wait_with_output().unwrap())
}

#[test]
fn index_prints_a_summary() {
    let vault = small_vault("index");
    for args in [&["index"][..], &["index", "--force"]] {
        let (code, stdout, stderr) = run(&vault, args);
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
    let vault = small_vault("list");
    let paths = "notes/lonely.md\nnotes/routing.md\nnotes/vpc-peering.md\n";
    let success = |stdout: &str| (0, stdout.to_string(), String::new());
    assert_eq!(run(&vault, &["list"]), success(paths));
    assert_eq!(
        run(
            &vault,
            &[
                "list",
                "--format",
                "json",
                "--query",
                "fm.title = 'Peering'"
            ]
        ),
        success(
            r#"[
{"path":"notes/vpc-peering.md","fm":{"date":"2026-12-02","tags":["topic/infra/aws","topic/go"],"title":"Peering"}}
]
"#
        )
    );
    assert_eq!(
        run(&vault, &["list", "--format", "json", "--query", "limit 0"]),
        success("[]\n")
    );
}

#[test]
fn readme_queries_select_notes() {
    let vault = small_vault("queries");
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
            run(&vault, &["list", "--query", query]),
            (0, expected.to_string(), String::new()),
            "{query}"
        );
    }
}

#[test]
fn tags_prints_counts() {
    let vault = small_vault("tags");
    let expected = "status/archived\t1\ntopic/go\t1\ntopic/infra/aws\t2\n";
    assert_eq!(
        run(&vault, &["tags"]),
        (0, expected.to_string(), String::new())
    );
}

#[test]
fn check_fails_only_on_errors() {
    let vault = small_vault("check");
    let warning = "notes/lonely.md: warning[orphan]: no links to or from other notes\n";
    assert_eq!(
        run(&vault, &["check"]),
        (0, warning.to_string(), "0 errors, 1 warning\n".to_string())
    );

    vault.write(
        "notes/lonely.md",
        "---\ntitle: Lonely\n---\n[[a\u{1b}[31m]]\n",
    );
    let error =
        r"notes/lonely.md:4: error[broken-link]: no note or attachment is named `a\u{1b}[31m`";
    assert_eq!(
        run(&vault, &["check"]),
        (
            1,
            format!("{error}\n{warning}"),
            "1 error, 1 warning\n".to_string()
        )
    );

    let (code, _, stderr) = run_with_closed_pipe(&vault, &["check"]);
    assert_eq!((code, stderr.as_str()), (1, "1 error, 1 warning\n"));
}

#[test]
fn failures_exit_with_2() {
    let vault = small_vault("failures");
    let query_error = "error: unknown field `fm.dat` at column 1
  fm.dat > '2026-12-01'
  ^^^^^^
help: queryable fields are fm.date, fm.tags, fm.title
";
    assert_eq!(
        run(&vault, &["list", "--query", "fm.dat > '2026-12-01'"]),
        (2, String::new(), query_error.to_string())
    );
    assert!(
        !vault.0.join(".fzk").exists(),
        "a query must be checked before the index is refreshed"
    );
    assert_eq!(
        run(&vault, &["list", "--query", "linked_by('nobody')"]),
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
    assert_eq!(run(&vault, &["list", "--unknown"]).0, 2);

    vault.write("fzk.toml", "unknown = 1\n");
    let (code, stdout, stderr) = run(&vault, &["check"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.starts_with("error: fzk.toml: "), "{stderr}");
}

#[test]
fn no_refresh_needs_a_current_index() {
    let vault = small_vault("no-refresh");
    for command in ["list", "tags"] {
        let (code, stdout, stderr) = run(&vault, &[command, "--no-refresh"]);
        assert_eq!((code, stdout.as_str()), (2, ""));
        assert!(stderr.contains("run `fzk index`"), "{stderr}");
    }
    assert!(!vault.0.join(".fzk").exists());

    assert_eq!(run(&vault, &["index"]).0, 0);
    vault.write("notes/new.md", "");
    for command in ["list", "tags"] {
        let (code, stdout, stderr) = run(&vault, &[command, "--no-refresh"]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout.lines().count(), 3, "{stdout}");
        assert!(stderr.starts_with("index updated "), "{stderr}");
    }

    vault.write("fzk.toml", "exclude = ['notes/new.md']\n");
    let (code, stdout, stderr) = run(&vault, &["list", "--no-refresh"]);
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert!(stderr.contains("run `fzk index`"), "{stderr}");
}

#[test]
fn closed_pipe_is_quiet() {
    let vault = small_vault("closed-pipe");
    for args in [
        &["list"][..],
        &["list", "--format", "json"],
        &["tags"],
        &["--help"],
    ] {
        assert_eq!(
            run_with_closed_pipe(&vault, args),
            (0, String::new(), String::new()),
            "{args:?}"
        );
    }
}
