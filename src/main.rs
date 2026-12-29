//! target-gc — evict idle Cargo build directories when the disk needs the
//! space. Argument parsing, the run loop, and printing; every decision lives in
//! the library so it can be tested.

mod setup;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, IsTerminal, Write};
use std::mem;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use target_gc::compact::{self, Outcome};
use target_gc::config::{self, Settings};
use target_gc::discover::{self, Walk};
use target_gc::disk::{self, Space};
use target_gc::evict::{self, Refusal};
use target_gc::liveness::{self, Evidence};
use target_gc::plan::{self, Candidate, Policy};
use target_gc::propose::{self, Proposal};
use target_gc::state::{self, Record};
use target_gc::{
    delete, human_age, human_bytes, node, phases, protect, scratch, trim, Hold, Target, DAY,
};

/// A process snapshot older than this is retaken before the next eviction.
const EVIDENCE_TTL: Duration = Duration::from_secs(20);

/// Approved evictions, one JSON object per line.
const APPROVED_LOG: &str = "approved.jsonl";

struct Args {
    command: String,
    sub: Option<String>,
    /// Every positional after the command.
    paths: Vec<PathBuf>,
    config: Option<PathBuf>,
    dir: Option<PathBuf>,
    dry_run: bool,
    quiet: bool,
    json: bool,
    sizes: bool,
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = parse_args(&argv);
    let Some(home) = config::home() else {
        eprintln!("target-gc: HOME is unset or not an absolute path; refusing to guess one");
        exit(2);
    };
    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| config::default_path(&home));

    match args.command.as_str() {
        "hook" => setup::hook(&config_path, &home),
        "install" => exit(setup::install_cmd(&config_path, &home, args.dry_run)),
        "uninstall" => exit(setup::uninstall_cmd(&home)),
        "skill" => exit(setup::skill_cmd(
            args.sub.as_deref(),
            args.dir.as_deref(),
            &home,
        )),
        "scan" | "run" | "propose" | "evict" | "review" | "compact" => {
            let settings = match Settings::load(&config_path, &home) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("target-gc: {e}");
                    exit(2);
                }
            };
            let code = match args.command.as_str() {
                "scan" => scan(&settings, &home, &args),
                "run" => run(&settings, &home, &args),
                "propose" => propose_cmd(&settings, &home, &args),
                "evict" => evict_paths(&settings, &home, &args.paths),
                "compact" => compact_cmd(&settings, &home, &args),
                _ => review(&settings, &home),
            };
            exit(code);
        }
        _ => {
            setup::print_help();
            exit(if args.command == "help" { 0 } else { 2 });
        }
    }
}

fn parse_args(argv: &[String]) -> Args {
    let mut args = Args {
        command: "help".into(),
        sub: None,
        paths: Vec::new(),
        config: None,
        dir: None,
        dry_run: false,
        quiet: false,
        json: false,
        sizes: false,
    };
    let mut positional = 0;
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" => args.config = it.next().map(PathBuf::from),
            "--dir" => args.dir = it.next().map(PathBuf::from),
            "--dry-run" => args.dry_run = true,
            "--quiet" => args.quiet = true,
            "--json" => args.json = true,
            "--sizes" => args.sizes = true,
            "-h" | "--help" => {
                args.command = "help".into();
                return args;
            }
            other if !other.starts_with('-') => {
                if positional == 0 {
                    args.command = other.to_string();
                } else {
                    args.sub.get_or_insert_with(|| other.to_string());
                    args.paths.push(PathBuf::from(other));
                }
                positional += 1;
            }
            other => {
                eprintln!("target-gc: unknown flag {other}");
                exit(2);
            }
        }
    }
    args
}

/// Everything a scan knows about the build directories on this machine.
struct Survey {
    space: Space,
    candidates: Vec<Candidate>,
    trash: Vec<PathBuf>,
    unreadable: usize,
    incomplete: bool,
    evidence: Vec<Evidence>,
    sources: Vec<protect::Source>,
    /// Project `node_modules` and what holds each, when anything does.
    node: Vec<(Target, Option<Hold>)>,
    node_trash: Vec<PathBuf>,
}

fn walk_deadline(started: Instant, settings: &Settings) -> Instant {
    phases::walk_until(started, settings.deadline)
}

/// The walk stops at `walk_until`; `df` and the process snapshot never run
/// past `deadline`, the run's own.
fn survey(
    ops: &dyn Ops,
    settings: &Settings,
    home: &Path,
    walk_until: Instant,
    deadline: Instant,
) -> Result<Survey, String> {
    let space = ops
        .space(home, deadline)
        .ok_or("could not read free space with /bin/df")?;
    let found = ops.find(&Walk {
        roots: &settings.roots,
        skip_paths: &settings.skip,
        max_depth: settings.max_depth,
        deadline: walk_until,
    });
    let evidence = ops
        .snapshot(deadline)
        .ok_or("could not list running processes, so nothing can be proven idle")?;
    let sources = protect::load_sources(&protect::service_dirs(home), &settings.scan_files);
    let candidates = found
        .targets
        .into_iter()
        .map(|target| {
            let hold = protect::protection(&target, home, &settings.protect, &sources)
                .or_else(|| liveness::hold(&target, &evidence, &settings.writers));
            let occupied = liveness::occupied(&target, &evidence);
            Candidate {
                target,
                hold,
                occupied,
            }
        })
        .collect();
    let node_deps = if settings.node_idle.is_some() {
        found
            .node_modules
            .into_iter()
            .map(|path| {
                let deps = node::at(path);
                let hold = node::hold(&deps, home, &settings.protect, &sources, &evidence);
                (deps, hold)
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Survey {
        space,
        candidates,
        trash: found.trash,
        unreadable: found.unreadable,
        incomplete: found.incomplete,
        evidence,
        sources,
        node: node_deps,
        node_trash: found.node_trash,
    })
}

/// Build directories a trim may touch: built recently, or held only because a
/// service names a file in them. A directory waiting to expire is left alone,
/// because a delete inside `deps/` restarts its idle clock.
fn trimmable(plan: &plan::Plan) -> Vec<&Target> {
    plan.recent
        .iter()
        .chain(
            plan.held
                .iter()
                .filter(|(_, h)| matches!(h, Hold::Referenced(_)))
                .map(|(t, _)| t),
        )
        .collect()
}

/// Planning stops at `deadline`; the targets it did not reach wait for the
/// next run. A set, not a scan of `evidence` per artifact: thousands of
/// artifacts against thousands of lsof entries ran one run to 1116 s.
fn trim_plans<'a>(
    targets: &[&'a Target],
    cutoff: SystemTime,
    evidence: &[Evidence],
    sources: &[protect::Source],
    deadline: Instant,
) -> Vec<(&'a Target, trim::TrimPlan)> {
    let in_use: HashSet<&Path> = evidence.iter().map(|e| e.path.as_path()).collect();
    let keep = |p: &Path| {
        let spelled = p.to_string_lossy();
        in_use.contains(p) || sources.iter().any(|s| s.text.contains(spelled.as_ref()))
    };
    targets
        .iter()
        .take_while(|_| Instant::now() < deadline)
        .filter(|t| liveness::held_lock(&t.path).is_none())
        .map(|t| (*t, trim::plan(&t.path, cutoff, &keep, deadline)))
        .filter(|(_, p)| !p.artifacts.is_empty())
        .collect()
}

fn policy(settings: &Settings, space: Space) -> Result<Policy, String> {
    let keep_free = settings.keep_free.resolve(space.total);
    let target_free = settings.target_free.resolve(space.total);
    if target_free < keep_free {
        return Err("target_free must not be below keep_free".into());
    }
    Ok(Policy {
        keep_free,
        target_free,
        min_idle: settings.min_idle,
        pressure_min_idle: settings.pressure_min_idle,
        max_idle: settings.max_idle,
    })
}

/// One volume's plan. Pressure belongs to a volume: evicting a build
/// directory frees space only on the volume it sits on, so a full external
/// drive is relieved from its own directories and the home volume's pressure
/// never costs a directory elsewhere.
struct VolumePlan {
    /// A path on the volume, for `df`.
    probe: PathBuf,
    space: Space,
    policy: Policy,
    plan: plan::Plan,
}

/// Candidates grouped by the volume they sit on, each planned against that
/// volume's free space. The home volume comes first.
fn volume_plans(
    candidates: Vec<Candidate>,
    settings: &Settings,
    home: &Path,
    home_space: Space,
    now: SystemTime,
    deadline: Instant,
) -> Result<Vec<VolumePlan>, String> {
    let dev_of = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
    let groups = plan::by_volume(candidates, home, &dev_of);
    let mut out = Vec::with_capacity(groups.len());
    for (
        i,
        plan::VolumeGroup {
            probe, candidates, ..
        },
    ) in groups.into_iter().enumerate()
    {
        let space = if i == 0 {
            home_space
        } else {
            // A volume df cannot read is planned without pressure: expiry
            // still applies, a guessed free-space figure never does.
            disk::space_until(&probe, deadline).unwrap_or(Space {
                total: 0,
                available: u64::MAX,
            })
        };
        let policy = policy(settings, space)?;
        let plan = plan::plan(candidates, &policy, space.available, now);
        out.push(VolumePlan {
            probe,
            space,
            policy,
            plan,
        });
    }
    Ok(out)
}

/// Every volume's plan as one, for the steps that do not depend on a
/// volume's free space: trims, proposals, the scratch sweep and the record.
fn merged(volumes: &[VolumePlan]) -> plan::Plan {
    let mut out = plan::Plan::default();
    for v in volumes {
        out.expired.extend(v.plan.expired.iter().cloned());
        out.queue.extend(v.plan.queue.iter().cloned());
        out.held.extend(v.plan.held.iter().cloned());
        out.young.extend(v.plan.young.iter().cloned());
        out.recent.extend(v.plan.recent.iter().cloned());
        out.pressure |= v.plan.pressure;
    }
    out
}

fn scan(settings: &Settings, home: &Path, args: &Args) -> i32 {
    let started = Instant::now();
    let s = match survey(
        &Machine,
        settings,
        home,
        walk_deadline(started, settings),
        started + settings.deadline,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("target-gc: {e}");
            return 2;
        }
    };
    let now = SystemTime::now();
    let rows: Vec<Value> = s
        .candidates
        .iter()
        .map(|c| {
            json!({
                "path": c.target.path,
                "idle_days": c.target.idle(now).as_secs() / 86_400,
                "held": c.hold.as_ref().map(Hold::describe),
                "allocated": args.sizes.then(|| discover::allocated_bytes(&c.target.path)),
            })
        })
        .collect();
    if args.json {
        println!(
            "{}",
            json!({ "available": s.space.available, "targets": rows })
        );
        return 0;
    }
    println!(
        "{} free of {}. {} Cargo build directories{}:",
        human_bytes(s.space.available),
        human_bytes(s.space.total),
        s.candidates.len(),
        if s.incomplete {
            " (scan hit its deadline)"
        } else {
            ""
        },
    );
    for (c, row) in s.candidates.iter().zip(&rows) {
        let size = row["allocated"]
            .as_u64()
            .map_or_else(String::new, |b| format!("{:>10}  ", human_bytes(b)));
        let status = c.hold.as_ref().map_or_else(
            || format!("idle {}", human_age(c.target.idle(now))),
            Hold::describe,
        );
        println!("  {size}{}  — {status}", c.target.path.display());
    }
    if s.unreadable > 0 {
        println!(
            "{} directories could not be read and were skipped.",
            s.unreadable
        );
    }
    0
}

fn run(settings: &Settings, home: &Path, args: &Args) -> i32 {
    let started = Instant::now();
    let state_dir = config::state_dir(home);

    let Some(_run_lock) = run_lock(&state_dir) else {
        if !args.quiet {
            println!("target-gc: another run is in progress");
        }
        return 0;
    };
    // The scheduled job appends to one log; this line dates what follows.
    if args.quiet && !args.json {
        println!("run      {}", state::rfc3339(state::now_secs()));
    }
    let mut real = RealRun {
        settings,
        home,
        args,
        state_dir,
        started,
        compacted: Vec::new(),
        scanned: None,
        ops: &Machine,
    };
    phases::run(&mut real, started, settings.deadline)
}

/// What the run's phases call on the machine, each given the time it must
/// stop by. `src/main_tests.rs` records those to prove every phase passes
/// the run's deadline on.
trait Ops {
    fn compactions(
        &self,
        settings: &Settings,
        state_dir: &Path,
        deadline: Instant,
        dry_run: bool,
    ) -> Vec<(PathBuf, Outcome)>;
    fn find(&self, walk: &Walk) -> discover::Found;
    fn volume_plans(
        &self,
        candidates: Vec<Candidate>,
        settings: &Settings,
        home: &Path,
        home_space: Space,
        now: SystemTime,
        deadline: Instant,
    ) -> Result<Vec<VolumePlan>, String>;
    fn trim_plans(
        &self,
        targets: &[&Target],
        cutoff: SystemTime,
        evidence: &[Evidence],
        sources: &[protect::Source],
        deadline: Instant,
    ) -> Vec<(Target, trim::TrimPlan)>;
    fn remove_trash(&self, trash: &Path, until: Instant) -> Result<delete::Removed, String>;
    fn remove_node_trash(&self, trash: &Path, until: Instant) -> Result<delete::Removed, String>;
    fn snapshot(&self, deadline: Instant) -> Option<Vec<Evidence>>;
    fn allocated(&self, path: &Path, until: Instant) -> Option<u64>;
    fn evict(
        &self,
        target: &Target,
        evidence: &[Evidence],
        writers: &[String],
        until: Instant,
    ) -> Result<(), Refusal>;
    fn space(&self, path: &Path, deadline: Instant) -> Option<Space>;
    fn trim(
        &self,
        path: &Path,
        plan: &trim::TrimPlan,
        until: Instant,
    ) -> Result<(usize, Vec<String>), PathBuf>;
    fn remove_node(&self, deps: &Target, until: Instant) -> Result<(), Refusal>;
    fn sweep(&self, recent: &[Target], deadline: Instant) -> usize;
    fn proposals(
        &self,
        plan: &plan::Plan,
        evidence: &[Evidence],
        min: u64,
        deadline: Instant,
        now: SystemTime,
    ) -> (Vec<Proposal>, bool);
}

struct Machine;

impl Ops for Machine {
    fn compactions(
        &self,
        settings: &Settings,
        state_dir: &Path,
        deadline: Instant,
        dry_run: bool,
    ) -> Vec<(PathBuf, Outcome)> {
        compactions(settings, state_dir, deadline, dry_run)
    }
    fn find(&self, walk: &Walk) -> discover::Found {
        discover::find(walk)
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
        volume_plans(candidates, settings, home, home_space, now, deadline)
    }
    fn trim_plans(
        &self,
        targets: &[&Target],
        cutoff: SystemTime,
        evidence: &[Evidence],
        sources: &[protect::Source],
        deadline: Instant,
    ) -> Vec<(Target, trim::TrimPlan)> {
        trim_plans(targets, cutoff, evidence, sources, deadline)
            .into_iter()
            .map(|(t, p)| (t.clone(), p))
            .collect()
    }
    fn remove_trash(&self, trash: &Path, until: Instant) -> Result<delete::Removed, String> {
        evict::remove_trash(trash, until)
    }
    fn remove_node_trash(&self, trash: &Path, until: Instant) -> Result<delete::Removed, String> {
        node::remove_trash(trash, until)
    }
    fn snapshot(&self, deadline: Instant) -> Option<Vec<Evidence>> {
        liveness::snapshot_until(deadline)
    }
    fn allocated(&self, path: &Path, until: Instant) -> Option<u64> {
        discover::allocated_bytes_until(path, Some(until))
    }
    fn evict(
        &self,
        target: &Target,
        evidence: &[Evidence],
        writers: &[String],
        until: Instant,
    ) -> Result<(), Refusal> {
        evict::evict(target, evidence, writers, until)
    }
    fn space(&self, path: &Path, deadline: Instant) -> Option<Space> {
        disk::space_until(path, deadline)
    }
    fn trim(
        &self,
        path: &Path,
        plan: &trim::TrimPlan,
        until: Instant,
    ) -> Result<(usize, Vec<String>), PathBuf> {
        trim::trim(path, plan, until)
    }
    fn remove_node(&self, deps: &Target, until: Instant) -> Result<(), Refusal> {
        node::remove(deps, until)
    }
    fn sweep(&self, recent: &[Target], deadline: Instant) -> usize {
        sweep_scratch(recent, deadline)
    }
    fn proposals(
        &self,
        plan: &plan::Plan,
        evidence: &[Evidence],
        min: u64,
        deadline: Instant,
        now: SystemTime,
    ) -> (Vec<Proposal>, bool) {
        proposals_from(plan, evidence, min, deadline, now)
    }
}

/// Deletes stop this long before the run's deadline, so the `df` after the
/// last one still measures what it gave back.
fn work_until(deadline: Instant) -> Instant {
    deadline.checked_sub(disk::DF_TIMEOUT).unwrap_or(deadline)
}

/// One run's phases on the real machine; [`phases::run`] orders them and
/// hands each the run's deadline.
struct RealRun<'a> {
    settings: &'a Settings,
    home: &'a Path,
    args: &'a Args,
    state_dir: PathBuf,
    started: Instant,
    compacted: Vec<(PathBuf, Outcome)>,
    scanned: Option<Scanned>,
    ops: &'a dyn Ops,
}

/// What the scan found, and what the phases after it did.
struct Scanned {
    now: SystemTime,
    space: Space,
    volumes: Vec<VolumePlan>,
    plan: plan::Plan,
    trims: Vec<(Target, trim::TrimPlan)>,
    node_due: Vec<Target>,
    node_held: usize,
    sources: Vec<protect::Source>,
    trash: Vec<PathBuf>,
    node_trash: Vec<PathBuf>,
    unreadable: usize,
    incomplete: bool,
    evidence: Vec<Evidence>,
    evidence_at: Instant,
    log: Vec<Value>,
    free: Vec<u64>,
    available: u64,
    evicted: usize,
    trimmed: usize,
    node_removed: usize,
    swept: usize,
    proposals: Vec<Proposal>,
    sizing_cut: bool,
}

impl Scanned {
    /// The process snapshot, taken again once it is [`EVIDENCE_TTL`] old.
    fn fresh_evidence(&mut self, ops: &dyn Ops, deadline: Instant) -> bool {
        if self.evidence_at.elapsed() <= EVIDENCE_TTL {
            return true;
        }
        match ops.snapshot(deadline) {
            Some(fresh) => {
                self.evidence = fresh;
                self.evidence_at = Instant::now();
                true
            }
            None => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evict_one(
        &mut self,
        ops: &dyn Ops,
        settings: &Settings,
        args: &Args,
        target: &Target,
        probe: &Path,
        available: &mut u64,
        deadline: Instant,
    ) -> bool {
        if !self.fresh_evidence(ops, work_until(deadline)) {
            return false;
        }
        let now = self.now;
        let allocated = ops.allocated(&target.path, work_until(deadline));
        let before = *available;
        let result =
            if target.idle(now) < settings.min_idle && liveness::occupied(target, &self.evidence) {
                Err(Refusal::Skipped(
                    "a process moved into the project since the scan".into(),
                ))
            } else {
                ops.evict(
                    target,
                    &self.evidence,
                    &settings.writers,
                    work_until(deadline),
                )
            };
        let after = ops.space(probe, deadline).map_or(before, |sp| sp.available);
        *available = after;
        let idle = human_age(target.idle(now));
        match result {
            Ok(()) => {
                let freed = after.saturating_sub(before);
                println!(
                    "evicted  {} (idle {idle}) — {} allocated, free space moved {}",
                    target.path.display(),
                    allocated.map_or_else(|| "?".to_string(), human_bytes),
                    human_bytes(freed)
                );
                self.log.push(json!({
                    "evicted": target.path,
                    "idle": idle,
                    "allocated": allocated,
                    "freed": freed,
                }));
                true
            }
            Err(refusal) => {
                let tag = match refusal {
                    Refusal::Failed(_) => "FAILED ",
                    Refusal::Stopped(_) => "stopped",
                    Refusal::Skipped(_) => "skipped",
                };
                if !args.quiet || tag == "FAILED " {
                    println!("{tag}  {} — {}", target.path.display(), refusal.reason());
                }
                self.log.push(refusal_entry(&target.path, &refusal));
                false
            }
        }
    }
}

impl phases::Phases for RealRun<'_> {
    fn now(&self) -> Instant {
        Instant::now()
    }

    // First: a scan uses nearly the whole deadline, so a compaction placed
    // after it would never fit. It returns space earlier runs freed, takes
    // time only when due, and the scan that hour gets what is left.
    fn compact(&mut self, deadline: Instant) {
        if !self.args.dry_run {
            self.compacted = self
                .ops
                .compactions(self.settings, &self.state_dir, deadline, false);
        }
    }

    fn scan_skipped(&mut self) -> i32 {
        scan_skipped(&self.state_dir, &self.compacted, self.started, self.args)
    }

    fn failed(&mut self, error: &str) -> i32 {
        fail(&self.state_dir, error, self.args)
    }

    fn scan(&mut self, walk_until: Instant, deadline: Instant) -> Result<(), String> {
        let settings = self.settings;
        let ops = self.ops;
        let s = survey(ops, settings, self.home, walk_until, deadline)?;
        let now = SystemTime::now();
        let volumes =
            ops.volume_plans(s.candidates, settings, self.home, s.space, now, deadline)?;
        let plan = merged(&volumes);
        let trims = settings.trim_after.map_or_else(Vec::new, |after| {
            ops.trim_plans(
                &trimmable(&plan),
                now - after,
                &s.evidence,
                &s.sources,
                deadline,
            )
        });
        let node_held = s.node.iter().filter(|(_, h)| h.is_some()).count();
        let node_due = settings
            .node_idle
            .map_or_else(Vec::new, |idle| node::expired(s.node, idle, now));
        let free = volumes.iter().map(|v| v.space.available).collect();
        self.scanned = Some(Scanned {
            now,
            space: s.space,
            volumes,
            plan,
            trims,
            node_due,
            node_held,
            sources: s.sources,
            trash: s.trash,
            node_trash: s.node_trash,
            unreadable: s.unreadable,
            incomplete: s.incomplete,
            evidence: s.evidence,
            evidence_at: Instant::now(),
            log: Vec::new(),
            free,
            available: 0,
            evicted: 0,
            trimmed: 0,
            node_removed: 0,
            swept: 0,
            proposals: Vec::new(),
            sizing_cut: false,
        });
        Ok(())
    }

    fn dry_run(&mut self, deadline: Instant) -> Option<i32> {
        if !self.args.dry_run {
            return None;
        }
        let (settings, state_dir, ops) = (self.settings, &self.state_dir, self.ops);
        let s = self.scanned.as_ref()?;
        let now = s.now;
        print_plan(&s.volumes, now, deadline);
        let trims: Vec<(&Target, trim::TrimPlan)> =
            s.trims.iter().map(|(t, p)| (t, p.clone())).collect();
        print_trims(&trims);
        if let Some(idle) = settings.node_idle {
            println!(
                "\nwould remove node_modules of projects idle past {} ({} held):",
                human_age(idle),
                s.node_held
            );
            if s.node_due.is_empty() {
                println!("  (none)");
            }
            for d in &s.node_due {
                println!("  {} (idle {})", d.path.display(), human_age(d.idle(now)));
            }
        }
        if let Some(min) = settings.bloat_min {
            let (items, _) = ops.proposals(&s.plan, &s.evidence, min, deadline, now);
            println!(
                "\nwould propose for approval (unused, {} or more):",
                human_bytes(min)
            );
            if items.is_empty() {
                println!("  (none)");
            }
            for p in &items {
                println!("  {}", propose::describe(p));
            }
        }
        print_compactions(&ops.compactions(settings, state_dir, deadline, true));
        Some(0)
    }

    fn trash(&mut self, deadline: Instant) {
        let ops = self.ops;
        let Some(s) = self.scanned.as_mut() else {
            return;
        };
        for trash in &s.trash {
            let result = ops.remove_trash(trash, deadline);
            s.log.push(trash_entry(trash, result));
        }
        for trash in &s.node_trash {
            let result = ops.remove_node_trash(trash, deadline);
            s.log.push(trash_entry(trash, result));
        }
    }

    fn evict(&mut self, deadline: Instant) {
        let (settings, args, ops) = (self.settings, self.args, self.ops);
        let Some(s) = self.scanned.as_mut() else {
            return;
        };
        let volumes = mem::take(&mut s.volumes);
        let mut free = mem::take(&mut s.free);
        for (v, available) in volumes.iter().zip(free.iter_mut()) {
            for target in &v.plan.expired {
                if Instant::now() >= work_until(deadline) {
                    break;
                }
                if s.evict_one(ops, settings, args, target, &v.probe, available, deadline) {
                    s.evicted += 1;
                }
            }
        }
        for (v, available) in volumes.iter().zip(free.iter_mut()) {
            for target in &v.plan.queue {
                if Instant::now() >= work_until(deadline)
                    || !plan::keep_evicting(&v.policy, v.plan.pressure, *available)
                {
                    break;
                }
                if s.evict_one(ops, settings, args, target, &v.probe, available, deadline) {
                    s.evicted += 1;
                }
            }
        }
        s.available = free[0];
        s.volumes = volumes;
        s.free = free;
    }

    fn trim(&mut self, deadline: Instant) {
        let (args, ops) = (self.args, self.ops);
        let Some(s) = self.scanned.as_mut() else {
            return;
        };
        let until = work_until(deadline);
        for (target, trim_plan) in &s.trims {
            if Instant::now() >= until {
                break;
            }
            if !target.path.is_dir() {
                continue;
            }
            let free = |by| ops.space(&target.project, by).map(|sp| sp.available);
            let before = free(until);
            let result = ops.trim(&target.path, trim_plan, until);
            // Either df failing leaves the change unmeasured, not zero or the
            // whole free space.
            let freed = before
                .zip(free(deadline))
                .map(|(before, after)| after.saturating_sub(before));
            match result {
                Ok((removed, errors)) => {
                    s.trimmed += removed;
                    if !args.quiet {
                        println!(
                            "trimmed  {} — {removed} superseded artifacts, {} allocated, free space moved {}",
                            target.path.display(),
                            human_bytes(trim_plan.allocated),
                            freed.map_or_else(|| "?".to_string(), human_bytes)
                        );
                    }
                    for e in &errors {
                        println!("FAILED   {e}");
                    }
                    s.log.push(json!({
                        "trimmed": target.path,
                        "artifacts": removed,
                        "allocated": trim_plan.allocated,
                        "freed": freed,
                        "errors": errors,
                    }));
                }
                Err(lock) => {
                    if !args.quiet {
                        println!(
                            "skipped  {} — build running (lock held: {})",
                            target.path.display(),
                            lock.display()
                        );
                    }
                    s.log
                        .push(json!({ "trim_refused": target.path, "lock": lock }));
                }
            }
        }
    }

    fn node_modules(&mut self, deadline: Instant) {
        let (settings, args, home, ops) = (self.settings, self.args, self.home, self.ops);
        let Some(s) = self.scanned.as_mut() else {
            return;
        };
        let node_due = mem::take(&mut s.node_due);
        for deps in &node_due {
            if Instant::now() >= work_until(deadline)
                || !s.fresh_evidence(ops, work_until(deadline))
            {
                break;
            }
            let before = s.available;
            let result = match node::hold(deps, home, &settings.protect, &s.sources, &s.evidence) {
                Some(h) => Err(Refusal::Skipped(h.describe())),
                None => ops.remove_node(deps, work_until(deadline)),
            };
            let after = ops.space(home, deadline).map_or(before, |sp| sp.available);
            s.available = after;
            let idle = human_age(deps.idle(s.now));
            match result {
                Ok(()) => {
                    s.node_removed += 1;
                    let freed = after.saturating_sub(before);
                    println!(
                        "removed  {} (project idle {idle}) — free space moved {}",
                        deps.path.display(),
                        human_bytes(freed)
                    );
                    s.log.push(
                        json!({ "node_modules_removed": deps.path, "idle": idle, "freed": freed }),
                    );
                }
                Err(refusal) => {
                    if !args.quiet || matches!(refusal, Refusal::Failed(_)) {
                        println!("skipped  {} — {}", deps.path.display(), refusal.reason());
                    }
                    s.log.push(refusal_entry(&deps.path, &refusal));
                }
            }
        }
        s.node_due = node_due;
    }

    fn sweep(&mut self, deadline: Instant) {
        let ops = self.ops;
        if let Some(s) = self.scanned.as_mut() {
            s.swept = ops.sweep(&s.plan.recent, deadline);
        }
    }

    fn propose(&mut self, deadline: Instant) {
        let (settings, ops) = (self.settings, self.ops);
        let Some(s) = self.scanned.as_mut() else {
            return;
        };
        if let Some(min) = settings.bloat_min {
            (s.proposals, s.sizing_cut) = ops.proposals(&s.plan, &s.evidence, min, deadline, s.now);
        }
        save_proposals(&self.state_dir, &s.proposals);
    }

    fn finish(&mut self) -> i32 {
        let (args, compacted, started) = (self.args, &self.compacted, self.started);
        let Some(s) = self.scanned.as_mut() else {
            return 2;
        };
        let compact_errors: Vec<String> = compacted
            .iter()
            .filter_map(|(i, o)| match o {
                Outcome::Failed(why) => Some(format!("compact {}: {why}", i.display())),
                _ => None,
            })
            .collect();
        let compact_failed = !compact_errors.is_empty();
        if !args.json && (!args.quiet || compact_failed) {
            print_compactions(compacted);
        }
        let proposed: u64 = s.proposals.iter().map(|p| p.allocated).sum();
        let available = s.available;
        s.free[0] = available;
        let still_low = s
            .volumes
            .iter()
            .zip(&s.free)
            .any(|(v, f)| v.plan.pressure && *f < v.policy.keep_free);
        let record = Record {
            finished_at: state::now_secs(),
            exit_code: i32::from(still_low || compact_failed),
            available_before: s.space.available,
            available_after: available,
            evicted: s.evicted,
            held: s.plan.held.len(),
            error: compact_failed.then(|| compact_errors.join("; ")),
        };
        let detail = json!({
            "log": s.log,
            "held": s.plan.held.iter().map(|(t, h)| json!({ "path": t.path, "why": h.describe() })).collect::<Vec<_>>(),
            "scratch_dirs_removed": s.swept,
            "artifacts_trimmed": s.trimmed,
            "node_modules_removed": s.node_removed,
            "node_modules_held": s.node_held,
            "proposed": s.proposals.len(),
            "proposed_allocated": proposed,
            "proposal_sizing_incomplete": s.sizing_cut,
            "compacted": compacted.iter().map(|(i, o)| o.to_json(i)).collect::<Vec<_>>(),
            "unreadable_dirs": s.unreadable,
            "scan_incomplete": s.incomplete,
            "seconds": started.elapsed().as_secs(),
        });
        let value = record.to_json(detail);
        if let Err(e) = state::write(&self.state_dir, &value) {
            eprintln!("target-gc: could not write the run record: {e}");
        }
        if args.json {
            println!("{value}");
        } else if !args.quiet || still_low {
            println!(
                "target-gc: {} → {} free; {} evicted, {} artifacts trimmed, \
                 {} node_modules removed, {} held{}",
                human_bytes(s.space.available),
                human_bytes(available),
                s.evicted,
                s.trimmed,
                s.node_removed,
                s.plan.held.len(),
                if still_low {
                    ". Still under the floor: everything left is in use, protected or recent"
                } else {
                    ""
                }
            );
        }
        if !args.json && !s.proposals.is_empty() && (!args.quiet || still_low) {
            println!(
                "target-gc: {} unused build directories ({}) wait for approval: `target-gc review`, \
                 or `target-gc propose` to list them",
                s.proposals.len(),
                human_bytes(proposed)
            );
        }
        record.exit_code
    }
}

/// `{"trash", "error"}` as before, or `{"trash", "stopped"}` for a delete
/// the deadline cut short.
fn trash_entry(trash: &Path, result: Result<delete::Removed, String>) -> Value {
    match result {
        Ok(delete::Removed::All) => json!({ "trash": trash, "error": null }),
        Ok(delete::Removed::Stopped) => json!({
            "trash": trash,
            "stopped": "the run's deadline came first; the next run finishes it",
        }),
        Err(e) => json!({ "trash": trash, "error": e }),
    }
}

/// A refusal in the run record: `stopped` for one the deadline cut short,
/// `refused` otherwise.
fn refusal_entry(path: &Path, refusal: &Refusal) -> Value {
    match refusal {
        Refusal::Stopped(r) => json!({ "stopped": path, "reason": r }),
        Refusal::Skipped(r) | Refusal::Failed(r) => json!({ "refused": path, "reason": r }),
    }
}

/// Build directories the run left in place, held by nothing and with no
/// process in their project, sized until `deadline`. The bool is true when
/// sizing stopped at the deadline.
fn proposals_from(
    plan: &plan::Plan,
    evidence: &[Evidence],
    bloat_min: u64,
    deadline: Instant,
    now: SystemTime,
) -> (Vec<Proposal>, bool) {
    let mut sized = Vec::new();
    let mut cut = false;
    for t in plan.young.iter().chain(&plan.queue).chain(&plan.expired) {
        if !t.path.is_dir() || liveness::occupied(t, evidence) {
            continue;
        }
        if Instant::now() >= deadline {
            cut = true;
            break;
        }
        let Some(bytes) = discover::allocated_bytes_until(&t.path, Some(deadline)) else {
            cut = true;
            break;
        };
        sized.push((t.clone(), bytes));
    }
    (propose::select(sized, bloat_min, now), cut)
}

fn save_proposals(state_dir: &Path, items: &[Proposal]) {
    let value = propose::to_json(state::now_secs(), items);
    if let Err(e) = state::write_file(state_dir, propose::FILE, &value) {
        eprintln!("target-gc: could not write the proposals: {e}");
    }
}

fn load_proposals(state_dir: &Path) -> Vec<Proposal> {
    state::read_file(state_dir, propose::FILE)
        .as_ref()
        .and_then(propose::from_json)
        .map(|(_, items)| items)
        .unwrap_or_default()
}

fn propose_cmd(settings: &Settings, home: &Path, args: &Args) -> i32 {
    let Some(bloat_min) = settings.bloat_min else {
        println!("target-gc: proposals are off (bloat_min_size = \"0\")");
        return 0;
    };
    let started = Instant::now();
    let s = match survey(
        &Machine,
        settings,
        home,
        walk_deadline(started, settings),
        started + settings.deadline,
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("target-gc: {e}");
            return 2;
        }
    };
    let policy = match policy(settings, s.space) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("target-gc: {e}");
            return 2;
        }
    };
    let now = SystemTime::now();
    let plan = plan::plan(s.candidates, &policy, s.space.available, now);
    let (items, cut) = proposals_from(
        &plan,
        &s.evidence,
        bloat_min,
        started + settings.deadline,
        now,
    );
    save_proposals(&config::state_dir(home), &items);
    if args.json {
        println!("{}", propose::to_json(state::now_secs(), &items));
        return 0;
    }
    println!(
        "{} free. Unused build directories of {} or more (no lock held, no process in the \
         project):",
        human_bytes(s.space.available),
        human_bytes(bloat_min)
    );
    if items.is_empty() {
        println!("  (none)");
    }
    for p in &items {
        println!("  {}", propose::describe(p));
    }
    if cut {
        println!("Sizing hit the deadline; directories after the cut were not measured.");
    }
    if !items.is_empty() {
        println!(
            "Approve with `target-gc evict <path>…` or `target-gc review`. Sizes are allocated \
             bytes; copy-on-write clones free less."
        );
    }
    0
}

/// Evict build directories a person approved. Every condition except age is
/// checked again here, from fresh evidence.
fn evict_paths(settings: &Settings, home: &Path, paths: &[PathBuf]) -> i32 {
    if paths.is_empty() {
        eprintln!("target-gc: name the build directories to evict: target-gc evict <path>…");
        return 2;
    }
    let deadline = Instant::now() + settings.deadline;
    let state_dir = config::state_dir(home);
    let sources = protect::load_sources(&protect::service_dirs(home), &settings.scan_files);
    let mut evidence = Vec::new();
    let mut evidence_at: Option<Instant> = None;
    let mut gone = Vec::new();
    let mut code = 0;
    for raw in paths {
        if evidence_at.is_none_or(|at| at.elapsed() > EVIDENCE_TTL) {
            let Some(fresh) = liveness::snapshot() else {
                eprintln!(
                    "target-gc: could not list running processes, so nothing can be proven unused"
                );
                return 2;
            };
            evidence = fresh;
            evidence_at = Some(Instant::now());
        }
        let path = fs::canonicalize(raw).unwrap_or_else(|_| raw.clone());
        let before = disk::space(home).map_or(0, |sp| sp.available);
        let result = propose::check(
            &path,
            home,
            &settings.protect,
            &sources,
            &evidence,
            &settings.writers,
        )
        .and_then(|t| {
            evict::evict(&t, &evidence, &settings.writers, deadline)
                .map_err(|r| r.reason().to_string())
        });
        let after = disk::space(home).map_or(before, |sp| sp.available);
        match result {
            Ok(()) => {
                let freed = after.saturating_sub(before);
                println!(
                    "evicted  {} — free space moved {}",
                    path.display(),
                    human_bytes(freed)
                );
                append_approved(
                    &state_dir,
                    &json!({
                        "evicted": path,
                        "freed": freed,
                        "at": state::now_secs(),
                    }),
                );
                gone.push(path);
            }
            Err(why) => {
                println!("refused  {} — {why}", path.display());
                code = 1;
            }
        }
    }
    if !gone.is_empty() {
        let left: Vec<Proposal> = load_proposals(&state_dir)
            .into_iter()
            .filter(|p| !gone.contains(&p.path))
            .collect();
        save_proposals(&state_dir, &left);
    }
    code
}

fn append_approved(state_dir: &Path, entry: &Value) {
    let line = format!("{entry}\n");
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state_dir.join(APPROVED_LOG))
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = written {
        eprintln!("target-gc: could not log the eviction: {e}");
    }
}

/// Ask, one directory at a time, about the proposals the last run or
/// `propose` saved.
fn review(settings: &Settings, home: &Path) -> i32 {
    if !std::io::stdin().is_terminal() {
        eprintln!(
            "target-gc: review asks on a terminal. From an agent: list with `target-gc propose`, \
             ask the user, then run `target-gc evict <path>…` on what they approve."
        );
        return 2;
    }
    let items: Vec<Proposal> = load_proposals(&config::state_dir(home))
        .into_iter()
        .filter(|p| p.path.is_dir())
        .collect();
    if items.is_empty() {
        println!("Nothing waits for approval. `target-gc propose` looks again.");
        return 0;
    }
    let mut approved = Vec::new();
    let mut lines = std::io::stdin().lock().lines();
    for p in &items {
        print!("{}\n  evict? [y/N/q] ", propose::describe(p));
        let _ = std::io::stdout().flush();
        let Some(Ok(answer)) = lines.next() else {
            break;
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => approved.push(p.path.clone()),
            "q" | "quit" => break,
            _ => {}
        }
    }
    if approved.is_empty() {
        return 0;
    }
    evict_paths(settings, home, &approved)
}

/// Orphaned rustc scratch older than a day, in recently built directories
/// that are not building right now. Idle directories are left alone: a delete
/// inside `deps/` moves its mtime, which would restart their idle clock and
/// postpone the expiry that reclaims far more.
fn sweep_scratch(recent: &[Target], deadline: Instant) -> usize {
    let cutoff = SystemTime::now() - DAY;
    recent
        .iter()
        .take_while(|_| Instant::now() < deadline)
        .filter(|t| t.path.is_dir() && liveness::held_lock(&t.path).is_none())
        .map(|t| scratch::sweep(&scratch::inspect(&t.path, cutoff, deadline), deadline).0)
        .sum()
}

fn compactions(
    settings: &Settings,
    state_dir: &Path,
    deadline: Instant,
    dry_run: bool,
) -> Vec<(PathBuf, Outcome)> {
    let _ = fs::create_dir_all(state_dir);
    compact::run(&compact::Options {
        images: &settings.compact_images,
        min: settings.compact_min,
        force_holders: &settings.compact_force_holders,
        state_dir,
        deadline,
        deadline_secs: settings.deadline,
        dry_run,
        runner: &compact::System,
    })
}

fn holder_names(holders: &[compact::Holder]) -> String {
    holders
        .iter()
        .map(|h| format!("pid {} ({})", h.pid, h.command))
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_compactions(items: &[(PathBuf, Outcome)]) {
    for (image, outcome) in items {
        let image = image.display();
        match outcome {
            Outcome::NotDue { estimate } => {
                println!(
                    "compact  {image} — not due, {} to give back",
                    human_bytes(*estimate)
                );
            }
            Outcome::Due { estimate, stopped } => {
                let stopped = if stopped.is_empty() {
                    String::new()
                } else {
                    format!(
                        ", stopping {} if the detach is refused",
                        holder_names(stopped)
                    )
                };
                println!(
                    "compact  {image} — would compact, up to {} to give back{stopped}",
                    human_bytes(*estimate)
                );
            }
            Outcome::Deferred(why) => println!("compact  {image} — deferred: {why}"),
            Outcome::Compacted {
                stopped,
                reclaimed,
                hidden,
                host_before,
                host_after,
            } => {
                let stopped = if stopped.is_empty() {
                    String::new()
                } else {
                    format!(" (stopped {} to detach it)", holder_names(stopped))
                };
                println!(
                    "compacted {image}{stopped} — {}; drive free space moved {}",
                    reclaimed.as_deref().unwrap_or("hdiutil reported no total"),
                    human_bytes(host_after.saturating_sub(*host_before))
                );
                print_hidden(hidden);
            }
            Outcome::Reattached { mount, hidden } => {
                println!(
                    "attached {image} again at {} (it was left detached)",
                    mount.display()
                );
                print_hidden(hidden);
            }
            Outcome::Failed(why) => println!("FAILED   compact {image} — {why}"),
        }
    }
}

fn print_hidden(hidden: &[PathBuf]) {
    for p in hidden {
        println!(
            "WARNING  {} was written while the image was detached; it is hidden under the volume now",
            p.display()
        );
    }
}

/// The compaction step alone, under the run lock so it never overlaps a run.
fn compact_cmd(settings: &Settings, home: &Path, args: &Args) -> i32 {
    let state_dir = config::state_dir(home);
    let quiet_json = |message: &str| {
        if args.json {
            println!("[]");
        } else {
            println!("target-gc: {message}");
        }
    };
    let Some(_lock) = run_lock(&state_dir) else {
        quiet_json("another run is in progress");
        return 0;
    };
    if settings.compact_images.is_empty() {
        quiet_json("compact_images is empty; nothing to compact");
        return 0;
    }
    let deadline = Instant::now() + settings.deadline;
    let items = compactions(settings, &state_dir, deadline, args.dry_run);
    if args.json {
        let list: Vec<Value> = items.iter().map(|(i, o)| o.to_json(i)).collect();
        println!("{}", Value::Array(list));
    } else {
        print_compactions(&items);
    }
    i32::from(items.iter().any(|(_, o)| o.is_failure()))
}

fn run_lock(state_dir: &Path) -> Option<File> {
    fs::create_dir_all(state_dir).ok()?;
    let file = File::create(state_dir.join("run.lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn fail(state_dir: &Path, error: &str, args: &Args) -> i32 {
    eprintln!("target-gc: {error}");
    let record = Record {
        finished_at: state::now_secs(),
        exit_code: 2,
        available_before: 0,
        available_after: 0,
        evicted: 0,
        held: 0,
        error: Some(error.to_string()),
    };
    let value = record.to_json(Value::Null);
    let _ = state::write(state_dir, &value);
    if args.json {
        println!("{value}");
    }
    2
}

/// A run whose compaction left the scan too little of the deadline: the
/// record says so and the next run scans.
fn scan_skipped(
    state_dir: &Path,
    compacted: &[(PathBuf, Outcome)],
    started: Instant,
    args: &Args,
) -> i32 {
    let errors: Vec<String> = compacted
        .iter()
        .filter_map(|(i, o)| match o {
            Outcome::Failed(why) => Some(format!("compact {}: {why}", i.display())),
            _ => None,
        })
        .collect();
    let record = Record {
        finished_at: state::now_secs(),
        exit_code: i32::from(!errors.is_empty()),
        available_before: 0,
        available_after: 0,
        evicted: 0,
        held: 0,
        error: (!errors.is_empty()).then(|| errors.join("; ")),
    };
    let detail = json!({
        "compacted": compacted.iter().map(|(i, o)| o.to_json(i)).collect::<Vec<_>>(),
        "scan_skipped": "compaction used the run's deadline; the next run scans",
        "seconds": started.elapsed().as_secs(),
    });
    let value = record.to_json(detail);
    if let Err(e) = state::write(state_dir, &value) {
        eprintln!("target-gc: could not write the run record: {e}");
    }
    if args.json {
        println!("{value}");
    } else {
        if !args.quiet || record.error.is_some() {
            print_compactions(compacted);
        }
        if !args.quiet {
            println!("target-gc: compaction used the run's deadline; the next run scans");
        }
    }
    record.exit_code
}

fn print_plan(volumes: &[VolumePlan], now: SystemTime, deadline: Instant) {
    for (i, v) in volumes.iter().enumerate() {
        if i > 0 {
            println!();
        }
        print_volume_plan(v, now, deadline);
    }
    println!(
        "Sizes are allocated bytes: an upper bound. Copy-on-write clones free less. \
         \"?\" is a size the run's deadline cut."
    );
}

fn print_volume_plan(v: &VolumePlan, now: SystemTime, deadline: Instant) {
    let (plan, policy, space) = (&v.plan, &v.policy, v.space);
    println!(
        "{} — {} free of {}, floor {}, target {}. {}",
        v.probe.display(),
        human_bytes(space.available),
        human_bytes(space.total),
        human_bytes(policy.keep_free),
        human_bytes(policy.target_free),
        if plan.pressure {
            "UNDER PRESSURE"
        } else {
            "no pressure"
        },
    );
    let line = |t: &Target| {
        format!(
            "{:>10}  {} (idle {})",
            discover::allocated_bytes_until(&t.path, Some(deadline))
                .map_or_else(|| "?".to_string(), human_bytes),
            t.path.display(),
            human_age(t.idle(now))
        )
    };
    println!("\nwould evict (idle past max_idle):");
    for t in &plan.expired {
        println!("  {}", line(t));
    }
    println!("\nwould evict under pressure, oldest first, until free space reaches the target:");
    if !plan.pressure {
        println!("  (none: free space is above the floor)");
    }
    for t in plan.queue.iter().filter(|_| plan.pressure) {
        println!("  {}", line(t));
    }
    println!("\nheld:");
    for (t, h) in &plan.held {
        println!("  {} — {}", t.path.display(), h.describe());
    }
    println!(
        "\nbuilt too recently to evict: {} (floor {}{})",
        plan.young.len(),
        human_age(policy.min_idle),
        if plan.pressure {
            format!(
                ", {} where no process sits in the project",
                human_age(policy.pressure_min_idle)
            )
        } else {
            String::new()
        }
    );
}

fn print_trims(trims: &[(&Target, trim::TrimPlan)]) {
    println!("\nwould trim superseded deps/ artifacts:");
    if trims.is_empty() {
        println!("  (none)");
    }
    let mut total = 0u64;
    for (t, p) in trims {
        total += p.allocated;
        println!(
            "  {:>10}  {} ({} artifacts)",
            human_bytes(p.allocated),
            t.path.display(),
            p.artifacts.len()
        );
    }
    if !trims.is_empty() {
        println!("  {:>10}  total", human_bytes(total));
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
