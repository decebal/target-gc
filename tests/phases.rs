//! One run's phase order on a virtual clock: each phase gets the run's
//! deadline, the scan waits when the compactions took its share, and a run
//! whose every phase uses all it is given still ends inside `deadline_secs`.

use std::cell::Cell;
use std::time::{Duration, Instant};

use target_gc::phases::{self, Phases};
use target_gc::SCAN_SHARE;

/// Each phase takes `cost` of virtual time, or what is left before the
/// deadline it was given if that is less, as the real phases stop there.
struct Fake {
    start: Instant,
    elapsed: Cell<Duration>,
    compact_cost: Duration,
    cost: Duration,
    seen: Vec<(&'static str, Instant)>,
}

impl Fake {
    fn new(compact_cost: Duration, cost: Duration) -> Fake {
        Fake {
            start: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            compact_cost,
            cost,
            seen: Vec::new(),
        }
    }

    fn spend(&mut self, phase: &'static str, deadline: Instant, cost: Duration) {
        self.seen.push((phase, deadline));
        let left = deadline.saturating_duration_since(self.now());
        self.elapsed.set(self.elapsed.get() + cost.min(left));
    }

    fn names(&self) -> Vec<&'static str> {
        self.seen.iter().map(|(n, _)| *n).collect()
    }
}

impl Phases for Fake {
    fn now(&self) -> Instant {
        self.start + self.elapsed.get()
    }
    fn compact(&mut self, deadline: Instant) {
        self.spend("compact", deadline, self.compact_cost);
    }
    fn scan_skipped(&mut self) -> i32 {
        self.seen.push(("scan_skipped", self.now()));
        0
    }
    fn scan(&mut self, walk_until: Instant, deadline: Instant) -> Result<(), String> {
        self.seen.push(("walk_until", walk_until));
        self.spend("scan", deadline, self.cost);
        Ok(())
    }
    fn failed(&mut self, _: &str) -> i32 {
        2
    }
    fn dry_run(&mut self, _: Instant) -> Option<i32> {
        None
    }
    fn trash(&mut self, deadline: Instant) {
        self.spend("trash", deadline, self.cost);
    }
    fn evict(&mut self, deadline: Instant) {
        self.spend("evict", deadline, self.cost);
    }
    fn trim(&mut self, deadline: Instant) {
        self.spend("trim", deadline, self.cost);
    }
    fn node_modules(&mut self, deadline: Instant) {
        self.spend("node_modules", deadline, self.cost);
    }
    fn sweep(&mut self, deadline: Instant) {
        self.spend("sweep", deadline, self.cost);
    }
    fn propose(&mut self, deadline: Instant) {
        self.spend("propose", deadline, self.cost);
    }
    fn finish(&mut self) -> i32 {
        self.seen.push(("finish", self.now()));
        0
    }
}

const SECS_240: Duration = Duration::from_secs(240);

#[test]
fn every_phase_is_given_the_runs_deadline() {
    let mut fake = Fake::new(Duration::from_secs(1), Duration::from_secs(1));
    let start = fake.start;
    phases::run(&mut fake, start, SECS_240);
    assert_eq!(
        fake.names(),
        [
            "compact",
            "walk_until",
            "scan",
            "trash",
            "evict",
            "trim",
            "node_modules",
            "sweep",
            "propose",
            "finish"
        ]
    );
    for (name, at) in &fake.seen {
        match *name {
            "walk_until" => assert_eq!(*at, start + SECS_240 * 3 / 5),
            "finish" => {}
            _ => assert_eq!(*at, start + SECS_240, "{name}"),
        }
    }
}

#[test]
fn the_scan_waits_when_compaction_took_its_share() {
    let compact = SECS_240 - SCAN_SHARE + Duration::from_secs(1);
    let mut fake = Fake::new(compact, Duration::from_secs(1));
    let start = fake.start;
    phases::run(&mut fake, start, SECS_240);
    assert_eq!(fake.names(), ["compact", "scan_skipped"]);
}

#[test]
fn a_run_whose_every_phase_uses_all_it_is_given_ends_inside_its_deadline() {
    for secs in [240, 270] {
        let deadline = Duration::from_secs(secs);
        // Compaction uses the reserve; or nothing, and every later phase
        // runs to the deadline.
        for compact in [Duration::from_secs(225), Duration::ZERO] {
            let mut fake = Fake::new(compact, Duration::from_secs(300));
            let start = fake.start;
            phases::run(&mut fake, start, deadline);
            assert!(
                fake.now() <= start + deadline,
                "{secs}s, compaction {compact:?}: ended {:?} in",
                fake.now() - start
            );
        }
    }
}
