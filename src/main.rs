//! vald: a remote shell over ssh where typing is instant.

mod commands;
mod config;
mod link;
mod mux;
mod net;
mod pty;
mod shell;
mod term;
mod udp;

use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand};

use config::Config;
use link::Link;

#[derive(Parser)]
#[command(
    name = "vald",
    version,
    about = "A remote shell over ssh where typing is instant: you edit locally, the other machine runs it.",
    after_help = "With no command, `vald` opens a shell on the default host."
)]
struct Cli {
    /// Host: a name from the config, or any ssh destination (user@host)
    #[arg(short = 'H', long, global = true, env = "VALD_HOST")]
    host: Option<String>,

    /// Instant echo of typed keys in full-screen programs [default: adaptive]
    #[arg(long, global = true, value_enum, env = "VALD_PREDICT")]
    predict: Option<pty::predict::Predict>,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Shell on the host with instant local typing (the default)
    Sh { host: Option<String> },
    /// Full terminal on the host (like ssh -t) with instant typing in every program
    Tty {
        host: Option<String>,
        /// Over encrypted UDP, like mosh: best on very lossy links, survives roaming.
        /// Needs vald on the host (it copies itself there when it can).
        #[arg(long)]
        udp: bool,
        /// Run this instead of your login shell: `vald tty -- htop`
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Run a command on the host
    Run {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Run a command here AND on the host at once, output merged and labelled
    Both {
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Open the shared connection now (any command opens it anyway)
    Up { host: Option<String> },
    /// Close the shared connection
    Down { host: Option<String> },
    /// Is the shared connection open?
    Status { host: Option<String> },
    /// Compare a fresh ssh connection with vald's shared one
    Bench { host: Option<String> },
    /// List configured hosts
    Hosts,
    /// Show where the config file lives, with an example
    Config,
    /// (internal) ssh's ProxyCommand: open the TCP connection with TCP_NODELAY
    #[command(name = "__connect", hide = true)]
    Connect { host: String, port: u16 },
    /// (internal) the host side of UDP mode, started over ssh
    #[command(name = "__server", hide = true)]
    Server {
        #[arg(long)]
        rows: u16,
        #[arg(long)]
        cols: u16,
        #[arg(long)]
        term: String,
        #[arg(last = true)]
        command: Vec<String>,
    },
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("vald: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// `vald tty`: over UDP if asked (flag, or `transport = "udp"` for the host or globally),
/// otherwise over ssh.
fn tty(
    cfg: &Config,
    link: &Link,
    udp: bool,
    script: Option<&str>,
    predict: pty::predict::Predict,
) -> Result<i32> {
    let transport = cfg
        .hosts
        .get(&link.host.name)
        .and_then(|h| h.transport.as_deref())
        .or(cfg.transport.as_deref());
    if udp || transport == Some("udp") {
        udp::client::run(link, script, predict)
    } else {
        Ok(pty::run(link, script, predict)?.code)
    }
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    if let Some(Cmd::Server {
        rows,
        cols,
        term,
        command,
    }) = &cli.cmd
    {
        let command = (!command.is_empty()).then(|| command.join(" "));
        return udp::server::serve(udp::server::Args {
            rows: *rows,
            cols: *cols,
            term: term.clone(),
            command,
        });
    }
    if let Some(Cmd::Connect { host, port }) = &cli.cmd {
        // Runs inside ssh, before anything else: no config needed.
        net::connect_and_pass(host, *port, std::time::Duration::from_secs(15))
            .map_err(|e| anyhow::anyhow!("connect to {host} port {port}: {e}"))?;
        return Ok(0);
    }
    let cfg = Config::load()?;
    let link =
        |positional: &Option<String>| -> Result<Link> {
            let wanted = positional.as_deref().or(cli.host.as_deref());
            Ok(Link::new(cfg.resolve(wanted)?, &cfg.persist)
                .obscure_keystrokes(cfg.obscure_keystrokes))
        };

    let predict = cli.predict.or(cfg.predict).unwrap_or_default();

    Ok(match &cli.cmd {
        None => {
            let link = link(&None)?;
            let entry = cfg.hosts.get(&link.host.name);
            let mode = entry.and_then(|h| h.mode).or(cfg.mode).unwrap_or_default();
            if mode == config::Mode::Tty {
                tty(&cfg, &link, false, None, predict)?
            } else {
                shell::run(&link, &cfg.tty_commands, predict)?
            }
        }
        Some(Cmd::Sh { host }) => shell::run(&link(host)?, &cfg.tty_commands, predict)?,
        Some(Cmd::Tty { host, udp, command }) => {
            let script = (!command.is_empty()).then(|| command.join(" "));
            tty(&cfg, &link(host)?, *udp, script.as_deref(), predict)?
        }
        Some(Cmd::Run { command }) => commands::run(&link(&None)?, command),
        Some(Cmd::Both { command }) => commands::both(&link(&None)?, command),
        Some(Cmd::Up { host }) => commands::up(&link(host)?),
        Some(Cmd::Down { host }) => commands::control(&link(host)?, "exit"),
        Some(Cmd::Status { host }) => commands::control(&link(host)?, "check"),
        Some(Cmd::Bench { host }) => commands::bench(&link(host)?)?,
        Some(Cmd::Hosts) => {
            if cfg.hosts.is_empty() {
                println!("no hosts configured ({})", config::config_path().display());
            }
            for (name, h) in &cfg.hosts {
                let star = if cfg.default.as_deref() == Some(name) {
                    "*"
                } else {
                    " "
                };
                println!("{star} {name:<12} {}", h.ssh);
            }
            0
        }
        Some(Cmd::Connect { .. } | Cmd::Server { .. }) => unreachable!(),
        Some(Cmd::Config) => {
            println!("{}\n\n{}", config::config_path().display(), config::EXAMPLE);
            0
        }
    })
}
