//! Giving space freed inside a sparse disk image back to the drive it lives on.
//!
//! A build directory kept on an APFS sparse bundle (`*.sparsebundle`) is
//! deleted inside the image, but the bundle's band files stay on the host
//! drive: evicting 30 G frees 30 G in the image and nothing on the drive.
//! `hdiutil compact` drops the bands that are now empty, and it refuses while
//! the image is attached. So a compaction is detach, compact, attach again at
//! the same mount point.
//!
//! Only bundles listed in `compact_images` are touched: an image mounted
//! inside a root may belong to another tool's build farm.
//!
//! - A process with a file open on the image defers the compaction to the next
//!   run, unless every holder is in `compact_force_holders` (by default
//!   rust-analyzer's proc-macro server, which keeps dylibs open and restarts
//!   itself). Then, and only then, those holders may be stopped.
//! - The trigger is the bundle's size on the drive minus what the image uses,
//!   past what the previous compaction could not reclaim (`compact.json`). A
//!   failed compaction counts as reclaiming nothing, so it is not retried
//!   until another `compact_min_size` has been freed.
//!   Free space scattered across partly used bands stays allocated after a
//!   compaction; without that residue an image would be detached every hour
//!   for nothing.
//! - Killing `hdiutil compact` does not stop the work: `diskimages-helper`
//!   finishes it. Measured on a scratch image: killed after 50 ms, the helper
//!   completed, the image attached again with every file intact. So the
//!   compaction can run under a deadline like every other helper.
//! - Before a detach the image and its mount point are written to
//!   `compact.json`; attaching it again is attempted even after a failed
//!   compaction, checked against `hdiutil info`, and retried by every later
//!   run until it holds.
//! - The detach is never forced: `-force` pulls the volume from under every
//!   holder, including ones lsof run as the user cannot see (Spotlight's
//!   `mds_stores` runs as root). A plain detach is tried first. When it is
//!   refused, a second lsof must show holders, every one of them allowed;
//!   those are sent SIGTERM (each pid's command checked again just before),
//!   given [`STOP_PHASE`] to exit, lsof runs again (a holder rust-analyzer
//!   restarted under a new pid shows there), and the plain detach is tried
//!   once more. A refusal with no holder in sight defers. One that outlasts
//!   the stop defers and backs off like a failed compaction, so the holders
//!   are not killed again every run.
//! - Every helper's timeout is cut to what is left of the run's deadline, and
//!   [`RESERVE`] is the worst case of a whole compaction, so one that starts
//!   ends inside the deadline.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bounded::{self, Ran};
use crate::disk;

const HDIUTIL: &str = "/usr/bin/hdiutil";
const LSOF: &str = "/usr/sbin/lsof";
const TASKPOLICY: &str = "/usr/sbin/taskpolicy";
const DU: &str = "/usr/bin/du";
const PS: &str = "/bin/ps";
const KILL: &str = "/bin/kill";
const DU_TIMEOUT: Duration = Duration::from_secs(60);
pub const INFO_TIMEOUT: Duration = Duration::from_secs(15);
pub const LSOF_TIMEOUT: Duration = Duration::from_secs(30);
pub const DETACH_TIMEOUT: Duration = Duration::from_secs(15);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(20);
const ATTACH_RETRY: Duration = Duration::from_secs(2);
/// An attach try given less than this would only be killed at once and hide
/// the reason an earlier try reported.
const MIN_ATTACH_TRY: Duration = Duration::from_secs(1);
/// Kept free after each attach try for the `hdiutil info` that checks it.
const INFO_SLICE: Duration = Duration::from_secs(5);
/// Attach retries, each checked against `hdiutil info`, until this has passed.
pub const ATTACH_PHASE: Duration = Duration::from_secs(45);
/// Checking, signalling and waiting out the allowed holders, all of it.
pub const STOP_PHASE: Duration = Duration::from_secs(10);
const PS_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_POLL: Duration = Duration::from_millis(250);
/// A `kill` given less than this would be cut off before it runs.
const MIN_KILL: Duration = Duration::from_millis(500);
/// The least a compaction is given once the image is detached. Dropping free
/// bands took 0.2 s for 3 GiB on a scratch image.
pub const MIN_COMPACT: Duration = Duration::from_secs(20);

/// Time a compaction needs left on the run's deadline to start at all: a
/// refused detach and its `hdiutil info` check, an lsof, stopping the allowed
/// holders, the lsof after the stop, the second detach and its check, the
/// least compaction, the attach, and [`AFTER`]. A `deadline_secs` below it
/// never compacts.
pub const RESERVE: Duration =
    Duration::from_secs(15 + 15 + 30 + 10 + 30 + 15 + 15 + 20 + 45 + AFTER.as_secs());

/// What the run spends before a compaction may start: the lock, the pending
/// checks, `hdiutil info`, the two `df`, the `du` and the lsof. Under a second
/// on a scratch image; the margin is for a slow drive.
pub const STARTUP: Duration = Duration::from_secs(15);
/// The least `deadline_secs` that can compact.
pub const MIN_DEADLINE: Duration = Duration::from_secs(RESERVE.as_secs() + STARTUP.as_secs());

/// `df` inside a compaction: the host before and after, the volume after.
pub const DF_TIMEOUT: Duration = Duration::from_secs(5);
/// The `du` that records what the compaction could not reclaim. 0.2 s on a
/// 17,000-band bundle under `taskpolicy -d standard`.
pub const POST_DU: Duration = Duration::from_secs(20);
/// Kept after the attach for the two `df` and the `du`.
pub const AFTER: Duration = Duration::from_secs(2 * DF_TIMEOUT.as_secs() + POST_DU.as_secs());

/// Runs the helpers and keeps time. The tests replace it to script `hdiutil`
/// and `lsof` and to run a whole cycle on a virtual clock.
pub trait Runner {
    fn run(&self, command: Command, timeout: Duration) -> Ran;
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, d: Duration) {
        thread::sleep(d);
    }
}

/// The real helpers and the real clock.
pub struct System;

impl Runner for System {
    fn run(&self, command: Command, timeout: Duration) -> Ran {
        bounded::run_status(command, timeout)
    }
}

/// `timeout`, cut to what is left before `until`.
fn within(r: &dyn Runner, timeout: Duration, until: Instant) -> Duration {
    timeout.min(until.saturating_duration_since(r.now()))
}

/// The compaction state, see [`State`].
pub const STATE_FILE: &str = "compact.json";

/// rust-analyzer's proc-macro server maps proc-macro dylibs out of `target/`
/// and is restarted by rust-analyzer when it exits.
pub const DEFAULT_FORCE_HOLDERS: &[&str] = &["rust-analyzer-proc-macro-srv"];

/// An attached disk image as `hdiutil info` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub image: PathBuf,
    /// The whole-disk device (`/dev/disk9`), detached as one.
    pub device: String,
    pub mount: Option<PathBuf>,
}

/// Parse `hdiutil info`: blocks separated by `=====` lines, each with an
/// `image-path :` line and one tab-separated line per device, the mount point
/// in the third column when there is one.
pub fn parse_info(text: &str) -> Vec<Attached> {
    let mut out = Vec::new();
    for block in text.split("\n=") {
        let mut image = None;
        let mut device = None;
        let mut mount = None;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("image-path") {
                if let Some((_, path)) = rest.split_once(':') {
                    image = Some(PathBuf::from(path.trim()));
                }
            } else if line.starts_with("/dev/") {
                let mut cols = line.split('\t');
                let dev = cols.next().unwrap_or_default().trim();
                if device.is_none() {
                    device = Some(dev.to_string());
                }
                if let Some(mp) = cols.nth(1).map(str::trim).filter(|m| !m.is_empty()) {
                    mount = Some(PathBuf::from(mp));
                }
            }
        }
        if let (Some(image), Some(device)) = (image, device) {
            out.push(Attached {
                image,
                device,
                mount,
            });
        }
    }
    out
}

/// A process with a file open on the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub command: String,
}

/// Parse `lsof -F pc`: one `p<pid>` line per process, its `c<command>` after.
pub fn parse_holders(output: &str) -> Vec<Holder> {
    let mut out: Vec<Holder> = Vec::new();
    for line in output.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            if let Ok(pid) = pid.parse() {
                out.push(Holder {
                    pid,
                    command: String::new(),
                });
            }
        } else if let Some(command) = line.strip_prefix('c') {
            if let Some(last) = out.last_mut() {
                command.clone_into(&mut last.command);
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detach {
    Plain,
    /// Every holder is one `compact_force_holders` allows to be stopped.
    Stop(Vec<Holder>),
}

/// How to detach given who holds the image, or why not to. A Linux-style
/// 15-byte `comm` matches the name it is a prefix of.
pub fn decide(holders: &[Holder], force_holders: &[String]) -> Result<Detach, String> {
    if holders.is_empty() {
        return Ok(Detach::Plain);
    }
    let busy: Vec<String> = holders
        .iter()
        .filter(|h| !allowed(&h.command, force_holders))
        .map(|h| format!("pid {} ({})", h.pid, h.command))
        .collect();
    if busy.is_empty() {
        Ok(Detach::Stop(holders.to_vec()))
    } else {
        Err(format!("held by {}", busy.join(", ")))
    }
}

fn allowed(command: &str, force_holders: &[String]) -> bool {
    force_holders
        .iter()
        .any(|f| f == command || (command.len() >= 15 && f.starts_with(command)))
}

/// How to detach once a plain detach was refused, given a fresh lsof. The
/// refusal proves a holder exists, so an empty list means lsof cannot see it.
pub fn decide_refused(holders: &[Holder], force_holders: &[String]) -> Result<Detach, String> {
    if holders.is_empty() {
        return Err("the detach was refused and lsof sees no holder (one it cannot see, such as a root process)".into());
    }
    decide(holders, force_holders)
}

/// The reason in hdiutil's stderr: its last line that is not a deprecation
/// warning.
pub fn hdiutil_error(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("hdiutil: WARNING"))
        .map(str::to_string)
}

/// Bytes the bundle occupies on the drive beyond what the image uses, minus
/// what the previous compaction left behind.
pub fn reclaimable(allocated: u64, used: u64, residue: u64) -> u64 {
    allocated.saturating_sub(used).saturating_sub(residue)
}

/// `Reclaimed 3.0 GB out of 5.8 GB possible.` from `hdiutil compact`.
pub fn reclaimed_line(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("Reclaimed"))
        .map(str::to_string)
}

/// The outcome for one configured image, as the run record stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Under `compact_min_size`; `estimate` is what a compaction could return.
    NotDue {
        estimate: u64,
    },
    /// A dry run found it due; `stopped` lists the holders a real run would
    /// stop if the plain detach is refused.
    Due {
        estimate: u64,
        stopped: Vec<Holder>,
    },
    Deferred(String),
    Compacted {
        /// Allowed holders sent SIGTERM so the plain detach could go through.
        stopped: Vec<Holder>,
        reclaimed: Option<String>,
        /// Paths found in the empty mount point and now hidden under the
        /// volume.
        hidden: Vec<PathBuf>,
        host_before: u64,
        host_after: u64,
    },
    /// A previous run left it detached; attached again at `mount`.
    Reattached {
        mount: PathBuf,
        hidden: Vec<PathBuf>,
    },
    Failed(String),
}

impl Outcome {
    pub fn to_json(&self, image: &Path) -> Value {
        match self {
            Outcome::NotDue { estimate } => {
                json!({ "image": image, "not_due": true, "estimate": estimate })
            }
            Outcome::Due { estimate, stopped } => json!({
                "image": image,
                "due": true,
                "estimate": estimate,
                "stopped": stopped.iter().map(|h| json!({ "pid": h.pid, "command": h.command })).collect::<Vec<_>>(),
            }),
            Outcome::Deferred(why) => json!({ "image": image, "deferred": why }),
            Outcome::Compacted {
                stopped,
                reclaimed,
                hidden,
                host_before,
                host_after,
            } => json!({
                "image": image,
                "compacted": reclaimed,
                "stopped": stopped.iter().map(|h| json!({ "pid": h.pid, "command": h.command })).collect::<Vec<_>>(),
                "hidden": hidden,
                "host_freed": host_after.saturating_sub(*host_before),
            }),
            Outcome::Reattached { mount, hidden } => {
                json!({ "image": image, "reattached": mount, "hidden": hidden })
            }
            Outcome::Failed(why) => json!({ "image": image, "error": why }),
        }
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, Outcome::Failed(_))
    }
}

/// Under `taskpolicy -d standard`, as [`footprint`] runs `du`: the scheduled
/// job's low-priority I/O passes to hdiutil and the helper it starts. Under
/// launchd with the job's keys, on a scratch bundle of 1,012 bands, compact
/// took 106 s against 4 s and attach 12 s against 2 s; attach has
/// [`ATTACH_TIMEOUT`] per try and a real bundle has 17,000 bands.
pub fn hdiutil_command(args: &[&str]) -> Command {
    let mut cmd = Command::new(TASKPOLICY);
    cmd.current_dir("/")
        .args(["-d", "standard", HDIUTIL])
        .args(args);
    cmd
}

fn hdiutil(r: &dyn Runner, args: &[&str], timeout: Duration) -> Ran {
    r.run(hdiutil_command(args), timeout)
}

/// What `hdiutil info` lists, given at most [`INFO_TIMEOUT`] and never past
/// `until`.
pub fn attached_until(r: &dyn Runner, until: Instant) -> Option<Vec<Attached>> {
    let out = hdiutil(r, &["info"], within(r, INFO_TIMEOUT, until)).finished()?;
    out.success.then(|| parse_info(&out.stdout))
}

pub fn attached() -> Option<Vec<Attached>> {
    attached_until(&System, Instant::now() + INFO_TIMEOUT)
}

/// `Some(false)` once `hdiutil info` no longer lists the image.
fn still_attached(r: &dyn Runner, image: &Path, until: Instant) -> Option<bool> {
    attached_until(r, until).map(|list| list.iter().any(|a| a.image == image))
}

/// Every process with a file open on the volume mounted at `mount`, this one
/// excepted. `None` when lsof could not run, which defers the compaction.
fn holders(r: &dyn Runner, mount: &Path, until: Instant) -> Option<Vec<Holder>> {
    let mut cmd = Command::new(LSOF);
    // From `/`, so lsof's own cwd is never on the image.
    cmd.current_dir("/")
        .args(["-w", "-n", "-P", "+c", "0", "-F", "pc"])
        .arg(mount);
    // lsof exits 1 when nothing has a file open there.
    let out = r.run(cmd, within(r, LSOF_TIMEOUT, until)).finished()?;
    let me = std::process::id();
    Some(
        parse_holders(&out.stdout)
            .into_iter()
            .filter(|h| h.pid != me)
            .collect(),
    )
}

/// The command `pid` runs now, as lsof names it (`ps` gives the path).
fn command_of(r: &dyn Runner, pid: u32, until: Instant) -> Option<String> {
    let mut cmd = Command::new(PS);
    cmd.args(["-o", "comm=", "-p", &pid.to_string()]);
    let out = r.run(cmd, within(r, PS_TIMEOUT, until)).finished()?;
    if !out.success {
        return None;
    }
    let line = out.stdout.trim();
    let name = Path::new(line).file_name()?.to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

/// Whether `ps`'s name for a pid is the command lsof saw: the same, or a
/// Linux-style 15-byte `comm` it starts with.
fn same_command(seen: &str, now: Option<&str>) -> bool {
    now.is_some_and(|n| n == seen || (seen.len() >= 15 && n.starts_with(seen)))
}

/// SIGTERM to each holder still running the command lsof saw and still
/// allowed, then wait until they are gone or `until`. Returns the holders
/// signalled. A pid whose command changed belongs to another process now and
/// is left alone.
fn stop(
    r: &dyn Runner,
    holders: &[Holder],
    force_holders: &[String],
    until: Instant,
) -> Vec<Holder> {
    let mut stopped = Vec::new();
    for h in holders {
        if !allowed(&h.command, force_holders)
            || !same_command(&h.command, command_of(r, h.pid, until).as_deref())
        {
            continue;
        }
        let left = within(r, PS_TIMEOUT, until);
        if left < MIN_KILL {
            continue;
        }
        let mut cmd = Command::new(KILL);
        cmd.args(["-TERM", &h.pid.to_string()]);
        // A kill cut off at its timeout may have sent the signal already, so
        // it is waited on and reported like one that finished.
        match r.run(cmd, left) {
            Ran::Finished(o) if !o.success => {}
            Ran::NotStarted(_) => {}
            Ran::Finished(_) | Ran::TimedOut => stopped.push(h.clone()),
        }
    }
    while r.now() + STOP_POLL < until
        && stopped
            .iter()
            .any(|h| same_command(&h.command, command_of(r, h.pid, until).as_deref()))
    {
        r.sleep(STOP_POLL);
    }
    stopped
}

/// `compact.json`: what each image's last compaction could not reclaim, the
/// most each image held since then, and the images this tool detached and has
/// not yet seen attached again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub residue: BTreeMap<PathBuf, u64>,
    /// The most the image's volume held since its last compaction.
    pub peak: BTreeMap<PathBuf, u64>,
    /// Image → the mount point to attach it at.
    pub detached: BTreeMap<PathBuf, PathBuf>,
}

impl State {
    pub fn load(state_dir: &Path) -> State {
        let Some(v) = fs::read_to_string(state_dir.join(STATE_FILE))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            return State::default();
        };
        let map = |key: &str| v[key].as_object().cloned().unwrap_or_default();
        State {
            residue: map("residue")
                .into_iter()
                .filter_map(|(k, n)| Some((PathBuf::from(k), n.as_u64()?)))
                .collect(),
            peak: map("peak")
                .into_iter()
                .filter_map(|(k, n)| Some((PathBuf::from(k), n.as_u64()?)))
                .collect(),
            detached: map("detached")
                .into_iter()
                .filter_map(|(k, m)| Some((PathBuf::from(k), PathBuf::from(m.as_str()?))))
                .collect(),
        }
    }

    /// Written before every detach, so a run killed while the image is
    /// detached still tells the next run where to attach it.
    pub fn save(&self, state_dir: &Path) -> std::io::Result<()> {
        let value = json!({
            "residue": self.residue,
            "peak": self.peak,
            "detached": self.detached,
        });
        let tmp = state_dir.join(format!("{STATE_FILE}.tmp"));
        fs::write(&tmp, value.to_string())?;
        fs::rename(&tmp, state_dir.join(STATE_FILE))
    }
}

/// What the image takes on its drive, from `du`. The scheduled job runs
/// with low-priority I/O, under which a `du` of a 17,000-band bundle took
/// 78 s against 0.2 s; `taskpolicy` gives the child standard I/O.
pub fn footprint(r: &dyn Runner, image: &Path, deadline: Instant) -> Option<u64> {
    let mut cmd = Command::new(TASKPOLICY);
    cmd.current_dir("/")
        .args(["-d", "standard", DU, "-sk"])
        .arg(image);
    let out = r.run(cmd, within(r, DU_TIMEOUT, deadline)).finished()?;
    if !out.success {
        return None;
    }
    let kib: u64 = out.stdout.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// `df` of `path`, never past `until`.
fn space(r: &dyn Runner, path: &Path, until: Instant) -> Option<disk::Space> {
    let out = r
        .run(disk::df_command(path), within(r, DF_TIMEOUT, until))
        .finished()?;
    out.success.then(|| disk::parse_df(&out.stdout)).flatten()
}

/// What the volume inside the image holds.
fn used(r: &dyn Runner, mount: &Path, until: Instant) -> Option<u64> {
    space(r, mount, until).map(|s| s.total.saturating_sub(s.available))
}

/// What `hdiutil info` says of an image this tool detached. The detach
/// record goes only on `Mounted`: the image is back and has a volume.
enum Seen {
    Gone,
    Mounted,
    /// Attached, no volume: a detach killed between unmount and eject.
    NoVolume,
}

fn seen(list: &[Attached], image: &Path) -> Seen {
    match list.iter().find(|a| a.image == image) {
        None => Seen::Gone,
        Some(a) if a.mount.is_some() => Seen::Mounted,
        Some(_) => Seen::NoVolume,
    }
}

/// What a compaction would return now. From the bundle's size past the
/// residue when it can be read; otherwise from how far the volume fell below
/// its peak. macOS privacy protection refuses a launchd job a read of a
/// removable drive (`du`: "Operation not permitted") while it still allows
/// `df` and every `hdiutil` step. The peak misses space written and freed
/// between two runs, so it can only under-count.
pub fn estimate(footprint: Option<u64>, used: u64, residue: u64, peak: u64) -> u64 {
    match footprint {
        Some(allocated) => reclaimable(allocated, used, residue),
        None => peak.saturating_sub(used),
    }
}

pub struct Options<'a> {
    pub images: &'a [PathBuf],
    pub min: u64,
    pub force_holders: &'a [String],
    pub state_dir: &'a Path,
    pub deadline: Instant,
    /// `deadline_secs` as configured: below [`MIN_DEADLINE`] no run can ever
    /// compact, which is reported as a failure rather than a deferral.
    pub deadline_secs: Duration,
    pub dry_run: bool,
    pub runner: &'a dyn Runner,
}

/// The end of an attach phase that starts now.
fn attach_end(r: &dyn Runner, deadline: Instant) -> Instant {
    (r.now() + ATTACH_PHASE).min(deadline)
}

/// Attach again each image a previous run left detached, then compact each
/// configured image that is due, in order, while the deadline leaves
/// [`RESERVE`].
pub fn run(opts: &Options) -> Vec<(PathBuf, Outcome)> {
    let r = opts.runner;
    let mut out = Vec::new();
    if opts.images.is_empty() {
        return out;
    }
    let mut state = State::load(opts.state_dir);
    if !opts.dry_run {
        let pending: Vec<(PathBuf, PathBuf)> = state
            .detached
            .iter()
            .map(|(i, m)| (i.clone(), m.clone()))
            .collect();
        for (image, mount) in pending {
            let Some(list) = attached_until(r, opts.deadline) else {
                out.push((
                    image,
                    Outcome::Failed("left detached; hdiutil info did not answer".into()),
                ));
                continue;
            };
            match seen(&list, &image) {
                Seen::Gone => {
                    let outcome = match attach(r, &image, &mount, attach_end(r, opts.deadline)) {
                        Ok(hidden) => Outcome::Reattached { mount, hidden },
                        Err(why) => Outcome::Failed(why),
                    };
                    if !outcome.is_failure() {
                        state.detached.remove(&image);
                    }
                    out.push((image, outcome));
                }
                Seen::Mounted => {
                    state.detached.remove(&image);
                }
                Seen::NoVolume => out.push((image.clone(), no_volume(&image, &mount))),
            }
        }
        let _ = state.save(opts.state_dir);
    }
    let Some(list) = attached_until(r, opts.deadline) else {
        for image in opts.images {
            out.push((
                image.clone(),
                Outcome::Deferred("hdiutil info did not answer".into()),
            ));
        }
        return out;
    };
    for image in opts.images {
        // Attached again this run: detaching it straight away would undo that.
        if out
            .iter()
            .any(|(i, o)| i == image && (o.is_failure() || matches!(o, Outcome::Reattached { .. })))
        {
            continue;
        }
        let outcome = one(image, &list, &mut state, opts);
        out.push((image.clone(), outcome));
    }
    if !opts.dry_run {
        let _ = state.save(opts.state_dir);
    }
    out
}

fn one(image: &Path, list: &[Attached], state: &mut State, opts: &Options) -> Outcome {
    let r = opts.runner;
    let Some(found) = list.iter().find(|a| a.image == image) else {
        return Outcome::Deferred("not attached".into());
    };
    let Some(mount) = found.mount.clone() else {
        return Outcome::Deferred("attached without a mounted volume".into());
    };
    let left = state.residue.get(image).copied().unwrap_or(0);
    let Some(now_used) = used(r, &mount, opts.deadline) else {
        return Outcome::Deferred(format!("could not read the volume at {}", mount.display()));
    };
    let peak = state.peak.get(image).copied().unwrap_or(0).max(now_used);
    state.peak.insert(image.to_path_buf(), peak);
    let est = estimate(footprint(r, image, opts.deadline), now_used, left, peak);
    if est < opts.min {
        return Outcome::NotDue { estimate: est };
    }
    let Some(holding) = holders(r, &mount, opts.deadline) else {
        return Outcome::Deferred("lsof did not answer".into());
    };
    let detach = match decide(&holding, opts.force_holders) {
        Ok(d) => d,
        Err(why) => return Outcome::Deferred(why),
    };
    if opts.dry_run {
        let stopped = match detach {
            Detach::Stop(h) => h,
            Detach::Plain => Vec::new(),
        };
        return Outcome::Due {
            estimate: est,
            stopped,
        };
    }
    let host = image.parent().unwrap_or(image);
    let host_before = space(r, host, opts.deadline).map_or(0, |s| s.available);
    if opts.deadline_secs < MIN_DEADLINE {
        // Not a passing shortage: this setting never fits a compaction.
        return Outcome::Failed(format!(
            "deadline_secs is {} and a compaction needs {}s after the run's start-up checks; raise deadline_secs to at least {}",
            opts.deadline_secs.as_secs(),
            RESERVE.as_secs(),
            MIN_DEADLINE.as_secs()
        ));
    }
    if r.now() + RESERVE > opts.deadline {
        return Outcome::Deferred("too little of the run's deadline left".into());
    }
    state.detached.insert(image.to_path_buf(), mount.clone());
    if let Err(e) = state.save(opts.state_dir) {
        state.detached.remove(image);
        return Outcome::Deferred(format!("could not record the detach: {e}"));
    }
    // The detach record goes only once `hdiutil info` has shown the image
    // attached: an image dropped from it while detached is never attached
    // again. `attach` returns Ok only after that check.
    match cycle(image, &mount, &found.device, opts) {
        Ok(done) => {
            state.detached.remove(image);
            let host_after = space(r, host, opts.deadline).map_or(host_before, |s| s.available);
            let after_used = used(r, &mount, opts.deadline).unwrap_or(now_used);
            state.peak.insert(image.to_path_buf(), after_used);
            let residue = match footprint(r, image, (r.now() + POST_DU).min(opts.deadline)) {
                Some(allocated) => reclaimable(allocated, after_used, 0),
                // Unsized: what was due less what the drive got back.
                None => (est + left).saturating_sub(host_after.saturating_sub(host_before)),
            };
            state.residue.insert(image.to_path_buf(), residue);
            Outcome::Compacted {
                stopped: done.stopped,
                reclaimed: done.reclaimed,
                hidden: done.hidden,
                host_before,
                host_after,
            }
        }
        Err(Cycle::Busy(mut busy)) => {
            if busy.back_off {
                // Stopping the allowed holders did not free the image; doing
                // it again every run would only keep killing them.
                state.residue.insert(image.to_path_buf(), est + left);
                state.peak.insert(image.to_path_buf(), now_used);
                busy.why
                    .push_str("; not tried again until compact_min_size more is freed");
            }
            refused(r, image, &mount, state, busy, opts.deadline)
        }
        Err(Cycle::CompactFailed(why)) => {
            state.detached.remove(image);
            // Back off: not due again until compact_min_size more is freed.
            state.residue.insert(image.to_path_buf(), est + left);
            state.peak.insert(image.to_path_buf(), now_used);
            Outcome::Failed(why)
        }
        Err(Cycle::Skipped(why)) => {
            state.detached.remove(image);
            Outcome::Deferred(why)
        }
        Err(Cycle::Detached(why)) => {
            // Not due again until more is freed, so a bundle that keeps the
            // helper busy past the attach phase is not detached every run.
            state.residue.insert(image.to_path_buf(), est + left);
            state.peak.insert(image.to_path_buf(), now_used);
            Outcome::Failed(why)
        }
    }
}

fn no_volume(image: &Path, mount: &Path) -> Outcome {
    Outcome::Failed(format!(
        "detached: {} is attached without a mounted volume; detach it and attach it again: hdiutil detach <its device>, then hdiutil attach {:?} -mountpoint {:?}",
        image.display(),
        image.to_string_lossy(),
        mount.to_string_lossy()
    ))
}

/// After a refused detach, with the detach record still in place. It is
/// dropped only when `hdiutil info` shows the image mounted and no detach
/// was killed at its timeout: a killed one may still complete, and an image
/// dropped from the record while detached is never attached again. Gone from
/// info, it is attached now; otherwise the record stays and the next run's
/// pending check settles it.
fn refused(
    r: &dyn Runner,
    image: &Path,
    mount: &Path,
    state: &mut State,
    busy: Busy,
    deadline: Instant,
) -> Outcome {
    let why = busy.why;
    let Some(list) = attached_until(r, deadline) else {
        return Outcome::Failed(format!(
            "{why}; hdiutil info did not answer, so the image may be detached: the next run checks and attaches it"
        ));
    };
    match seen(&list, image) {
        Seen::Gone => match attach(r, image, mount, attach_end(r, deadline)) {
            Ok(hidden) => {
                state.detached.remove(image);
                Outcome::Reattached {
                    mount: mount.to_path_buf(),
                    hidden,
                }
            }
            Err(e) => Outcome::Failed(e),
        },
        Seen::Mounted if !busy.in_flight => {
            state.detached.remove(image);
            Outcome::Deferred(why)
        }
        Seen::Mounted | Seen::NoVolume => Outcome::Deferred(format!(
            "{why}; the detach may still be finishing, so the next run checks the image"
        )),
    }
}

struct Busy {
    why: String,
    /// A detach was killed at its timeout and may still complete.
    in_flight: bool,
    /// Allowed holders were signalled and the image is still held.
    back_off: bool,
}

enum Cycle {
    /// The detach was refused; the image may still have gone.
    Busy(Busy),
    /// Attached again, but the compaction failed.
    CompactFailed(String),
    /// Left detached; the next run attaches it.
    Detached(String),
    /// Attached again without compacting: no time left for it.
    Skipped(String),
}

struct Done {
    stopped: Vec<Holder>,
    reclaimed: Option<String>,
    hidden: Vec<PathBuf>,
}

/// Detach (plain; after a refusal, stop the allowed holders a fresh lsof
/// shows, check that nothing holds it now, and try plain again), compact,
/// attach at `mount` again.
fn cycle(image: &Path, mount: &Path, device: &str, opts: &Options) -> Result<Done, Cycle> {
    let r = opts.runner;
    let mut stopped = Vec::new();
    let first = detach(r, image, device, opts.deadline);
    if first != Detached::Gone {
        let mut in_flight = first == Detached::Killed;
        let busy = |why: String, in_flight: bool, back_off: bool| {
            Cycle::Busy(Busy {
                why,
                in_flight,
                back_off,
            })
        };
        let Some(fresh) = holders(r, mount, opts.deadline) else {
            return Err(busy("lsof did not answer".into(), in_flight, false));
        };
        let allowed = match decide_refused(&fresh, opts.force_holders) {
            Ok(Detach::Stop(h)) => h,
            Ok(Detach::Plain) => Vec::new(),
            Err(why) => return Err(busy(why, in_flight, false)),
        };
        let until = (r.now() + STOP_PHASE).min(opts.deadline);
        stopped = stop(r, &allowed, opts.force_holders, until);
        let signalled = !stopped.is_empty();
        let sent = if signalled {
            format!(" after SIGTERM to {}", holder_list(&stopped))
        } else {
            format!("; none of {} could be signalled", holder_list(&allowed))
        };
        // A holder rust-analyzer restarted under a new pid holds it again.
        let Some(after) = holders(r, mount, opts.deadline) else {
            return Err(busy(
                format!("lsof did not answer{sent}"),
                in_flight,
                signalled,
            ));
        };
        if !after.is_empty() {
            return Err(busy(
                format!("held by {}{sent}", holder_list(&after)),
                in_flight,
                signalled,
            ));
        }
        let second = detach(r, image, device, opts.deadline);
        in_flight |= second == Detached::Killed;
        if second != Detached::Gone {
            return Err(busy(
                format!("{device} would not detach, still refused{sent}"),
                in_flight,
                signalled,
            ));
        }
    }

    let image_arg = image.to_string_lossy();
    // The attach and what follows it keep their share of the deadline.
    let attach_by = opts.deadline.checked_sub(AFTER).unwrap_or(opts.deadline);
    let budget = attach_by
        .saturating_duration_since(r.now())
        .saturating_sub(ATTACH_PHASE);
    let compacted = (budget >= MIN_COMPACT)
        .then(|| hdiutil(r, &["compact", &image_arg, "-batteryallowed"], budget));

    // A compaction killed at its deadline is finished by diskimages-helper,
    // which keeps the bundle busy; the attach is retried until it is free.
    let hidden = attach(r, image, mount, attach_end(r, attach_by)).map_err(Cycle::Detached)?;
    let Some(compacted) = compacted else {
        return Err(Cycle::Skipped(
            "too little of the run's deadline left to compact; image attached again".into(),
        ));
    };
    match compacted {
        Ran::Finished(o) if o.success => Ok(Done {
            stopped,
            reclaimed: reclaimed_line(&o.stdout),
            hidden,
        }),
        Ran::Finished(_) => Err(Cycle::CompactFailed(
            "hdiutil compact failed; image attached again".into(),
        )),
        Ran::NotStarted(e) => Err(Cycle::CompactFailed(format!(
            "hdiutil compact could not start: {e}; image attached again"
        ))),
        Ran::TimedOut => Err(Cycle::CompactFailed(
            "hdiutil compact ran past its deadline; diskimages-helper finishes it, image attached again"
                .into(),
        )),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Detached {
    /// Gone from `hdiutil info`, whatever the detach command said.
    Gone,
    Refused,
    /// Killed at its timeout and still listed; it may yet complete.
    Killed,
}

/// A plain detach.
fn detach(r: &dyn Runner, image: &Path, device: &str, until: Instant) -> Detached {
    let ran = hdiutil(r, &["detach", device], within(r, DETACH_TIMEOUT, until));
    if matches!(&ran, Ran::Finished(o) if o.success)
        || still_attached(r, image, until) == Some(false)
    {
        Detached::Gone
    } else if matches!(ran, Ran::TimedOut) {
        Detached::Killed
    } else {
        Detached::Refused
    }
}

fn holder_list(holders: &[Holder]) -> String {
    holders
        .iter()
        .map(|h| format!("pid {} ({})", h.pid, h.command))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Attach at `mount`, retried until `until`, and checked against `hdiutil
/// info`. Returns what sat in the empty mount point and is now hidden under
/// the volume: a build started while the image was away writes there.
fn attach(
    r: &dyn Runner,
    image: &Path,
    mount: &Path,
    until: Instant,
) -> Result<Vec<PathBuf>, String> {
    let hidden: Vec<PathBuf> = fs::read_dir(mount)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let image_arg = image.to_string_lossy();
    let mount_arg = mount.to_string_lossy();
    let mut why: Option<String> = None;
    loop {
        let left = until
            .saturating_duration_since(r.now())
            .saturating_sub(INFO_SLICE)
            .min(ATTACH_TIMEOUT);
        if left < MIN_ATTACH_TRY {
            break;
        }
        let tried = hdiutil(r, &["attach", &image_arg, "-mountpoint", &mount_arg], left);
        let seen = attached_until(r, until).map(|list| {
            list.into_iter()
                .find(|a| a.image == image)
                .and_then(|a| a.mount)
        });
        if seen.as_ref().is_some_and(|m| m.as_deref() == Some(mount)) {
            return Ok(hidden);
        }
        why = Some(match (tried, seen) {
            (Ran::Finished(o), Some(Some(other))) if o.success => format!(
                "hdiutil attach succeeded, but the volume is at {}",
                other.display()
            ),
            (Ran::Finished(o), None) if o.success => {
                "hdiutil attach succeeded, but hdiutil info did not answer to confirm it".into()
            }
            (Ran::Finished(o), _) if o.success => {
                "hdiutil attach succeeded, but hdiutil info shows no volume at the mount point"
                    .into()
            }
            (Ran::Finished(o), _) => {
                hdiutil_error(&o.stderr).unwrap_or_else(|| "hdiutil attach failed".into())
            }
            (Ran::NotStarted(e), _) => format!("hdiutil attach could not start: {e}"),
            // A try killed at its timeout says less than an earlier reason.
            (Ran::TimedOut, _) => why
                .take()
                .unwrap_or_else(|| format!("hdiutil attach did not finish in {}s", left.as_secs())),
        });
        if r.now() + ATTACH_RETRY >= until {
            break;
        }
        r.sleep(ATTACH_RETRY);
    }
    let why = why.unwrap_or_else(|| "no time was left on the run's deadline to try".into());
    Err(format!(
        "detached: {} is not attached ({why}); the next run retries, or attach it now: hdiutil attach {image_arg:?} -mountpoint {mount_arg:?}",
        mount.display()
    ))
}
