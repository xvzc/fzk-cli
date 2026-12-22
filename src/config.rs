//! Parses and validates `fzk.toml`.
//!
//! Every string in `Config`, `Settings`, `TagRule`, and `Override` is NFC. `Config::parse`
//! normalizes them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::error::Result;
use crate::field::FieldType;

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

impl Config {
    /// Reads `fzk.toml` in `root` and parses it. A missing file equals `parse("")`.
    #[expect(unused_variables)]
    pub fn load(root: &Path) -> Result<Config> {
        todo!()
    }

    /// Parses and validates the text of `fzk.toml`, and normalizes every string to NFC.
    #[expect(unused_variables)]
    pub fn parse(toml: &str) -> Result<Config> {
        todo!()
    }

    #[expect(unused_variables)]
    pub fn settings_for(&self, path_nfc: &str) -> Settings {
        todo!()
    }

    /// The position of the field in `fields`, which is `I` in its column name `fI`.
    #[expect(unused_variables)]
    pub fn field_index(&self, name: &str) -> Option<usize> {
        todo!()
    }

    /// Canonical text of everything that decides what is indexed.
    pub fn fingerprint(&self) -> String {
        todo!()
    }
}
