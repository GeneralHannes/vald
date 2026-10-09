//! Building the commands that reach a host.
//!
//! Everything goes through the system `ssh`, so your keys, agent, ~/.ssh/config and
//! known_hosts all just work. Connection sharing (ControlMaster) means only the first
//! command pays for the handshake; the rest reuse one open connection.

use std::process::Command;

use crate::config::Host;

pub struct Link {
    pub host: Host,
    persist: String,
    /// `Some(false)`: ask ssh not to pace keystrokes (see `obscure_keystrokes` in the config).
    obscure_keystrokes: Option<bool>,
}

/// Does this ssh know `ObscureKeystrokeTiming` (OpenSSH 9.5+)? Older versions refuse to
/// start when given an option they don't know, so ask once before using it.
fn ssh_knows_obscure_keystrokes() -> bool {
    static KNOWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KNOWS.get_or_init(|| {
        Command::new("ssh")
            .args(["-G", "-o", "ObscureKeystrokeTiming=no", "localhost"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Wrap `s` in single quotes for a POSIX shell: ' becomes '\''.
pub fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Link {
    pub fn new(host: Host, persist: &str) -> Link {
        Link {
            host,
            persist: persist.to_string(),
            obscure_keystrokes: None,
        }
    }

    pub fn obscure_keystrokes(mut self, setting: Option<bool>) -> Link {
        self.obscure_keystrokes = setting;
        self
    }

    /// The "host" called `local` runs everything on this machine: handy for trying
    /// vald out, and for tests.
    pub fn is_local(&self) -> bool {
        self.host.dest == "local"
    }

    fn mux_args(&self) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-o".into(),
            "ControlMaster=auto".into(),
            // %C is a hash of user, host and port: short (macOS caps socket paths at 104 bytes).
            "-o".into(),
            "ControlPath=~/.ssh/vald-%C".into(),
            "-o".into(),
            format!("ControlPersist={}", self.persist),
        ];
        // On every call, not just tty ones: with a shared connection it's the process that
        // opened the connection that sends the keystrokes, so it must carry the setting too.
        if self.obscure_keystrokes == Some(false) && ssh_knows_obscure_keystrokes() {
            args.extend(["-o".into(), "ObscureKeystrokeTiming=no".into()]);
        }
        args
    }

    /// `ssh` to the host with connection sharing on. `opts` (like -T, -t, -N) must come
    /// before the destination, which is why they're passed in here.
    pub fn ssh(&self, opts: &[&str]) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.mux_args()).args(opts).arg(&self.host.dest);
        cmd
    }

    /// Run a shell script on the host.
    pub fn script(&self, opts: &[&str], script: &str) -> Command {
        if self.is_local() {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            cmd
        } else {
            let mut cmd = self.ssh(opts);
            cmd.arg("--").arg(script);
            cmd
        }
    }

    /// Talk to the shared connection itself: "check" or "exit".
    pub fn control(&self, op: &str) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.mux_args())
            .args(["-O", op])
            .arg(&self.host.dest);
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_quoting() {
        assert_eq!(sq("plain"), "'plain'");
        assert_eq!(sq("it's"), r"'it'\''s'");
    }

    #[test]
    fn options_come_before_destination() {
        let link = Link::new(
            Host {
                name: "b".into(),
                dest: "me@b".into(),
            },
            "4h",
        );
        let cmd = link.script(&["-T"], "echo hi");
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let t = args.iter().position(|a| a == "-T").unwrap();
        let d = args.iter().position(|a| a == "me@b").unwrap();
        assert!(t < d);
        assert_eq!(args.last().unwrap(), "echo hi");
    }
}
