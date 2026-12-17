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
//!   itself). Then, and only then, the detach is forced.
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
//! - The detach is tried plain first. Forced only when that is refused and a
//!   second lsof still shows nothing but allowed holders.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bounded;
use crate::disk;

const HDIUTIL: &str = "/usr/bin/hdiutil";
const LSOF: &str = "/usr/sbin/lsof";
const TASKPOLICY: &str = "/usr/sbin/taskpolicy";
const DU: &str = "/usr/bin/du";
const DU_TIMEOUT: Duration = Duration::from_secs(60);
const INFO_TIMEOUT: Duration = Duration::from_secs(15);
const LSOF_TIMEOUT: Duration = Duration::from_secs(30);
const DETACH_TIMEOUT: Duration = Duration::from_secs(15);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(20);
const ATTACH_RETRY: Duration = Duration::from_secs(2);
/// Attach retries, each checked against `hdiutil info`, until this has passed.
const ATTACH_PHASE: Duration = Duration::from_secs(45);
/// The least a compaction is given once the image is detached. Dropping free
/// bands took 0.2 s for 3 GiB on a scratch image.
const MIN_COMPACT: Duration = Duration::from_secs(20);
const ESTIMATE_TIMEOUT: Duration = Duration::from_secs(30);

/// Time a compaction needs left on the run's deadline to start at all: two
/// detaches with an lsof between them, the least compaction, the attach.
pub const RESERVE: Duration = Duration::from_secs(15 + 30 + 15 + 20 + 45);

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
    /// Every holder is one `compact_force_holders` allows to lose its files.
    Forced(Vec<Holder>),
}

/// How to detach given who holds the image, or why not to. A Linux-style
/// 15-byte `comm` matches the name it is a prefix of.
pub fn decide(holders: &[Holder], force_holders: &[String]) -> Result<Detach, String> {
    if holders.is_empty() {
        return Ok(Detach::Plain);
    }
    let allowed = |h: &Holder| {
        force_holders.iter().any(|f| {
            *f == h.command || (h.command.len() >= 15 && f.starts_with(h.command.as_str()))
        })
    };
    let busy: Vec<String> = holders
        .iter()
        .filter(|h| !allowed(h))
        .map(|h| format!("pid {} ({})", h.pid, h.command))
        .collect();
    if busy.is_empty() {
        Ok(Detach::Forced(holders.to_vec()))
    } else {
        Err(format!("held by {}", busy.join(", ")))
    }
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
    /// A dry run found it due; `forced` lists the holders a real run would
    /// detach it from.
    Due {
        estimate: u64,
        forced: Vec<Holder>,
    },
    Deferred(String),
    Compacted {
        forced: Vec<Holder>,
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
            Outcome::Due { estimate, forced } => json!({
                "image": image,
                "due": true,
                "estimate": estimate,
                "forced": forced.iter().map(|h| json!({ "pid": h.pid, "command": h.command })).collect::<Vec<_>>(),
            }),
            Outcome::Deferred(why) => json!({ "image": image, "deferred": why }),
            Outcome::Compacted {
                forced,
                reclaimed,
                hidden,
                host_before,
                host_after,
            } => json!({
                "image": image,
                "compacted": reclaimed,
                "forced": forced.iter().map(|h| json!({ "pid": h.pid, "command": h.command })).collect::<Vec<_>>(),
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

fn hdiutil(args: &[&str], timeout: Duration) -> Option<bounded::Finished> {
    let mut cmd = Command::new(HDIUTIL);
    cmd.current_dir("/").args(args);
    bounded::run(cmd, timeout)
}

pub fn attached() -> Option<Vec<Attached>> {
    let out = hdiutil(&["info"], INFO_TIMEOUT)?;
    out.success.then(|| parse_info(&out.stdout))
}

fn mounted_at(image: &Path, mount: &Path) -> bool {
    attached().is_some_and(|list| {
        list.iter()
            .any(|a| a.image == image && a.mount.as_deref() == Some(mount))
    })
}

/// `Some(false)` once `hdiutil info` no longer lists the image.
fn still_attached(image: &Path) -> Option<bool> {
    attached().map(|list| list.iter().any(|a| a.image == image))
}

/// Every process with a file open on the volume mounted at `mount`, this one
/// excepted. `None` when lsof could not run, which defers the compaction.
pub fn holders(mount: &Path) -> Option<Vec<Holder>> {
    let mut cmd = Command::new(LSOF);
    // From `/`, so lsof's own cwd is never on the image.
    cmd.current_dir("/")
        .args(["-w", "-n", "-P", "+c", "0", "-F", "pc"])
        .arg(mount);
    // lsof exits 1 when nothing has a file open there.
    let out = bounded::run(cmd, LSOF_TIMEOUT)?;
    let me = std::process::id();
    Some(
        parse_holders(&out.stdout)
            .into_iter()
            .filter(|h| h.pid != me)
            .collect(),
    )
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
pub fn footprint(image: &Path, deadline: Instant) -> Option<u64> {
    let mut cmd = Command::new(TASKPOLICY);
    cmd.current_dir("/")
        .args(["-d", "standard", DU, "-sk"])
        .arg(image);
    let left = deadline.saturating_duration_since(Instant::now());
    let out = bounded::run(cmd, left.min(DU_TIMEOUT))?;
    if !out.success {
        return None;
    }
    let kib: u64 = out.stdout.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

/// What the volume inside the image holds.
fn used(mount: &Path) -> Option<u64> {
    disk::space(mount).map(|s| s.total.saturating_sub(s.available))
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
    pub dry_run: bool,
}

/// Attach again each image a previous run left detached, then compact each
/// configured image that is due, in order, while the deadline leaves
/// [`RESERVE`].
pub fn run(opts: &Options) -> Vec<(PathBuf, Outcome)> {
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
            match still_attached(&image) {
                Some(false) => {
                    let outcome = match attach(&image, &mount, Instant::now() + ATTACH_PHASE) {
                        Ok(hidden) => Outcome::Reattached { mount, hidden },
                        Err(why) => Outcome::Failed(why),
                    };
                    if !outcome.is_failure() {
                        state.detached.remove(&image);
                    }
                    out.push((image, outcome));
                }
                Some(true) => {
                    state.detached.remove(&image);
                }
                None => out.push((
                    image,
                    Outcome::Failed("left detached; hdiutil info did not answer".into()),
                )),
            }
        }
        let _ = state.save(opts.state_dir);
    }
    let Some(list) = attached() else {
        for image in opts.images {
            out.push((
                image.clone(),
                Outcome::Deferred("hdiutil info did not answer".into()),
            ));
        }
        return out;
    };
    for image in opts.images {
        if out.iter().any(|(i, o)| i == image && o.is_failure()) {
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
    let Some(found) = list.iter().find(|a| a.image == image) else {
        return Outcome::Deferred("not attached".into());
    };
    let Some(mount) = found.mount.clone() else {
        return Outcome::Deferred("attached without a mounted volume".into());
    };
    let left = state.residue.get(image).copied().unwrap_or(0);
    let Some(now_used) = used(&mount) else {
        return Outcome::Deferred(format!("could not read the volume at {}", mount.display()));
    };
    let peak = state.peak.get(image).copied().unwrap_or(0).max(now_used);
    state.peak.insert(image.to_path_buf(), peak);
    let est = estimate(footprint(image, opts.deadline), now_used, left, peak);
    if est < opts.min {
        return Outcome::NotDue { estimate: est };
    }
    let Some(holding) = holders(&mount) else {
        return Outcome::Deferred("lsof did not answer".into());
    };
    let detach = match decide(&holding, opts.force_holders) {
        Ok(d) => d,
        Err(why) => return Outcome::Deferred(why),
    };
    if opts.dry_run {
        let forced = match detach {
            Detach::Forced(h) => h,
            Detach::Plain => Vec::new(),
        };
        return Outcome::Due {
            estimate: est,
            forced,
        };
    }
    if Instant::now() + RESERVE > opts.deadline {
        return Outcome::Deferred("too little of the run's deadline left".into());
    }
    state.detached.insert(image.to_path_buf(), mount.clone());
    if let Err(e) = state.save(opts.state_dir) {
        state.detached.remove(image);
        return Outcome::Deferred(format!("could not record the detach: {e}"));
    }
    let host = image.parent().unwrap_or(image);
    let host_before = disk::space(host).map_or(0, |s| s.available);
    let result = cycle(image, &mount, &found.device, opts);
    let outcome = match result {
        Ok(done) => {
            let host_after = disk::space(host).map_or(host_before, |s| s.available);
            let after_used = used(&mount).unwrap_or(now_used);
            state.peak.insert(image.to_path_buf(), after_used);
            if let Some(allocated) = footprint(image, Instant::now() + ESTIMATE_TIMEOUT) {
                state
                    .residue
                    .insert(image.to_path_buf(), reclaimable(allocated, after_used, 0));
            }
            Outcome::Compacted {
                forced: done.forced,
                reclaimed: done.reclaimed,
                hidden: done.hidden,
                host_before,
                host_after,
            }
        }
        Err(Cycle::Busy(why)) => Outcome::Deferred(why),
        Err(Cycle::CompactFailed(why)) => {
            // Back off: not due again until compact_min_size more is freed.
            state.residue.insert(image.to_path_buf(), est + left);
            state.peak.insert(image.to_path_buf(), now_used);
            Outcome::Failed(why)
        }
        Err(Cycle::Detached(why)) => return Outcome::Failed(why),
    };
    state.detached.remove(image);
    outcome
}

enum Cycle {
    /// The detach was refused; nothing changed.
    Busy(String),
    /// Attached again, but the compaction failed.
    CompactFailed(String),
    /// Left detached; the next run attaches it.
    Detached(String),
}

struct Done {
    forced: Vec<Holder>,
    reclaimed: Option<String>,
    hidden: Vec<PathBuf>,
}

/// Detach (plain first; forced only after a fresh lsof still shows nothing
/// but allowed holders), compact, attach at `mount` again.
fn cycle(image: &Path, mount: &Path, device: &str, opts: &Options) -> Result<Done, Cycle> {
    let mut forced = Vec::new();
    if !detach(image, device, false) {
        let fresh = holders(mount).ok_or_else(|| Cycle::Busy("lsof did not answer".into()))?;
        match decide(&fresh, opts.force_holders) {
            Ok(Detach::Forced(h)) => forced = h,
            Ok(Detach::Plain) => {}
            Err(why) => return Err(Cycle::Busy(why)),
        }
        if !detach(image, device, true) {
            return Err(Cycle::Busy(format!("{device} would not detach")));
        }
    }

    let image_arg = image.to_string_lossy();
    let budget = opts
        .deadline
        .saturating_duration_since(Instant::now())
        .saturating_sub(ATTACH_PHASE)
        .max(MIN_COMPACT);
    let compacted = hdiutil(&["compact", &image_arg, "-batteryallowed"], budget);

    // A compaction killed at its deadline is finished by diskimages-helper,
    // which keeps the bundle busy; the attach is retried until it is free.
    let hidden = attach(image, mount, Instant::now() + ATTACH_PHASE).map_err(Cycle::Detached)?;
    match compacted {
        Some(o) if o.success => Ok(Done {
            forced,
            reclaimed: reclaimed_line(&o.stdout),
            hidden,
        }),
        Some(_) => Err(Cycle::CompactFailed(
            "hdiutil compact failed; image attached again".into(),
        )),
        None => Err(Cycle::CompactFailed(
            "hdiutil compact ran past its deadline; diskimages-helper finishes it, image attached again"
                .into(),
        )),
    }
}

/// `true` once the image is gone from `hdiutil info`, whatever the detach
/// command said: a detach killed at its timeout may still complete.
fn detach(image: &Path, device: &str, force: bool) -> bool {
    let mut args = vec!["detach", device];
    if force {
        args.push("-force");
    }
    let ok = hdiutil(&args, DETACH_TIMEOUT).is_some_and(|o| o.success);
    ok || still_attached(image) == Some(false)
}

/// Attach at `mount`, retried until `until`, and checked against `hdiutil
/// info`. Returns what sat in the empty mount point and is now hidden under
/// the volume: a build started while the image was away writes there.
fn attach(image: &Path, mount: &Path, until: Instant) -> Result<Vec<PathBuf>, String> {
    let hidden: Vec<PathBuf> = fs::read_dir(mount)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let image_arg = image.to_string_lossy();
    let mount_arg = mount.to_string_lossy();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let _ = hdiutil(
            &["attach", &image_arg, "-mountpoint", &mount_arg],
            left.min(ATTACH_TIMEOUT),
        );
        if mounted_at(image, mount) {
            return Ok(hidden);
        }
        if Instant::now() + ATTACH_RETRY >= until {
            return Err(format!(
                "detached and not attached again at {}; the next run retries, or: hdiutil attach {image_arg:?} -mountpoint {mount_arg:?}",
                mount.display()
            ));
        }
        thread::sleep(ATTACH_RETRY);
    }
}
