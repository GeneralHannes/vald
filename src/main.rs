//! vald: a remote shell over ssh where typing is instant.

mod commands;
mod config;
mod link;
mod shell;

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

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Shell on the host with instant local typing (the default)
    Sh { host: Option<String> },
    /// Plain ssh shell: every key goes over the network
    Tty { host: Option<String> },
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

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    let cfg = Config::load()?;
    let link = |positional: &Option<String>| -> Result<Link> {
        let wanted = positional.as_deref().or(cli.host.as_deref());
        Ok(Link::new(cfg.resolve(wanted)?, &cfg.persist))
    };

    Ok(match &cli.cmd {
        None => shell::run(&link(&None)?, &cfg.tty_commands)?,
        Some(Cmd::Sh { host }) => shell::run(&link(host)?, &cfg.tty_commands)?,
        Some(Cmd::Tty { host }) => commands::tty(&link(host)?),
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
        Some(Cmd::Config) => {
            println!("{}\n\n{}", config::config_path().display(), config::EXAMPLE);
            0
        }
    })
}
