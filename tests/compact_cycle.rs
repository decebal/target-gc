//! A whole compaction cycle against scripted `hdiutil`, `lsof`, `ps` and
//! `kill`, on a virtual clock: what is detached, who is signalled, what the
//! state file keeps, and that every helper ends inside the run's deadline.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use common::scratch;
use target_gc::bounded::{Finished, Ran};
use target_gc::compact::{self, Holder, Outcome, Runner, State};

const RA: &str = "rust-analyzer-proc-macro-srv";

#[derive(Clone, Copy)]
enum Detach {
    Done,
    Refused,
    /// Killed at its timeout, then completes after this many `hdiutil info`
    /// calls.
    Late(usize),
}

enum Attach {
    Done,
    Fails(&'static str),
    TimesOut,
    NotStarted,
    /// Succeeds, but the volume lands at another mount point.
    Elsewhere(PathBuf),
}

#[derive(Default)]
struct World {
    image: PathBuf,
    mount: PathBuf,
    attached: Option<PathBuf>,
    detach_late: Option<usize>,
    /// Answers for the next `hdiutil info` calls; `None` = no answer. Once
    /// empty, info reports `attached`.
    info: VecDeque<Option<()>>,
    detach: VecDeque<Detach>,
    lsof: VecDeque<Vec<(u32, &'static str)>>,
    attach: VecDeque<Attach>,
    /// pid → what `ps -o comm=` prints for it.
    procs: BTreeMap<u32, String>,
    /// Processes that exit on SIGTERM.
    obey_term: bool,
    /// `kill` delivers, then is cut off at its timeout.
    kill_times_out: bool,
    killed: Vec<u32>,
    /// Attached, but its volume is not mounted.
    no_volume: bool,
    /// `du` times out once the image has been compacted.
    du_fails_after_compact: bool,
    compacted: bool,
}

fn ok(stdout: &str) -> Ran {
    Ran::Finished(Finished {
        success: true,
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

fn failed(stderr: &str) -> Ran {
    Ran::Finished(Finished {
        success: false,
        stdout: String::new(),
        stderr: stderr.into(),
    })
}

impl World {
    fn info_text(&self) -> String {
        if self.no_volume {
            return format!(
                "framework : 1\n================================================\nimage-path      : {}\n/dev/disk9\tGUID_partition_scheme\t\n",
                self.image.display()
            );
        }
        let Some(mount) = &self.attached else {
            return "framework : 1\n".into();
        };
        format!(
            "framework : 1\n================================================\nimage-path      : {}\n/dev/disk9\tGUID_partition_scheme\t\n/dev/disk10s1\t41504653-0000-11AA-AA11-00306543ECAC\t{}\n",
            self.image.display(),
            mount.display()
        )
    }

    fn handle(&mut self, argv: &[String]) -> Ran {
        let tool = argv[0].as_str();
        if tool == "/usr/sbin/taskpolicy" && argv[3] == "/usr/bin/du" {
            if self.du_fails_after_compact && self.compacted {
                return Ran::TimedOut;
            }
            return ok("18000000000000\tbundle\n");
        }
        if tool == "/bin/df" {
            // Fixed, so a run's estimate does not move with the test machine.
            return ok("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk10s1 1000000 400000 600000 40% /x\n");
        }
        if tool == "/usr/sbin/taskpolicy" && argv[3] == "/usr/bin/hdiutil" {
            return match argv[4].as_str() {
                "info" => {
                    let answer = self.info.pop_front().unwrap_or(Some(()));
                    let out = answer.map(|()| self.info_text());
                    if let Some(n) = self.detach_late {
                        if n <= 1 {
                            self.detach_late = None;
                            self.attached = None;
                        } else {
                            self.detach_late = Some(n - 1);
                        }
                    }
                    out.map_or(Ran::TimedOut, |t| ok(&t))
                }
                "detach" => match self.detach.pop_front().unwrap_or(Detach::Refused) {
                    Detach::Done => {
                        self.attached = None;
                        ok("")
                    }
                    Detach::Refused => {
                        failed("hdiutil: couldn't eject \"disk9\" - Resource busy\n")
                    }
                    Detach::Late(n) => {
                        self.detach_late = Some(n);
                        Ran::TimedOut
                    }
                },
                "compact" => {
                    self.compacted = true;
                    ok("Reclaimed 1.0 GB out of 2.0 GB possible.\n")
                }
                "attach" => match self.attach.pop_front().unwrap_or(Attach::Done) {
                    Attach::Done => {
                        self.attached = Some(self.mount.clone());
                        ok("/dev/disk9\n")
                    }
                    Attach::Fails(why) => failed(why),
                    Attach::TimesOut => Ran::TimedOut,
                    Attach::NotStarted => {
                        Ran::NotStarted("Resource temporarily unavailable (os error 35)".into())
                    }
                    Attach::Elsewhere(at) => {
                        self.attached = Some(at);
                        ok("/dev/disk9\n")
                    }
                },
                other => panic!("unexpected hdiutil {other}"),
            };
        }
        match tool {
            "/usr/sbin/lsof" => {
                let list = self.lsof.pop_front().unwrap_or_default();
                let text: String = list.iter().map(|(p, c)| format!("p{p}\nc{c}\n")).collect();
                // lsof exits 1 when nothing holds the volume.
                Ran::Finished(Finished {
                    success: !list.is_empty(),
                    stdout: text,
                    stderr: String::new(),
                })
            }
            "/bin/ps" => {
                let pid: u32 = argv[4].parse().expect("pid");
                match self.procs.get(&pid) {
                    Some(comm) => ok(&format!("{comm}\n")),
                    None => failed(""),
                }
            }
            "/bin/kill" => {
                assert_eq!(argv[1], "-TERM");
                let pid: u32 = argv[2].parse().expect("pid");
                self.killed.push(pid);
                if self.obey_term {
                    self.procs.remove(&pid);
                }
                if self.kill_times_out {
                    Ran::TimedOut
                } else {
                    ok("")
                }
            }
            other => panic!("unexpected helper {other}"),
        }
    }
}

struct Call {
    argv: Vec<String>,
    at: Instant,
    timeout: Duration,
}

/// Each helper takes its whole timeout on the virtual clock when `worst`;
/// otherwise it answers at once. Sleeps only move the clock.
struct Fake {
    world: Rc<RefCell<World>>,
    start: Instant,
    elapsed: Cell<Duration>,
    worst: bool,
    /// Extra time a helper whose argv holds the word takes.
    slow: RefCell<Option<(&'static str, Duration)>>,
    calls: RefCell<Vec<Call>>,
}

impl Runner for Fake {
    fn run(&self, command: Command, timeout: Duration) -> Ran {
        let mut argv = vec![command.get_program().to_string_lossy().into_owned()];
        argv.extend(command.get_args().map(|a| a.to_string_lossy().into_owned()));
        self.calls.borrow_mut().push(Call {
            argv: argv.clone(),
            at: self.now(),
            timeout,
        });
        let out = self.world.borrow_mut().handle(&argv);
        if self.worst {
            self.sleep(timeout);
        }
        if let Some((word, extra)) = *self.slow.borrow() {
            if argv.iter().any(|a| a == word) {
                self.sleep(extra);
            }
        }
        out
    }

    fn now(&self) -> Instant {
        self.start + self.elapsed.get()
    }

    fn sleep(&self, d: Duration) {
        self.elapsed.set(self.elapsed.get() + d);
    }
}

struct Setup {
    root: PathBuf,
    image: PathBuf,
    mount: PathBuf,
    world: Rc<RefCell<World>>,
    fake: Fake,
}

impl Setup {
    fn new(name: &str, worst: bool) -> Setup {
        let root = scratch(name);
        let image = root.join("t.sparsebundle");
        let mount = root.join("mnt");
        fs::create_dir_all(&mount).expect("mkdir mount");
        let world = Rc::new(RefCell::new(World {
            image: image.clone(),
            mount: mount.clone(),
            attached: Some(mount.clone()),
            obey_term: true,
            ..World::default()
        }));
        let fake = Fake {
            world: Rc::clone(&world),
            start: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            worst,
            slow: RefCell::new(None),
            calls: RefCell::new(Vec::new()),
        };
        Setup {
            root,
            image,
            mount,
            world,
            fake,
        }
    }

    fn run(&self, deadline: Duration) -> Outcome {
        let mut out = self.run_all(deadline);
        assert_eq!(out.len(), 1, "{out:?}");
        out.remove(0)
    }

    fn run_all(&self, deadline: Duration) -> Vec<Outcome> {
        let images = [self.image.clone()];
        let force = vec![RA.to_string()];
        compact::run(&compact::Options {
            images: &images,
            // Far above any noise; every scripted estimate is petabytes.
            min: 1 << 30,
            force_holders: &force,
            state_dir: &self.root,
            deadline: self.fake.start + deadline,
            deadline_secs: deadline,
            dry_run: false,
            runner: &self.fake,
        })
        .into_iter()
        .map(|(_, o)| o)
        .collect()
    }

    fn calls_to(&self, word: &str) -> usize {
        self.fake
            .calls
            .borrow()
            .iter()
            .filter(|c| c.argv.iter().any(|a| a == word))
            .count()
    }

    fn no_force(&self) {
        for c in self.fake.calls.borrow().iter() {
            assert!(!c.argv.iter().any(|a| a == "-force"), "{:?}", c.argv);
        }
    }

    fn recorded(&self) -> State {
        State::load(&self.root)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const ROOMY: Duration = Duration::from_secs(600);

#[test]
fn a_refused_detach_with_no_holder_lsof_can_see_defers_and_never_forces() {
    let s = Setup::new("cycle-unseen", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused].into();
        w.lsof = [vec![], vec![]].into();
    }
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(why.contains("sees no holder"), "{why}");
    s.no_force();
    assert_eq!(s.calls_to("detach"), 1);
    assert_eq!(s.calls_to("compact"), 0);
    assert!(s.world.borrow().killed.is_empty());
    assert!(s.recorded().detached.is_empty());
}

#[test]
fn allowed_holders_are_stopped_and_the_detach_retried_plain() {
    let s = Setup::new("cycle-stop", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Done].into();
        w.lsof = [vec![(12, RA), (13, RA)], vec![(12, RA), (13, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
        // Pid 13 exited and the pid now runs something else.
        w.procs.insert(13, "/bin/zsh".into());
    }
    let out = s.run(ROOMY);
    let Outcome::Compacted { stopped, .. } = &out else {
        panic!("{out:?}");
    };
    assert_eq!(
        stopped,
        &[Holder {
            pid: 12,
            command: RA.into()
        }]
    );
    assert_eq!(s.world.borrow().killed, [12]);
    s.no_force();
    assert_eq!(s.calls_to("detach"), 2);
    assert_eq!(
        s.world.borrow().attached.as_deref(),
        Some(s.mount.as_path())
    );
    assert!(s.recorded().detached.is_empty());
}

#[test]
fn a_detach_still_refused_after_the_stop_defers() {
    let s = Setup::new("cycle-stop-refused", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Refused].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
    }
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(
        why.contains(&format!("still refused after SIGTERM to pid 12 ({RA})")),
        "{why}"
    );
    assert_eq!(s.world.borrow().killed, [12]);
    s.no_force();
    assert_eq!(s.calls_to("compact"), 0);
    assert!(s.recorded().detached.is_empty());
}

#[test]
fn a_stop_that_does_not_free_the_image_is_not_repeated_next_run() {
    let s = Setup::new("cycle-backoff", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Refused].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
        // rust-analyzer would start it again.
        w.obey_term = false;
    }
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(
        why.contains("not tried again until compact_min_size"),
        "{why}"
    );
    assert_eq!(s.world.borrow().killed, [12]);

    // The next hourly run finds the same image, the same holder.
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Refused].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
    }
    let out = s.run(ROOMY);
    assert!(matches!(out, Outcome::NotDue { .. }), "{out:?}");
    assert_eq!(s.world.borrow().killed, [12], "signalled again");
}

#[test]
fn a_holder_restarted_after_the_stop_defers_without_a_second_detach() {
    let s = Setup::new("cycle-respawn", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Done].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)], vec![(14, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
    }
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(
        why.contains(&format!("held by pid 14 ({RA}) after SIGTERM to pid 12")),
        "{why}"
    );
    assert_eq!(s.calls_to("detach"), 1);
    assert_eq!(s.calls_to("compact"), 0);
}

#[test]
fn a_holder_that_could_not_be_signalled_is_not_reported_as_stopped() {
    let s = Setup::new("cycle-unsignalled", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Refused].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        // Pid 12 exited before the ps check.
    }
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(
        why.contains(&format!("none of pid 12 ({RA}) could be signalled")),
        "{why}"
    );
    assert!(!why.contains("SIGTERM to"), "{why}");
    assert!(s.world.borrow().killed.is_empty());
    // Nothing was killed, so nothing to back off from.
    assert!(s.recorded().residue.is_empty());
}

#[test]
fn a_kill_cut_off_after_delivering_counts_as_signalled() {
    let s = Setup::new("cycle-kill-timeout", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Done].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
        w.kill_times_out = true;
    }
    let out = s.run(ROOMY);
    let Outcome::Compacted { stopped, .. } = &out else {
        panic!("{out:?}");
    };
    assert_eq!(stopped.iter().map(|h| h.pid).collect::<Vec<_>>(), [12]);
}

#[test]
fn a_detach_killed_at_its_timeout_keeps_the_record_until_info_settles_it() {
    let s = Setup::new("cycle-killed-late", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Late(2)].into();
        w.lsof = [vec![], vec![]].into();
    }
    // detach()'s check and refused()'s check both still list the image; the
    // detach completes after them.
    let out = s.run(ROOMY);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(why.contains("may still be finishing"), "{why}");
    assert_eq!(s.world.borrow().attached, None);
    assert_eq!(s.recorded().detached.get(&s.image), Some(&s.mount));

    // The next run attaches it first, then goes on to the image as usual.
    let out = s.run_all(ROOMY);
    assert!(
        matches!(&out[0], Outcome::Reattached { mount, .. } if *mount == s.mount),
        "{out:?}"
    );
    assert!(s.recorded().detached.is_empty());
}

#[test]
fn a_deadline_that_never_fits_a_compaction_says_so() {
    // README.md and config.example.toml give the least deadline_secs.
    assert_eq!(compact::MIN_DEADLINE.as_secs(), 240);
    let s = Setup::new("cycle-short-deadline", false);
    let out = s.run(compact::MIN_DEADLINE - Duration::from_secs(1));
    let why = failure(&out);
    assert!(why.contains("raise deadline_secs to at least 240"), "{why}");
    assert_eq!(s.calls_to("detach"), 0);
}

#[test]
fn the_least_deadline_secs_compacts() {
    let s = Setup::new("cycle-least-deadline", false);
    s.world.borrow_mut().detach = [Detach::Done].into();
    let out = s.run(compact::MIN_DEADLINE);
    assert!(matches!(out, Outcome::Compacted { .. }), "{out:?}");
}

#[test]
fn a_detach_that_completes_after_its_refusal_is_attached_again() {
    let s = Setup::new("cycle-late", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Late(1)].into();
        w.lsof = [vec![], vec![]].into();
    }
    let out = s.run(ROOMY);
    assert!(
        matches!(&out, Outcome::Reattached { mount, .. } if *mount == s.mount),
        "{out:?}"
    );
    assert_eq!(
        s.world.borrow().attached.as_deref(),
        Some(s.mount.as_path())
    );
    assert!(s.recorded().detached.is_empty());
}

#[test]
fn a_refusal_hdiutil_info_cannot_confirm_keeps_the_detach_record() {
    let s = Setup::new("cycle-late-unknown", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Late(1)].into();
        w.lsof = [vec![], vec![]].into();
        // The run's list, the detach's own check, then no answer.
        w.info = [Some(()), Some(()), None].into();
    }
    let out = s.run(ROOMY);
    assert!(out.is_failure(), "{out:?}");
    assert_eq!(
        s.recorded().detached.get(&s.image),
        Some(&s.mount),
        "the next run must find the image to attach"
    );
}

#[test]
fn hdiutil_runs_at_standard_io_priority() {
    let cmd = compact::hdiutil_command(&["attach", "/x.sparsebundle"]);
    assert_eq!(cmd.get_program(), "/usr/sbin/taskpolicy");
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(
        args,
        [
            "-d",
            "standard",
            "/usr/bin/hdiutil",
            "attach",
            "/x.sparsebundle"
        ]
    );
}

/// A previous run left the image detached; this run attaches it, through the
/// same attach as a cycle.
fn reattach(name: &str, replies: Vec<Attach>, deadline: Duration) -> (Setup, Outcome) {
    let s = Setup::new(name, true);
    {
        let mut w = s.world.borrow_mut();
        w.attached = None;
        w.attach = replies.into();
    }
    let mut state = State::default();
    state.detached.insert(s.image.clone(), s.mount.clone());
    state.save(&s.root).expect("save state");
    let out = s.run(deadline);
    (s, out)
}

fn failure(out: &Outcome) -> &str {
    match out {
        Outcome::Failed(why) => why,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_attach_failure_names_hdiutils_reason() {
    let reason = "hdiutil: attach failed - Resource temporarily unavailable";
    let (_s, out) = reattach(
        "attach-reason",
        vec![Attach::Fails(reason), Attach::TimesOut, Attach::TimesOut],
        Duration::from_secs(60),
    );
    let why = failure(&out);
    // The last try had seconds left and was killed; the reason stays the
    // one hdiutil gave.
    assert!(why.contains(reason), "{why}");
    assert!(!why.contains("did not finish"), "{why}");

    let (_s, out) = reattach(
        "attach-timeout",
        vec![Attach::TimesOut, Attach::TimesOut, Attach::TimesOut],
        Duration::from_secs(60),
    );
    let why = failure(&out);
    assert!(
        why.contains("hdiutil attach did not finish in 20s"),
        "{why}"
    );
}

#[test]
fn an_attach_that_could_not_start_says_so() {
    let (_s, out) = reattach(
        "attach-not-started",
        vec![Attach::NotStarted, Attach::NotStarted, Attach::NotStarted],
        Duration::from_secs(60),
    );
    let why = failure(&out);
    assert!(why.contains("hdiutil attach could not start"), "{why}");
    assert!(!why.contains("did not finish"), "{why}");
}

#[test]
fn an_attach_that_lands_elsewhere_says_so() {
    let (_s, out) = reattach(
        "attach-elsewhere",
        vec![
            Attach::Elsewhere(PathBuf::from("/Volumes/other")),
            Attach::Elsewhere(PathBuf::from("/Volumes/other")),
        ],
        Duration::from_secs(60),
    );
    let why = failure(&out);
    assert!(
        why.contains("hdiutil attach succeeded, but the volume is at /Volumes/other"),
        "{why}"
    );
}

fn assert_inside(s: &Setup, deadline: Duration) {
    let end = s.fake.start + deadline;
    for c in s.fake.calls.borrow().iter() {
        assert!(c.at + c.timeout <= end, "{:?} past the deadline", c.argv);
    }
    assert!(s.fake.now() <= end);
}

#[test]
fn an_attach_phase_never_runs_past_the_deadline() {
    // Shorter than the attach phase and its info checks.
    let deadline = Duration::from_secs(30);
    let (s, out) = reattach(
        "attach-deadline",
        vec![Attach::TimesOut, Attach::TimesOut],
        deadline,
    );
    assert!(out.is_failure(), "{out:?}");
    assert_inside(&s, deadline);
}

#[test]
fn the_reserve_covers_a_whole_cycle_at_every_helpers_timeout() {
    // README.md and config.example.toml give the floor in seconds.
    assert_eq!(compact::RESERVE.as_secs(), 225);
    assert!(
        compact::RESERVE
            >= 2 * (compact::DETACH_TIMEOUT + compact::INFO_TIMEOUT + compact::LSOF_TIMEOUT)
                + compact::STOP_PHASE
                + compact::MIN_COMPACT
                + compact::ATTACH_PHASE
                + 2 * compact::DF_TIMEOUT
                + compact::POST_DU
    );
    // Every helper takes its whole timeout; the holder ignores SIGTERM until
    // the stop phase is over. The run's list, the volume's df, the size, the
    // first lsof and the host's df come before the reserve is checked.
    let before = compact::INFO_TIMEOUT
        + compact::DF_TIMEOUT
        + Duration::from_secs(60)
        + compact::LSOF_TIMEOUT
        + compact::DF_TIMEOUT;
    let deadline = before + compact::RESERVE;
    let s = Setup::new("cycle-worst", true);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Done].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
        w.obey_term = false;
    }
    let out = s.run(deadline);
    assert!(matches!(out, Outcome::Compacted { .. }), "{out:?}");
    assert_inside(&s, deadline);
    // The size after the compaction is cut to the deadline too.
    let calls = s.fake.calls.borrow();
    let last_du = calls
        .iter()
        .rev()
        .find(|c| c.argv.iter().any(|a| a == "/usr/bin/du"))
        .expect("du after compact");
    assert!(last_du.at + last_du.timeout <= s.fake.start + deadline);
    assert_eq!(
        last_du.timeout,
        compact::POST_DU,
        "the du after it is budgeted"
    );
    // df runs through the same runner: the volume and host, before and after.
    assert_eq!(calls.iter().filter(|c| c.argv[0] == "/bin/df").count(), 4);
}

#[test]
fn a_compaction_the_deadline_cannot_cover_is_skipped_and_the_image_attached() {
    let s = Setup::new("cycle-no-time", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Refused, Detach::Done].into();
        w.lsof = [vec![(12, RA)], vec![(12, RA)]].into();
        w.procs.insert(12, format!("/opt/ra/{RA}"));
    }
    // The stop runs long, leaving the attach and what follows it their share
    // but less than the least compaction.
    let deadline = compact::MIN_DEADLINE;
    let left = compact::AFTER + compact::ATTACH_PHASE + Duration::from_secs(10);
    *s.fake.slow.borrow_mut() = Some(("-TERM", deadline - left));
    let out = s.run(deadline);
    let Outcome::Deferred(why) = &out else {
        panic!("{out:?}");
    };
    assert!(
        why.contains("too little of the run's deadline left to compact"),
        "{why}"
    );
    assert_eq!(s.calls_to("compact"), 0);
    assert_eq!(
        s.world.borrow().attached.as_deref(),
        Some(s.mount.as_path())
    );
    assert!(s.recorded().detached.is_empty());
    assert_inside(&s, deadline);
}

#[test]
fn an_unsized_compaction_still_records_what_it_left() {
    let s = Setup::new("cycle-unsized", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Done].into();
        w.du_fails_after_compact = true;
    }
    let out = s.run(ROOMY);
    assert!(matches!(out, Outcome::Compacted { .. }), "{out:?}");
    assert!(s.recorded().residue.contains_key(&s.image));
    // So the next run does not compact it again for the same leftovers.
    s.world.borrow_mut().du_fails_after_compact = false;
    assert!(matches!(s.run(ROOMY), Outcome::NotDue { .. }));
}

#[test]
fn an_image_attached_again_this_run_is_not_detached_again_in_it() {
    // `reattach` asserts the run had one outcome for the image.
    let (s, out) = reattach("reattach-then-due", vec![], ROOMY);
    assert!(matches!(out, Outcome::Reattached { .. }), "{out:?}");
    assert_eq!(s.calls_to("detach"), 0);
}

#[test]
fn an_attach_that_fails_after_a_compaction_backs_off() {
    let s = Setup::new("cycle-attach-fails", false);
    {
        let mut w = s.world.borrow_mut();
        w.detach = [Detach::Done].into();
        w.attach = (0..40)
            .map(|_| Attach::Fails("hdiutil: attach failed - Resource busy"))
            .collect();
    }
    let out = s.run(ROOMY);
    assert!(out.is_failure(), "{out:?}");
    assert!(s.recorded().residue.contains_key(&s.image));
    assert_eq!(s.recorded().detached.get(&s.image), Some(&s.mount));
}

#[test]
fn a_left_detached_image_attached_without_a_volume_keeps_its_record() {
    let s = Setup::new("pending-no-volume", false);
    s.world.borrow_mut().no_volume = true;
    let mut state = State::default();
    state.detached.insert(s.image.clone(), s.mount.clone());
    state.save(&s.root).expect("save state");
    let out = s.run(ROOMY);
    let why = failure(&out);
    assert!(why.contains("without a mounted volume"), "{why}");
    assert_eq!(s.recorded().detached.get(&s.image), Some(&s.mount));
}

#[test]
fn a_left_detached_image_mounted_elsewhere_is_settled() {
    let s = Setup::new("pending-elsewhere", false);
    s.world.borrow_mut().attached = Some(PathBuf::from("/Volumes/other"));
    let mut state = State::default();
    state.detached.insert(s.image.clone(), s.mount.clone());
    state.save(&s.root).expect("save state");
    let _ = s.run_all(ROOMY);
    assert!(s.recorded().detached.is_empty());
}
