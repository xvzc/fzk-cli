//! A temporary vault, and the binary that runs in it.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

/// The exit code, stdout, and stderr.
pub type Outcome = (i32, String, String);

/// Removed on drop.
pub struct Vault(pub PathBuf);

impl Vault {
    /// `name` must be unique among the tests. The folder has no vault marker yet.
    pub fn empty(name: &str) -> Vault {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{name}-{}", std::process::id()));
        // A killed run with the same process ID can have left it.
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Vault(root)
    }

    /// Creates the missing parent folders.
    pub fn write(&self, path: &str, content: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Runs in the vault root.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fzk"));
        command.args(args).current_dir(&self.0);
        command
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn outcome(output: Output) -> Outcome {
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}
