//! The one-shot subcommands: up, down, status, run, both, tty, bench.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use anyhow::{Result, bail};

use crate::link::Link;

fn code(status: std::io::Result<std::process::ExitStatus>) -> i32 {
    status.map(|s| s.code().unwrap_or(1)).unwrap_or(127)
}

pub fn up(link: &Link) -> i32 {
    if link.is_local() {
        return 0;
    }
    // -N: no remote command, -f: background once connected → just the shared connection.
    let rc = code(link.ssh(&["-N", "-f"]).status());
    if rc == 0 {
        eprintln!(
            "connected to {}: commands now reuse this connection",
            link.host.name
        );
    }
    rc
}

pub fn control(link: &Link, op: &str) -> i32 {
    if link.is_local() {
        return 0;
    }
    code(link.control(op).status())
}

pub fn tty(link: &Link) -> i32 {
    if link.is_local() {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".into());
        return code(Command::new(shell).status());
    }
    code(link.ssh(&["-t"]).status())
}

pub fn run(link: &Link, words: &[String]) -> i32 {
    code(link.script(&[], &words.join(" ")).status())
}

fn local_name() -> String {
    Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "here".into())
}

/// One write per line, so lines from different threads never interleave mid-line.
fn write_line(out: &mut impl Write, line: &str) {
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

/// Run `cmd`, printing each line with a coloured `[label]` in front.
fn labelled(mut cmd: Command, label: String, colour: &'static str) -> i32 {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{colour}[{label}]\x1b[0m could not start: {e}");
            return 127;
        }
    };
    let err = child.stderr.take().unwrap();
    let out = child.stdout.take().unwrap();
    let l = label.clone();
    // stderr gets its own thread so neither pipe can fill up and stall the other.
    let t = thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            write_line(
                &mut std::io::stderr(),
                &format!("{colour}[{l}]\x1b[0m {line}\n"),
            );
        }
    });
    for line in BufReader::new(out).lines().map_while(Result::ok) {
        write_line(
            &mut std::io::stdout(),
            &format!("{colour}[{label}]\x1b[0m {line}\n"),
        );
    }
    let _ = t.join();
    code(child.wait())
}

/// Run the same command here and there at once; lines arrive as they're printed.
pub fn both(link: &Link, words: &[String]) -> i32 {
    let line = words.join(" ");
    let mut here = Command::new("sh");
    here.args(["-c", &line]);
    let there = link.script(&[], &line);
    let (a_name, b_name) = (local_name(), link.host.name.clone());
    let a = thread::spawn(move || labelled(here, a_name, "\x1b[36m"));
    let b = thread::spawn(move || labelled(there, b_name, "\x1b[35m"));
    let (a, b) = (a.join().unwrap_or(1), b.join().unwrap_or(1));
    if a != 0 { a } else { b }
}

/// Time a trivial command over a fresh connection vs. the shared one.
pub fn bench(link: &Link) -> Result<i32> {
    if link.is_local() {
        bail!("bench needs a real host");
    }
    let time = |mut cmd: Command| -> Result<u128> {
        let start = Instant::now();
        let ok = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success();
        if !ok {
            bail!(
                "ssh to {} failed (try `ssh {}` to see why)",
                link.host.dest,
                link.host.dest
            );
        }
        Ok(start.elapsed().as_millis())
    };
    const RUNS: u128 = 5;
    let mut fresh = 0;
    for _ in 0..RUNS {
        let mut c = Command::new("ssh");
        c.args([
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            &link.host.dest,
            "true",
        ]);
        fresh += time(c)?;
    }
    time(link.script(&[], "true"))?; // make sure the shared connection exists
    let mut shared = 0;
    for _ in 0..RUNS {
        shared += time(link.script(&[], "true"))?;
    }
    println!("fresh ssh connection : {:>4} ms per command", fresh / RUNS);
    println!("vald (shared)      : {:>4} ms per command", shared / RUNS);
    Ok(0)
}
