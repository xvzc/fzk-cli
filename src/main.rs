// Temporary: most items have no caller until step 5 adds the CLI and removes this.
#![allow(dead_code)]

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

fn main() {
    println!("fzk {}", env!("CARGO_PKG_VERSION"));
}
