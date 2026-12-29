//! A helper run under a deadline: both pipes read, the child killed and
//! reaped at the deadline.

use std::process::Command;
use std::time::{Duration, Instant};

use target_gc::bounded::{self, Ran};

fn sh(script: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script]);
    cmd
}

#[test]
fn stdout_stderr_and_the_exit_status_come_back() {
    let out = bounded::run(
        sh("echo out; echo err >&2; exit 3"),
        Duration::from_secs(10),
    )
    .expect("finished");
    assert!(!out.success);
    assert_eq!(out.stdout, "out\n");
    assert_eq!(out.stderr, "err\n");
}

#[test]
fn a_child_filling_both_pipes_does_not_stall() {
    // Past the 64 KiB a pipe buffers, on each pipe at once.
    let script = "head -c 200000 /dev/zero | tr '\\0' o; head -c 200000 /dev/zero | tr '\\0' e >&2";
    let started = Instant::now();
    let out = bounded::run(sh(script), Duration::from_secs(20)).expect("finished");
    assert!(out.success);
    assert_eq!(out.stdout.len(), 200_000);
    assert_eq!(out.stderr.len(), 200_000);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_child_past_its_timeout_is_killed() {
    let started = Instant::now();
    assert!(bounded::run(sh("exec sleep 30"), Duration::from_millis(200)).is_none());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_command_that_cannot_start_is_told_from_one_that_timed_out() {
    let missing = Command::new("/nonexistent/target-gc-helper");
    assert!(matches!(
        bounded::run_status(missing, Duration::from_secs(5)),
        Ran::NotStarted(_)
    ));
    assert!(matches!(
        bounded::run_status(sh("exec sleep 30"), Duration::from_millis(200)),
        Ran::TimedOut
    ));
}
