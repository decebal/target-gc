//! The order of one run's phases and the deadline each one is given.
//!
//! The binary implements [`Phases`] on the real machine; a test drives the
//! same order on a virtual clock. Every phase gets the run's own deadline and
//! must stop at it, so the run ends inside `deadline_secs`. The scan gets
//! what the compactions leave, and none at all when they leave it less than
//! [`crate::SCAN_SHARE`] ([`crate::scan_fits`]).

use std::time::{Duration, Instant};

use crate::scan_fits;

pub trait Phases {
    fn now(&self) -> Instant;
    fn compact(&mut self, deadline: Instant);
    /// The compactions left the scan too little: record that, end the run.
    fn scan_skipped(&mut self) -> i32;
    /// The walk stops at `walk_until`, its helpers at `deadline`.
    fn scan(&mut self, walk_until: Instant, deadline: Instant) -> Result<(), String>;
    fn failed(&mut self, error: &str) -> i32;
    /// A dry run reports what it would do and ends there.
    fn dry_run(&mut self, deadline: Instant) -> Option<i32>;
    fn trash(&mut self, deadline: Instant);
    fn evict(&mut self, deadline: Instant);
    fn trim(&mut self, deadline: Instant);
    fn node_modules(&mut self, deadline: Instant);
    fn sweep(&mut self, deadline: Instant);
    fn propose(&mut self, deadline: Instant);
    fn finish(&mut self) -> i32;
}

/// The walk gets three fifths of the deadline, so the process snapshot, the
/// evictions and the proposals always get the rest.
pub fn walk_until(started: Instant, deadline_secs: Duration) -> Instant {
    started + deadline_secs * 3 / 5
}

pub fn run(p: &mut dyn Phases, started: Instant, deadline_secs: Duration) -> i32 {
    let deadline = started + deadline_secs;
    let before = deadline.saturating_duration_since(p.now());
    p.compact(deadline);
    if !scan_fits(before, deadline.saturating_duration_since(p.now())) {
        return p.scan_skipped();
    }
    if let Err(e) = p.scan(walk_until(started, deadline_secs), deadline) {
        return p.failed(&e);
    }
    if let Some(code) = p.dry_run(deadline) {
        return code;
    }
    p.trash(deadline);
    p.evict(deadline);
    p.trim(deadline);
    p.node_modules(deadline);
    p.sweep(deadline);
    p.propose(deadline);
    p.finish()
}
