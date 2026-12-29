//! Running a helper (`lsof`, `df`, `launchctl`) under a deadline.
//!
//! The caller owns the child for its whole life: it polls, and on the deadline
//! it kills AND waits. Reader threads hold only the output pipes, so a pipe
//! cannot fill and stall the child, and no thread owns the process —
//! a thread blocked in `output()` cannot enforce a deadline
//! (rules/process-ownership.md).

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct Finished {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// How a bounded run ended.
pub enum Ran {
    Finished(Finished),
    /// Killed at its timeout. It may have done part of its work.
    TimedOut,
    /// Never ran; the spawn error.
    NotStarted(String),
}

impl Ran {
    pub fn finished(self) -> Option<Finished> {
        match self {
            Ran::Finished(f) => Some(f),
            Ran::TimedOut | Ran::NotStarted(_) => None,
        }
    }
}

/// `None` when the command could not start or ran past `timeout`.
pub fn run(command: Command, timeout: Duration) -> Option<Finished> {
    run_status(command, timeout).finished()
}

pub fn run_status(mut command: Command, timeout: Duration) -> Ran {
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Ran::NotStarted(e.to_string()),
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Ran::NotStarted("no output pipes".into());
    };
    let out = drain(stdout);
    let err = drain(stderr);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let Some(status) = status else {
        return Ran::TimedOut;
    };
    Ran::Finished(Finished {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}
