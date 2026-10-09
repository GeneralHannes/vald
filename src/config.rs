//! The config file and how a host name turns into an ssh destination.
//!
//! ~/.config/vald/config.toml:
//!
//! ```toml
//! default = "linux"
//!
//! [hosts.linux]
//! ssh = "me@linux-box.local"
//!
//! [hosts.mac]
//! ssh = "me@macbook.local"
//! ```
//!
//! No config is needed at all: `vald sh me@server` works too.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Host used when none is named.
    pub default: Option<String>,
    #[serde(default)]
    pub hosts: BTreeMap<String, HostEntry>,
    /// Extra programs that need a real terminal (added to the built-in list).
    #[serde(default)]
    pub tty_commands: Vec<String>,
    /// Instant echo in full-screen programs: "adaptive" (default), "always" or "never".
    pub predict: Option<crate::pty::predict::Predict>,
    /// OpenSSH 9.5+ sends typed keys on a ~20 ms clock so that someone watching the
    /// network can't learn your typing rhythm. `false` turns that off: about 10 ms less
    /// per key in `vald tty` on a fast link, at the cost of that privacy. Unset: ssh's default.
    pub obscure_keystrokes: Option<bool>,
    /// "udp" makes `vald tty` use UDP mode by default (like `--udp`).
    pub transport: Option<String>,
    /// What plain `vald` opens: "line" (vald's line mode, the default) or "tty" (your
    /// own shell, e.g. zsh with its prompt and plugins, in a full terminal).
    pub mode: Option<Mode>,
    /// How long the shared connection stays open when idle (ssh ControlPersist).
    #[serde(default = "default_persist")]
    pub persist: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry {
    pub ssh: String,
    /// Per-host override of the top-level `mode`.
    pub mode: Option<Mode>,
    /// Per-host override of the top-level `transport`.
    pub transport: Option<String>,
}

/// What plain `vald` (no subcommand) opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// vald's line-mode shell (`vald sh`).
    #[default]
    Line,
    /// Your own login shell in a full terminal (`vald tty`).
    Tty,
}

/// A host ready to connect to.
#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    /// Short label shown in prompts and output prefixes.
    pub name: String,
    /// What to pass to ssh, or "local" to run on this machine (for trying things out).
    pub dest: String,
}

fn default_persist() -> String {
    "yes".into()
}

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// $XDG_CONFIG_HOME/vald, else ~/.config/vald: the same place on Linux and macOS.
pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("vald"),
        _ => home().join(".config/vald"),
    }
}

/// $XDG_STATE_HOME/vald, else ~/.local/state/vald: where history lives.
pub fn state_dir() -> PathBuf {
    match std::env::var_os("XDG_STATE_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("vald"),
        _ => home().join(".local/state/vald"),
    }
}

pub fn config_path() -> PathBuf {
    match std::env::var_os("VALD_CONFIG") {
        Some(p) => PathBuf::from(p),
        None => config_dir().join("config.toml"),
    }
}

pub const EXAMPLE: &str = r#"# ~/.config/vald/config.toml
default = "linux"

[hosts.linux]
ssh = "me@linux-box.local"

[hosts.mac]
ssh = "me@macbook.local"

# optional:
# predict = "adaptive"           # instant echo in vim etc: adaptive | always | never
# obscure_keystrokes = false     # ~10 ms faster keys in `vald tty`, but typing rhythm is visible on the wire
# persist = "yes"                # how long the shared connection stays open when idle: "yes" (until it drops), or e.g. "4h"
# tty_commands = ["k9s", "mc"]   # more programs that need a real terminal
"#;

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Config::parse(&text).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config {
                persist: default_persist(),
                ..Config::default()
            }),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(toml::from_str(text)?)
    }

    /// Turn what the user typed (a configured name, user@host, or nothing) into a Host.
    pub fn resolve(&self, wanted: Option<&str>) -> Result<Host> {
        let name = match wanted {
            Some(w) => w.to_string(),
            None => match (&self.default, self.hosts.len()) {
                (Some(d), _) => d.clone(),
                (None, 1) => self.hosts.keys().next().unwrap().clone(),
                _ => bail!(
                    "which host? Name one (`vald sh me@server`), or set a default in {}:\n\n{EXAMPLE}",
                    config_path().display()
                ),
            },
        };
        if let Some(entry) = self.hosts.get(&name) {
            return Ok(Host {
                name,
                dest: entry.ssh.clone(),
            });
        }
        if name == "local" {
            return Ok(Host {
                name: "local".into(),
                dest: "local".into(),
            });
        }
        // Not configured: use it as an ssh destination directly. Label: the bare host name.
        let after_user = name.rsplit('@').next().unwrap_or(&name);
        let label = after_user.split('.').next().unwrap_or(after_user);
        Ok(Host {
            name: label.to_string(),
            dest: name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config::parse(
            r#"
            default = "linux"
            [hosts.linux]
            ssh = "me@box.local"
            [hosts.mac]
            ssh = "me@mac.local"
            "#,
        )
        .unwrap()
    }

    #[test]
    fn named_host() {
        let h = cfg().resolve(Some("mac")).unwrap();
        assert_eq!(
            h,
            Host {
                name: "mac".into(),
                dest: "me@mac.local".into()
            }
        );
    }

    #[test]
    fn default_host() {
        assert_eq!(cfg().resolve(None).unwrap().dest, "me@box.local");
    }

    #[test]
    fn unconfigured_destination() {
        let h = cfg().resolve(Some("root@db1.example.com")).unwrap();
        assert_eq!(
            h,
            Host {
                name: "db1".into(),
                dest: "root@db1.example.com".into()
            }
        );
    }

    #[test]
    fn single_host_is_default() {
        let c = Config::parse("[hosts.only]\nssh = \"x@y\"").unwrap();
        assert_eq!(c.resolve(None).unwrap().name, "only");
    }

    #[test]
    fn no_host_is_an_error() {
        assert!(Config::default().resolve(None).is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(Config::parse("defualt = \"x\"").is_err());
    }

    #[test]
    fn mode_per_host_and_global() {
        let c = Config::parse(
            "mode = \"tty\"\n[hosts.a]\nssh = \"x\"\nmode = \"line\"\ntransport = \"udp\"",
        )
        .unwrap();
        assert_eq!(c.mode, Some(Mode::Tty));
        assert_eq!(c.hosts["a"].mode, Some(Mode::Line));
        assert_eq!(c.hosts["a"].transport.as_deref(), Some("udp"));
        assert!(Config::parse("mode = \"shell\"").is_err());
    }

    #[test]
    fn persist_defaults() {
        assert_eq!(Config::parse("").unwrap().persist, "yes");
    }
}
