//! The binary's scheduled-run output on a scratch home.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use common::scratch;

fn run(home: &Path, extra: &[&str]) -> Output {
    let roots = home.join("roots");
    fs::create_dir_all(&roots).expect("mkdir roots");
    let config = home.join("gc.toml");
    // A floor of 0 keeps the exit status independent of the host's free space.
    fs::write(
        &config,
        format!(
            "[target-gc]\nroots = [\"{}\"]\nkeep_free = \"0%\"\ntarget_free = \"0%\"\n",
            roots.display()
        ),
    )
    .expect("write config");
    let out = Command::new(env!("CARGO_BIN_EXE_target-gc"))
        .arg("run")
        .args(extra)
        .arg("--config")
        .arg(&config)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .output()
        .expect("run target-gc");
    assert!(out.status.success(), "{out:?}");
    out
}

#[test]
fn a_quiet_run_starts_its_log_with_the_time_in_rfc3339() {
    let home = scratch("cli-quiet");
    let out = run(&home, &["--quiet"]);
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    let first = stdout.lines().next().expect("a header line");
    let stamp = first.strip_prefix("run      ").expect(first);
    // 2026-12-29T10:00:00Z
    let b = stamp.as_bytes();
    assert_eq!(b.len(), 20, "{stamp}");
    assert_eq!(
        (b[4], b[7], b[10], b[13], b[16], b[19]),
        (b'-', b'-', b'T', b':', b':', b'Z'),
        "{stamp}"
    );
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn a_quiet_json_run_prints_only_json() {
    let home = scratch("cli-quiet-json");
    let out = run(&home, &["--quiet", "--json"]);
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    serde_json::from_str::<serde_json::Value>(&stdout).expect(&stdout);
    let _ = fs::remove_dir_all(&home);
}
