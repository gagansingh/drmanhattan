//! Reaching a worker: `ssh` with key-based auth only and one shared connection per worker,
//! and `rsync` over it.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::naming::shell_words;
use crate::paths;
use crate::workers::WorkerConfig;

/// What a command run on a worker printed, and its exit status (255: ssh itself failed).
pub(crate) struct Output {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl Output {
    /// The first line of what it said, for a reason line.
    pub(crate) fn first_line(&self) -> String {
        let text = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
        line.chars().take(200).collect()
    }
}

fn program(env: &str, default: &str) -> String {
    std::env::var(env).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

pub(crate) fn ssh_program() -> String {
    program("DRMANHATTAN_SSH", "ssh")
}

/// Homebrew's rsync when there is one: macOS's own may be an older one.
pub(crate) fn rsync_program() -> String {
    let found =
        ["/opt/homebrew/bin/rsync", "/usr/local/bin/rsync"].into_iter().find(|p| std::path::Path::new(p).exists());
    program("DRMANHATTAN_RSYNC", found.unwrap_or("rsync"))
}

/// Never a password prompt, a five-second connect timeout, a dead connection noticed within
/// half a minute, and one connection per worker shared by every command.
pub(crate) fn options() -> Vec<String> {
    let control: PathBuf = paths::home().join(".ssh/dmh-%C");
    let _ = crate::fsutil::ensure_private_dir(&paths::home().join(".ssh"));
    [
        "BatchMode=yes".to_string(),
        "ConnectTimeout=5".into(),
        "ServerAliveInterval=10".into(),
        "ServerAliveCountMax=3".into(),
        "ControlMaster=auto".into(),
        format!("ControlPath={}", control.display()),
        "ControlPersist=60".into(),
    ]
    .into_iter()
    .flat_map(|o| ["-o".to_string(), o])
    .collect()
}

/// `ssh <worker> <argv>`, each word quoted for the worker's shell.
pub(crate) fn command(worker: &WorkerConfig, argv: &[String]) -> Command {
    let mut c = Command::new(ssh_program());
    c.args(options()).arg(&worker.ssh).arg(shell_words(argv));
    c
}

/// The worker's `drmanhattan` with `args`.
pub(crate) fn drmanhattan(worker: &WorkerConfig, args: &[&str]) -> Vec<String> {
    std::iter::once(worker.program()).chain(args.iter().copied()).map(String::from).collect()
}

/// Runs `argv` on the worker, with `input` on its stdin, for at most `limit`.
pub(crate) fn run(worker: &WorkerConfig, argv: &[String], input: Option<&str>, limit: Duration) -> Output {
    run_command(command(worker, argv), input, limit)
}

/// Runs a prepared command (ssh, or rsync over it) for at most `limit`; past it the
/// command is killed and the result is 255, as for a failed connection.
pub(crate) fn run_command(c: Command, input: Option<&str>, limit: Duration) -> Output {
    collect(c, input, limit, None)
}

/// The most a command of the user's may print; past it, its output is closed.
const MAX_PRINTED: u64 = 1 << 20;
/// How long a pipe may stay open once such a command has ended, when something it started
/// has left its process group and still holds it.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// Runs a command of the user's on this machine, as `run_command` does. It gets a process
/// group of its own, which ends with it, so nothing it leaves behind holds up the caller.
pub(crate) fn run_contained(mut c: Command, limit: Duration) -> Output {
    use std::os::unix::process::CommandExt;
    c.process_group(0);
    collect(c, None, limit, Some(MAX_PRINTED))
}

/// `contained` is the most to read from each pipe of a command that leads its own group.
fn collect(mut c: Command, input: Option<&str>, limit: Duration, contained: Option<u64>) -> Output {
    let failed = |e: String| Output { code: 255, stdout: String::new(), stderr: e };
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("could not run {:?}: {e}", c.get_program())),
    };
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
    }
    // Read both pipes on threads, so a chatty command cannot block on a full pipe.
    let max = contained.unwrap_or(u64::MAX);
    let out = child.stdout.take().map(|pipe| read_all(pipe, max));
    let err = child.stderr.take().map(|pipe| read_all(pipe, max));
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => break None,
        }
    };
    if contained.is_some() {
        crate::process::signal_group(child.id() as i32, libc::SIGKILL);
    }
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let text = |pipe: Option<Receiver<String>>| {
        let text = pipe.and_then(|p| if contained.is_some() { p.recv_timeout(PIPE_GRACE).ok() } else { p.recv().ok() });
        text.unwrap_or_default()
    };
    let (stdout, mut stderr) = (text(out), text(err));
    let code = match status {
        Some(s) => s.code().unwrap_or(255),
        None => {
            stderr = format!("no answer within {}s", limit.as_secs());
            255
        }
    };
    Output { code, stdout, stderr }
}

/// Reads a pipe to its end, or to `max` bytes, on a thread of its own.
fn read_all(pipe: impl Read + Send + 'static, max: u64) -> Receiver<String> {
    let (sender, text) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.take(max).read_to_end(&mut bytes);
        let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contained(script: &str, limit: u64) -> (Output, Duration) {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        let started = Instant::now();
        (run_contained(c, Duration::from_secs(limit)), started.elapsed())
    }

    #[test]
    fn what_a_contained_command_leaves_behind_ends_with_it() {
        let (out, took) = contained("sleep 300 & echo $!", 60);
        assert_eq!(out.code, 0);
        let pid: i32 = out.stdout.trim().parse().unwrap();
        assert!(took < Duration::from_secs(30), "it waited {took:?} for a process that holds its pipe");
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            // SAFETY: signal 0 only asks whether the process exists.
            unsafe { libc::kill(pid, 0) != 0 }
        });
        assert!(gone, "{pid} is still running");
    }

    #[test]
    fn a_contained_command_that_never_stops_printing_is_cut_off() {
        let (out, took) = contained("exec yes", 60);
        assert_eq!(out.stdout.len() as u64, MAX_PRINTED);
        assert!(took < Duration::from_secs(30), "its closed output ends it, not the limit ({took:?})");
    }
}
