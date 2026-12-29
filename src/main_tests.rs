//! Every phase of a real run hands its helpers the run's deadline: the
//! helpers are replaced by ones that record what they were given.

use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use std::{env, process};

use super::*;
use target_gc::toml_subset::Config;

const DAY_SECS: u64 = 86_400;

/// Helpers that answer from fixed data and record the deadline each got.
struct Recording {
    root: PathBuf,
    /// The leftover trash delete and the evictions report the deadline cut
    /// them short.
    trash_stops: bool,
    /// `df` given exactly this deadline answers nothing.
    df_fails_by: Cell<Option<Instant>>,
    seen: RefCell<Vec<(&'static str, Instant)>>,
    dry_runs: RefCell<Vec<bool>>,
}

impl Recording {
    fn new(root: PathBuf) -> Recording {
        Recording {
            root,
            trash_stops: false,
            df_fails_by: Cell::new(None),
            seen: RefCell::new(Vec::new()),
            dry_runs: RefCell::new(Vec::new()),
        }
    }

    fn saw(&self, op: &'static str, at: Instant) {
        self.seen.borrow_mut().push((op, at));
    }

    fn deadlines(&self, op: &str) -> Vec<Instant> {
        self.seen
            .borrow()
            .iter()
            .filter(|(o, _)| *o == op)
            .map(|(_, at)| *at)
            .collect()
    }

    fn target(&self, name: &str, idle: Duration) -> Target {
        let project = self.root.join(name);
        let path = project.join("target");
        fs::create_dir_all(&path).expect("mkdir target");
        Target {
            path,
            project,
            last_activity: SystemTime::now() - idle,
        }
    }
}

fn backdate_tree(dir: &Path, ago: Duration) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            backdate_tree(&e.path(), ago);
        }
    }
    let _ = File::open(dir).and_then(|f| f.set_modified(SystemTime::now() - ago));
}

impl Ops for Recording {
    fn compactions(
        &self,
        _: &Settings,
        _: &Path,
        deadline: Instant,
        dry_run: bool,
    ) -> Vec<(PathBuf, Outcome)> {
        self.saw("compactions", deadline);
        self.dry_runs.borrow_mut().push(dry_run);
        Vec::new()
    }
    fn find(&self, walk: &Walk) -> discover::Found {
        self.saw("walk_until", walk.deadline);
        let old = self.target("old", Duration::from_secs(40 * DAY_SECS));
        let recent = self.target("recent", Duration::from_secs(60));
        let app = self.root.join("app");
        fs::create_dir_all(app.join("node_modules/pkg")).expect("mkdir node_modules");
        fs::write(app.join("package.json"), "{}").expect("package.json");
        backdate_tree(&app, Duration::from_secs(90 * DAY_SECS));
        discover::Found {
            targets: vec![old, recent],
            trash: vec![self.root.join(".target-gc-trash.x")],
            node_modules: vec![app.join("node_modules")],
            node_trash: vec![self.root.join("app/.target-gc-node-trash.x")],
            unreadable: 0,
            incomplete: false,
        }
    }
    fn volume_plans(
        &self,
        candidates: Vec<Candidate>,
        settings: &Settings,
        home: &Path,
        home_space: Space,
        now: SystemTime,
        deadline: Instant,
    ) -> Result<Vec<VolumePlan>, String> {
        self.saw("volume_plans", deadline);
        volume_plans(candidates, settings, home, home_space, now, deadline)
    }
    fn trim_plans(
        &self,
        _: &[&Target],
        _: SystemTime,
        _: &[Evidence],
        _: &[protect::Source],
        deadline: Instant,
    ) -> Vec<(Target, trim::TrimPlan)> {
        self.saw("trim_plans", deadline);
        vec![(
            self.target("recent", Duration::from_secs(60)),
            trim::TrimPlan::default(),
        )]
    }
    fn remove_trash(&self, _: &Path, until: Instant) -> Result<delete::Removed, String> {
        self.saw("remove_trash", until);
        Ok(if self.trash_stops {
            delete::Removed::Stopped
        } else {
            delete::Removed::All
        })
    }
    fn remove_node_trash(&self, _: &Path, until: Instant) -> Result<delete::Removed, String> {
        self.saw("remove_node_trash", until);
        Ok(delete::Removed::All)
    }
    fn snapshot(&self, deadline: Instant) -> Option<Vec<Evidence>> {
        self.saw("snapshot", deadline);
        Some(Vec::new())
    }
    fn allocated(&self, _: &Path, until: Instant) -> Option<u64> {
        self.saw("allocated", until);
        Some(1)
    }
    fn evict(
        &self,
        _: &Target,
        _: &[Evidence],
        _: &[String],
        until: Instant,
    ) -> Result<(), Refusal> {
        self.saw("evict", until);
        if self.trash_stops {
            return Err(Refusal::Stopped("renamed; the next run finishes it".into()));
        }
        Ok(())
    }
    fn space(&self, _: &Path, deadline: Instant) -> Option<Space> {
        self.saw("space", deadline);
        if self.df_fails_by.get() == Some(deadline) {
            return None;
        }
        Some(Space {
            total: 100 << 30,
            available: 1 << 30,
        })
    }
    fn trim(
        &self,
        _: &Path,
        _: &trim::TrimPlan,
        until: Instant,
    ) -> Result<(usize, Vec<String>), PathBuf> {
        self.saw("trim", until);
        Ok((0, Vec::new()))
    }
    fn remove_node(&self, _: &Target, until: Instant) -> Result<(), Refusal> {
        self.saw("remove_node", until);
        Ok(())
    }
    fn sweep(&self, _: &[Target], deadline: Instant) -> usize {
        self.saw("sweep", deadline);
        0
    }
    fn proposals(
        &self,
        _: &plan::Plan,
        _: &[Evidence],
        _: u64,
        deadline: Instant,
        _: SystemTime,
    ) -> (Vec<Proposal>, bool) {
        self.saw("proposals", deadline);
        (Vec::new(), false)
    }
}

fn scratch(name: &str) -> PathBuf {
    let root = env::temp_dir().join(format!("target-gc-{name}-{}", process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create scratch");
    root.canonicalize().expect("canonicalize scratch")
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    settings: Settings,
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        let root = scratch(name);
        let home = root.join("home");
        fs::create_dir_all(&home).expect("mkdir home");
        fs::create_dir_all(root.join("state")).expect("mkdir state");
        let file = root.join("config.toml");
        fs::write(
            &file,
            format!(
                "[target-gc]\nroots = [\"{}\"]\nmax_idle_days = \"30\"\n",
                root.display()
            ),
        )
        .expect("write config");
        let config = Config::read(&file).expect("read").expect("present");
        let settings = Settings::from_config(&config, &home).expect("settings");
        Fixture {
            root,
            home,
            settings,
        }
    }

    fn args(dry_run: bool) -> Args {
        Args {
            command: "run".into(),
            sub: None,
            paths: Vec::new(),
            config: None,
            dir: None,
            dry_run,
            quiet: true,
            json: false,
            sizes: false,
        }
    }

    fn run<'a>(&'a self, args: &'a Args, ops: &'a Recording) -> RealRun<'a> {
        RealRun {
            settings: &self.settings,
            home: &self.home,
            args,
            state_dir: self.root.join("state"),
            started: Instant::now(),
            compacted: Vec::new(),
            scanned: None,
            ops,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn every_phase_hands_its_helpers_the_runs_deadline() {
    let fx = Fixture::new("run-deadlines");
    let args = Fixture::args(false);
    let ops = Recording::new(fx.root.join("tree"));
    let mut real = fx.run(&args, &ops);
    let started = real.started;
    phases::run(&mut real, started, fx.settings.deadline);

    let deadline = started + fx.settings.deadline;
    let work = work_until(deadline);
    for op in [
        "compactions",
        "walk_until",
        "snapshot",
        "volume_plans",
        "trim_plans",
        "remove_trash",
        "remove_node_trash",
        "allocated",
        "evict",
        "space",
        "trim",
        "remove_node",
        "sweep",
        "proposals",
    ] {
        assert!(!ops.deadlines(op).is_empty(), "{op} never ran");
    }
    for (op, at) in ops.seen.borrow().iter() {
        let want = match *op {
            "walk_until" => phases::walk_until(started, fx.settings.deadline),
            // Deletes and the sizing before them leave the df after them its
            // share; the df before a trim comes out of the same share.
            "allocated" | "evict" | "trim" | "remove_node" => work,
            "space" => continue,
            _ => deadline,
        };
        assert_eq!(*at, want, "{op}");
    }
    let space = ops.deadlines("space");
    assert!(space.iter().all(|at| *at == deadline || *at == work));
    assert_eq!(space.first(), Some(&deadline), "the survey's df");
    assert_eq!(*ops.dry_runs.borrow(), [false]);
}

#[test]
fn a_stale_process_snapshot_is_taken_again_inside_the_work_share() {
    let fx = Fixture::new("run-refresh");
    let args = Fixture::args(false);
    let ops = Recording::new(fx.root.join("tree"));
    let mut real = fx.run(&args, &ops);
    let deadline = real.started + fx.settings.deadline;
    phases::Phases::scan(&mut real, deadline, deadline).expect("scan");
    let stale = Instant::now()
        .checked_sub(EVIDENCE_TTL + Duration::from_secs(1))
        .expect("uptime");
    real.scanned.as_mut().expect("scanned").evidence_at = stale;
    ops.seen.borrow_mut().clear();
    phases::Phases::evict(&mut real, deadline);
    real.scanned.as_mut().expect("scanned").evidence_at = stale;
    phases::Phases::node_modules(&mut real, deadline);
    let snapshots = ops.deadlines("snapshot");
    assert_eq!(snapshots.len(), 2, "one refresh per loop");
    assert!(snapshots.iter().all(|at| *at == work_until(deadline)));
}

#[test]
fn a_dry_run_hands_its_helpers_the_runs_deadline() {
    let fx = Fixture::new("run-dry");
    let args = Fixture::args(true);
    let ops = Recording::new(fx.root.join("tree"));
    let mut real = fx.run(&args, &ops);
    let started = real.started;
    phases::run(&mut real, started, fx.settings.deadline);
    let deadline = started + fx.settings.deadline;
    assert_eq!(
        ops.deadlines("compactions"),
        [deadline],
        "the dry run's report"
    );
    assert_eq!(ops.deadlines("proposals"), [deadline]);
    assert_eq!(
        *ops.dry_runs.borrow(),
        [true],
        "compactions told it is a dry run"
    );
    assert!(ops.deadlines("evict").is_empty(), "a dry run deleted");
}

#[test]
fn a_trim_whose_df_before_failed_reports_what_it_freed_as_unmeasured() {
    let fx = Fixture::new("run-trim-df");
    let args = Fixture::args(false);
    let ops = Recording::new(fx.root.join("tree"));
    let mut real = fx.run(&args, &ops);
    let started = real.started;
    // Only the df before a trim is given the work share alone.
    ops.df_fails_by
        .set(Some(work_until(started + fx.settings.deadline)));
    phases::run(&mut real, started, fx.settings.deadline);
    let record: Value = serde_json::from_str(
        &fs::read_to_string(fx.root.join("state/last-run.json")).expect("record"),
    )
    .expect("json");
    let log = record["detail"]["log"].as_array().expect("log");
    let trimmed = log
        .iter()
        .find(|e| e["trimmed"].is_string())
        .expect("trim entry");
    assert!(trimmed["freed"].is_null(), "{trimmed}");
}

#[test]
fn a_delete_the_deadline_cut_short_is_reported_as_stopped() {
    let fx = Fixture::new("run-stopped");
    let args = Fixture::args(false);
    let mut ops = Recording::new(fx.root.join("tree"));
    ops.trash_stops = true;
    let mut real = fx.run(&args, &ops);
    let started = real.started;
    phases::run(&mut real, started, fx.settings.deadline);
    let record: Value = serde_json::from_str(
        &fs::read_to_string(fx.root.join("state/last-run.json")).expect("record"),
    )
    .expect("json");
    let log = record["detail"]["log"].as_array().expect("log");
    let trash = log
        .iter()
        .find(|e| {
            e["trash"]
                .as_str()
                .is_some_and(|p| p.ends_with(".target-gc-trash.x"))
        })
        .expect("trash entry");
    assert!(trash["stopped"].is_string(), "{trash}");
    assert!(
        trash.get("error").is_none(),
        "reads like a success: {trash}"
    );
    let done = log
        .iter()
        .find(|e| {
            e["trash"]
                .as_str()
                .is_some_and(|p| p.ends_with("node-trash.x"))
        })
        .expect("node trash entry");
    assert!(
        done["error"].is_null() && done.get("stopped").is_none(),
        "{done}"
    );
    let evicted = log
        .iter()
        .find(|e| {
            e["stopped"]
                .as_str()
                .is_some_and(|p| p.ends_with("old/target"))
        })
        .expect("stopped eviction entry");
    assert!(evicted.get("refused").is_none(), "{evicted}");
}
