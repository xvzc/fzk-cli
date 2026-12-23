# fzk

A fast index and rule checker for a Markdown Zettelkasten vault, written in Rust.

The package is `fzk-cli`; the command is `fzk`.

## Why

zk resolves links with a quadratic algorithm, so a full index of 100,000 notes did not
finish in 77 minutes. A prototype that resolves links through a hash map indexed the
same notes in under 4 seconds. fzk keeps only the features the vault needs.

## Installation

`fzk` builds from source, so it needs Rust and a C compiler for the bundled SQLite:

```bash
cargo install fzk-cli
```

To install the latest commit instead:

```bash
cargo install --git https://github.com/xvzc/fzk-cli
```

It is developed and tested on macOS. Windows is untested.

## Commands

| Command | Purpose |
| --- | --- |
| `fzk index` | Update the index from changed files; `--force` rebuilds it |
| `fzk list` | Print notes that match filters |
| `fzk tags` | Print each tag with its note count |
| `fzk check` | Check vault rules; exits with 1 when it finds errors |

The vault root is the current folder or its nearest parent with `fzk.toml`, or else the
nearest one with `.git`, unless you [name the vault](#vault-selection). Every `.md` file
in it is a note unless `exclude` lists it. Hidden files and folders and symbolic links
are skipped. `.gitignore` is not read.

### Vault Selection

To use a vault from any folder, name its root with `-C`, before or after the command
name:

```bash
fzk -C ~/second-brain list
```

The folder must itself have `fzk.toml` or `.git`; its parent folders are not searched.

### Exit Codes

Exit codes are 0 for success, 1 when `fzk check` finds errors, and 2 for any other
failure. Warnings do not fail.

### List Options

- `--query <query>` selects, sorts, and limits notes. Without it, every note is listed.
- `--format json|path` sets the output format; the default is `path`. Paths are
  relative to the vault root.
- `--no-refresh` skips the check for changed files and prints the index age to stderr.
  `fzk tags` takes it too.

### Tag Options

`fzk tags --query <condition>` counts only the notes that match. It takes the condition
of a query, without `order by` and `limit`:

```bash
fzk tags --query "path like 'para/*'"
```

### Query Syntax

A query has a condition, then `order by`, then `limit`. Each part is optional:

```bash
fzk list --query "fm.tags has 'topic/infra/*' and not fm.tags has 'status/archived'"
fzk list --query "fm.date > '2026-12-01' and fm.tags has any ('topic/go', 'topic/nix')"
fzk list --query "links_to('vpc-peering') or orphan() order by fm.date desc limit 20"
fzk list --query "date_format(fm.date, 'YYYY-MM') = '2026-12'"
```

| Syntax | Matches notes where |
| --- | --- |
| `=`, `!=`, `<`, `<=`, `>`, `>=` | A single-value field compares as stated |
| `fm.source in ('a', 'b')` | A single-value field equals one of the values |
| `fm.tags has 'a'` | A list field contains the value |
| `fm.tags has any ('a', 'b')` | A list field contains at least one of the values |
| `fm.tags has all ('a', 'b')` | A list field contains every value |
| `path like 'para/*'` | A text field or the path matches the pattern |
| `date_format(fm.date, 'YYYY-MM') = '2026-12'` | The date, written in the format, compares as stated |
| `exists(fm.source)` | The field is present |
| `links_to('x')` | The note links to note `x` |
| `linked_by('x')` | Note `x` links to the note |
| `orphan()` | The note has no links to or from other notes |
| `broken_links()` | The note has a link whose target does not exist |

- `fm.<field>` is a frontmatter field, and `path` is relative to the vault root.
- `not` binds tightest, then `and`, then `or`. Parentheses override this order.
- Keywords work in any letter case.
- Text and dates go in single quotes. Numbers, `true`, and `false` do not. Write a
  single quote inside text as `''`.
- `*` matches any text in `like` and `has` patterns. It cannot be escaped there; use `=`
  or `in` to match it literally.
- A comparison with a missing field is false, including `!=`, so `not fm.a = 'x'` also
  matches notes without `a`.
- A date field compares only with a full `'YYYY-MM-DD'` date. Use `date_format` for a
  month or a year. It gives text, which works with every comparison, `in`, and `like`.
- `date_format` uses `YYYY`, `MM`, and `DD`. When a note's date lacks a part that the
  format needs, the value counts as missing.
- A partial date sorts just before the first day it covers: `2017` comes before
  `2017-01-01`.
- `linked_by` with an unknown note is an error. `links_to` is an error only when nothing
  links to that name either.
- `order by` takes one or more fields, each with an optional `asc` or `desc`. Notes
  without the field come last. The default order is by path.
- Only the fields in `frontmatter.types` can be queried. Any other field is an error.

### Check Rules

These rules always apply:

| Rule | Result |
| --- | --- |
| A link to a note or an embedded attachment that does not exist | Error |
| A duplicate note file name | Error |
| Frontmatter that is not valid YAML | Error |

Links inside code blocks and inline code are ignored. Relative Markdown links to `.md`
files and images are checked too, but only wikilinks count in `links_to`, `linked_by`,
and `orphan`.

`fzk check` always checks the whole vault, as the files are on disk.

These rules apply only when `fzk.toml` turns them on:

| Rule | Setting | Result |
| --- | --- | --- |
| A missing required frontmatter field | `frontmatter.required` | Error |
| A frontmatter value of the wrong type | `frontmatter.types` | Error |
| A missing required tag | `tags.required` | Error |
| A tag prefix or value that is not allowed | `tags.values` | Error |
| A file name that is not kebab-case | `file_names` | Error |
| An orphan note | `orphans` | Warning |

## Configuration

`fzk` reads `fzk.toml` from the vault root. The file is optional. This example fits a
Zettelkasten and PARA vault:

```toml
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
```

- `exclude` lists files that are not notes. Only their links are checked.
- Paths in `exclude` and `[[override]]` are relative to the vault root, such as `daily/`.
  A leading `/` or `./` is an error.
- `file_names` is `"kebab-case"` or `"off"`, and `orphans` is `"warn"` or `"off"`.
- Every field in `frontmatter.required` must be in `frontmatter.types`.
- `tags.values` lists every allowed prefix. A list allows only its values,
  `"kebab-case"` checks each level of the value, and `"any"` allows everything.
- `kebab-case` means lowercase letters and digits joined by single hyphens. Letters
  without case, such as Hangul, are allowed: `인덱싱-성능.md` passes.
- `[[override]]` applies to notes under `path`. Matching overrides apply in order, each
  replacing only the settings it names. An override can set `file_names`, `orphans`,
  `frontmatter.required`, `tags.required`, and `tags.values`.
- An unknown key or type is an error, so a typo cannot turn a check off silently.

### Frontmatter Types

`frontmatter.types` lists the fields that `fzk` indexes, and the type of each. A missing
field passes the type check; `frontmatter.required` reports it instead.

| Type | Accepts |
| --- | --- |
| `string` | Text that is not empty, as written: `title: 1984` is valid |
| `number` | An integer or a decimal |
| `bool` | `true` or `false` |
| `date("<format>", ...)` | A real calendar date in any of the listed formats |
| `list(<type>)` | A list whose items all have the given type, such as `list(string)` |

- Date formats use `YYYY`, `MM`, and `DD`.
- Dates are checked as written in the file, so an unquoted `2017` matches `"YYYY"`.
- Write types in single quotes, so the double quotes in `date` need no escaping.
- Lists cannot contain lists.
- `tags` is always indexed, even when it is not listed.
- Without `frontmatter.types`, `title`, `date`, and `tags` are indexed but not
  type-checked.
- A value of the wrong type counts as missing in queries.
- Changing `frontmatter.types` or `exclude` rebuilds the index on the next run.

## Design

- Wikilinks resolve by file name only, since file names are unique in the vault. Each
  link is one indexed lookup by name, so a full index does not compare every link with
  every note.
- Change detection compares each file's size, modification time, and change time (ctime)
  with the index. Programs can restore the modification time after an edit, but not the
  change time. On Windows, `fzk` does not read the change time, so it misses an edit that
  keeps both the size and the modification time; `fzk index --force` picks it up. No
  daemon runs in the background. `fzk list` and `fzk tags` refresh the index first
  unless `--no-refresh` is given. `fzk check` always refreshes it.
- Files are parsed in parallel.
- The index is a SQLite database at `.fzk/index.db` in the vault root. It is a cache: it
  can be rebuilt from the notes at any time. `fzk` adds a `.gitignore` there to keep it
  out of Git.
- File names are compared in Unicode NFC, so Korean names match however macOS stores
  them.

## Non-Goals

- Note creation and templates: Claude writes files directly.
- Renames: `notesmd-cli move` handles them.
- Full-text search: `qmd search` or `rg` handles it. It may move into `fzk` later.
- An LSP server, fzf integration, editor launching, natural-language dates, and
  aliases.

## Development

```bash
devenv shell -- cargo build
devenv shell -- cargo nextest run
```

The scale benchmark generates a temporary vault and times the release binary:

```bash
FZK_SCALE=100000 devenv shell -- cargo nextest run --release --run-ignored only --no-capture
```

To release, set the new version in `Cargo.toml`, commit it, and push a matching tag such
as `v0.1.0`. GitHub Actions runs the tests on Linux and publishes to crates.io.

## License

[MIT](LICENSE)
