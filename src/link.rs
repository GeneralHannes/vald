//! Building the commands that reach a host.
//!
//! Everything goes through the system `ssh`, so your keys, agent, ~/.ssh/config and
//! known_hosts all just work. Connection sharing (ControlMaster) means only the first
//! command pays for the handshake; the rest reuse one open connection.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use crate::config::{Host, home, state_dir};
use crate::mux;

#[derive(Clone)]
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
            format!("ControlPath={}", self.control_path().display()),
            "-o".into(),
            format!("ControlPersist={}", self.persist),
            // A shared connection that silently died (Wi-Fi change, laptop sleep) must not
            // leave new sessions hanging: notice within ~30 s and let the next one reconnect.
            "-o".into(),
            "ServerAliveInterval=10".into(),
            "-o".into(),
            "ServerAliveCountMax=3".into(),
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
        cmd.args(self.mux_args())
            .args(self.fast_connect_args())
            .args(opts)
            .arg(&self.host.dest);
        cmd
    }

    /// Have vald open the TCP connection for ssh, with TCP_NODELAY (see `net`). Not when
    /// your ssh config already routes this host through a ProxyCommand or ProxyJump:
    /// that always wins. Only consulted when ssh actually has to connect, and only once.
    fn fast_connect_args(&self) -> Vec<String> {
        // Shared connection up: ssh won't connect at all, so don't spend time checking.
        if !self.is_local() && std::os::unix::net::UnixStream::connect(self.control_path()).is_ok()
        {
            return Vec::new();
        }
        if std::env::var_os("VALD_PLAIN_CONNECT").is_some() || !self.connects_directly() {
            return Vec::new();
        }
        let Ok(exe) = std::env::current_exe() else {
            return Vec::new();
        };
        vec![
            "-o".into(),
            format!(
                "ProxyCommand={} __connect %h %p",
                sq(&exe.to_string_lossy())
            ),
            "-o".into(),
            "ProxyUseFdpass=yes".into(),
        ]
    }

    /// Does ssh reach this host directly (no ProxyCommand / ProxyJump in your config)?
    ///
    /// Asking ssh (`ssh -G`) costs ~5 ms, so the answer is kept in
    /// ~/.local/state/vald/connect/ and reused until an ssh config file changes, or for
    /// a day at most.
    fn connects_directly(&self) -> bool {
        let file = state_dir()
            .join("connect")
            .join(format!("{:016x}", self.dest_hash()));
        let stamp = ssh_config_stamp();
        let day = std::time::Duration::from_secs(24 * 3600);
        let recent = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < day));
        if recent
            && let Ok(saved) = std::fs::read_to_string(&file)
            && let Some((saved_stamp, answer)) = saved.split_once('\n')
            && saved_stamp == stamp
        {
            return answer.trim() == "direct";
        }
        let resolved = Command::new("ssh")
            .args(["-G", &self.host.dest])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = resolved else { return false };
        let proxied = String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.starts_with("proxycommand ") || l.starts_with("proxyjump "));
        let direct = out.status.success() && !proxied;
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let answer = if direct { "direct" } else { "proxied" };
        let _ = std::fs::write(&file, format!("{stamp}\n{answer}\n"));
        direct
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

    /// FNV-1a of the destination: tiny, stable across versions and platforms.
    fn dest_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.host.dest.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    /// Where the shared connection's socket lives: ~/.ssh/vald-<hash of the destination>.
    /// vald picks the name itself (rather than ssh's %C) so it can find the socket without
    /// asking ssh, which is what lets it skip starting ssh at all (see `mux`). Short, too:
    /// macOS caps socket paths at 104 bytes.
    pub fn control_path(&self) -> PathBuf {
        let h = self.dest_hash();
        let dir = home().join(".ssh");
        if !dir.exists() {
            let _ = std::fs::create_dir_all(&dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        dir.join(format!("vald-{h:016x}"))
    }

    /// Run `script` on the host with this process's own stdin/stdout/stderr, and return
    /// its exit code. Uses the shared connection directly when it's up.
    pub fn run_inherit(&self, script: &str) -> i32 {
        if !self.is_local()
            && let Ok(mut s) = mux::Session::open(&self.control_path(), script, false, [0, 1, 2])
        {
            return s.wait().unwrap_or(255);
        }
        self.script(&[], script)
            .status()
            .map(|s| s.code().unwrap_or(1))
            .unwrap_or(127)
    }

    /// Start `script` on the host with pipes for its input and output (stderr is ours).
    pub fn open_pipes(&self, script: &str) -> io::Result<Remote> {
        if !self.is_local() {
            let (in_r, in_w) = io::pipe()?;
            let (out_r, out_w) = io::pipe()?;
            let fds = [in_r.as_raw_fd(), out_w.as_raw_fd(), 2];
            if let Ok(session) = mux::Session::open(&self.control_path(), script, false, fds) {
                // The shared connection holds its own copies of the far ends now.
                drop((in_r, out_w));
                return Ok(Remote {
                    to: File::from(std::os::fd::OwnedFd::from(in_w)),
                    from: File::from(std::os::fd::OwnedFd::from(out_r)),
                    handle: Handle::Mux(session),
                });
            }
        }
        let mut child = self
            .script(&["-T"], script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let to = File::from(std::os::fd::OwnedFd::from(child.stdin.take().unwrap()));
        let from = File::from(std::os::fd::OwnedFd::from(child.stdout.take().unwrap()));
        Ok(Remote {
            to,
            from,
            handle: Handle::Child(child),
        })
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

/// Changes whenever an ssh config file (or a config.d folder) changes.
fn ssh_config_stamp() -> String {
    let h = home();
    [
        // Not ~/.ssh itself: vald's own sockets come and go there.
        h.join(".ssh/config"),
        h.join(".ssh/config.d"),
        PathBuf::from("/etc/ssh/ssh_config"),
        PathBuf::from("/etc/ssh/ssh_config.d"),
    ]
    .iter()
    .map(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_else(|| "-".into())
    })
    .collect::<Vec<_>>()
    .join(",")
}

/// A remote command started by `open_pipes`.
pub struct Remote {
    pub to: File,
    pub from: File,
    pub handle: Handle,
}

pub enum Handle {
    Child(Child),
    Mux(mux::Session),
}

impl Handle {
    /// End the remote command (if it's still going).
    pub fn end(self) {
        match self {
            Handle::Child(mut c) => {
                let _ = c.kill();
                let _ = c.wait();
            }
            // Closing the control socket makes the shared connection close the session.
            Handle::Mux(s) => drop(s),
        }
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
                mode: Default::default(),
                transport: Default::default(),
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
