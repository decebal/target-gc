//! A run ends inside its deadline: the scan's helpers are cut to what the
//! compactions left, and a scan they left too little of waits a run.

use std::time::{Duration, Instant};

use target_gc::{disk, scan_fits, SCAN_SHARE};

#[test]
fn the_scan_waits_only_when_compaction_took_its_share() {
    let s = Duration::from_secs;
    // README.md and config.example.toml give the share in seconds.
    assert_eq!(SCAN_SHARE, s(70));
    assert!(scan_fits(s(240), s(240)));
    assert!(scan_fits(s(240), SCAN_SHARE));
    assert!(!scan_fits(s(240), SCAN_SHARE - s(1)));
    // A deadline shorter than the share from the start still scans.
    assert!(scan_fits(s(60), s(60)));
}

#[test]
fn df_never_runs_past_the_deadline() {
    let dir = std::env::temp_dir();
    assert!(disk::space_until(&dir, Instant::now() + Duration::from_secs(10)).is_some());
    assert_eq!(disk::space_until(&dir, Instant::now()), None);
}

/// Linux reads `/proc` instead of running lsof.
#[cfg(target_os = "macos")]
#[test]
fn the_process_snapshot_never_runs_past_the_deadline() {
    let started = Instant::now();
    assert!(target_gc::liveness::snapshot_until(Instant::now()).is_none());
    assert!(started.elapsed() < Duration::from_secs(5));
}
