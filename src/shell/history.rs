//! Command history, one file per host: ~/.local/state/vald/history/<host>.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use crate::config::state_dir;

const KEEP: usize = 5000;

pub struct History {
    path: PathBuf,
}

impl History {
    pub fn for_host(name: &str) -> History {
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        History {
            path: state_dir().join("history").join(safe),
        }
    }

    pub fn load(&self) -> Vec<String> {
        let text = fs::read_to_string(&self.path).unwrap_or_default();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let skip = lines.len().saturating_sub(KEEP);
        lines.into_iter().skip(skip).collect()
    }

    /// Lines starting with a space aren't saved (like bash's ignorespace): handy for
    /// anything with a secret in it.
    pub fn append(&self, line: &str) {
        if line.starts_with(' ') || line.contains('\n') {
            return;
        }
        if let Some(dir) = self.path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}
