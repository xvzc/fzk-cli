mod check;
mod config;
mod db;
mod error;
mod field;
mod index;
mod links;
mod note;
mod output;
mod parallel;
mod query;
mod text;
mod vault;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use rusqlite::Connection;

use crate::check::Severity;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::output::Format;

const EXIT_FINDINGS: u8 = 1;
const EXIT_FAILURE: u8 = 2;

/// A fast index and rule checker for a Markdown Zettelkasten vault
#[derive(Parser)]
#[command(name = "fzk", version, disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Update the index from changed files
    Index {
        /// Rebuild the whole index
        #[arg(long)]
        force: bool,
    },
    /// Print notes that match filters
    List {
        /// Select, sort, and limit notes; without it, every note is listed
        #[arg(long)]
        query: Option<String>,
        /// Set the output format
        #[arg(long, value_enum, default_value_t = Format::Path)]
        format: Format,
        /// Skip the check for changed files and print the index age to stderr
        #[arg(long)]
        no_refresh: bool,
    },
    /// Print each tag with its note count
    Tags {
        /// Skip the check for changed files and print the index age to stderr
        #[arg(long)]
        no_refresh: bool,
    },
    /// Check vault rules; exits with 1 when it finds errors
    Check,
}

fn main() -> ExitCode {
    let result = match Cli::try_parse() {
        Ok(cli) => run(cli.command),
        Err(usage) if usage.use_stderr() => {
            // Nothing is left to do when stderr is closed.
            let _ = usage.print();
            return ExitCode::from(EXIT_FAILURE);
        }
        // `--help` and `--version`.
        Err(text) => output::to_stdout(|_| text.print().map_err(output::stdout_error))
            .map(|()| ExitCode::SUCCESS),
    };
    result.unwrap_or_else(|error| {
        output::print_error(&error);
        ExitCode::from(EXIT_FAILURE)
    })
}

fn run(command: Command) -> Result<ExitCode> {
    let vault = Vault::find()?;
    match command {
        Command::Index { force } => update_index(&vault, force)?,
        Command::List {
            query,
            format,
            no_refresh,
        } => list_notes(&vault, query.as_deref().unwrap_or(""), format, no_refresh)?,
        Command::Tags { no_refresh } => list_tags(&vault, no_refresh)?,
        Command::Check => return check_vault(&vault),
    }
    Ok(ExitCode::SUCCESS)
}

struct Vault {
    root: PathBuf,
    config: Config,
}

impl Vault {
    /// The vault that holds the current directory.
    fn find() -> Result<Vault> {
        let current_dir = env::current_dir().map_err(|source| Error::Io {
            path: PathBuf::from("."),
            source,
        })?;
        let root = vault::find_root(&current_dir)?;
        let config = Config::load(&root)?;
        Ok(Vault { root, config })
    }

    /// Runs `read` in one read transaction, after refreshing the index unless `no_refresh`.
    fn read_index(
        &self,
        no_refresh: bool,
        read: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        let conn = self.open_index(no_refresh)?;
        let snapshot = conn.unchecked_transaction()?;
        if !db::is_current(&snapshot, &self.config)? {
            let message = if no_refresh {
                "the index does not fit fzk.toml or this version of fzk; run `fzk index` to rebuild it"
            } else {
                "another fzk process rebuilt the index with another configuration; run the command again"
            };
            return Err(Error::Index(message.to_string()));
        }
        if no_refresh {
            output::print_status(&output::age_text(index::age(&snapshot)?));
        }
        read(&snapshot)
    }

    fn open_index(&self, no_refresh: bool) -> Result<Connection> {
        if no_refresh {
            return db::open_existing(&self.root);
        }
        let (conn, _) = index::refresh(&self.root, &self.config, false)?;
        Ok(conn)
    }
}

fn update_index(vault: &Vault, force: bool) -> Result<()> {
    let started = Instant::now();
    let (_, stats) = index::refresh(&vault.root, &vault.config, force)?;
    output::print_status(&output::index_summary(&stats, started.elapsed()));
    Ok(())
}

fn list_notes(vault: &Vault, query: &str, format: Format, no_refresh: bool) -> Result<()> {
    let source = text::nfc(query);
    let query_error = |error| Error::Query {
        source: source.clone(),
        error,
    };
    // Before the refresh, so that a mistake in the query fails at once.
    let compiled = query::parse(&source)
        .and_then(|query| query::compile(&query, &vault.config))
        .map_err(query_error)?;

    vault.read_index(no_refresh, |conn| {
        compiled.check_names(conn)?.map_err(query_error)?;
        let mut statement = conn.prepare(&compiled.sql)?;
        let rows = statement.query(rusqlite::params_from_iter(&compiled.params))?;
        output::to_stdout(|out| output::write_notes(out, rows, format))
    })
}

fn list_tags(vault: &Vault, no_refresh: bool) -> Result<()> {
    let tags_field = vault.config.field_index("tags").map(|index| index as i64);
    vault.read_index(no_refresh, |conn| {
        // Each note has a tag at most once in `list_item`.
        let mut statement = conn.prepare(
            "SELECT value, count(*) FROM list_item WHERE field = ? GROUP BY value ORDER BY value",
        )?;
        let rows = statement.query([tags_field])?;
        output::to_stdout(|out| output::write_tags(out, rows))
    })
}

fn check_vault(vault: &Vault) -> Result<ExitCode> {
    let (conn, _) = index::refresh(&vault.root, &vault.config, false)?;
    let findings = check::run(&conn, &vault.config)?;
    output::to_stdout(|out| output::write_findings(out, &findings))?;
    if !findings.is_empty() {
        output::print_status(&output::finding_counts(&findings));
    }
    let has_errors = findings.iter().any(|f| f.severity == Severity::Error);
    Ok(if has_errors {
        ExitCode::from(EXIT_FINDINGS)
    } else {
        ExitCode::SUCCESS
    })
}
