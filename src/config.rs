//! Machine-level settings, read with the workspace's `gates-config` reader.
//!
//! ```toml
//! [target-gc]
//! roots         = ["~"]    # default: ~, /tmp and $TMPDIR, canonicalized
//! keep_free     = "10%"    # below this, pressure eviction starts
//! target_free   = "20%"    # ...and continues until this
//! min_idle_days = "2"      # never expire anything built more recently
//! pressure_min_idle_hours = "1"  # under pressure, the floor drops to this
//! max_idle_days = "30"     # evict past this whatever the free space; "0" = never
//! protect       = []       # paths never touched
//! scan_files    = [...]    # files that may name a binary inside a build dir
//! writers       = []       # extra process names that write into target/
//! trim_after_days = "3"    # trim superseded deps/ artifacts older than this; "0" = never
//! bloat_min_size = "5G"    # propose unused directories this big for approval; "0" = never
//! node_modules_idle_days = "60"  # remove node_modules of projects idle this long; "0" = never
//! compact_images = []      # sparse bundles to compact once space inside them is freed
//! compact_min_size = "10G" # compact when the drive would get at least this back
//! compact_force_holders = ["rust-analyzer-proc-macro-srv"]  # holders a compaction may stop
//! ```
//!
//! Numbers are quoted: the reader supports strings and lists only, on purpose
//! (see [`crate::toml_subset`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::compact::DEFAULT_FORCE_HOLDERS;
use crate::disk::Level;
use crate::liveness::DEFAULT_WRITERS;
use crate::toml_subset::Config;
use crate::{DAY, HOUR};

const TABLE: &str = "target-gc";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub roots: Vec<PathBuf>,
    pub skip: Vec<PathBuf>,
    pub keep_free: Level,
    pub target_free: Level,
    pub min_idle: Duration,
    pub pressure_min_idle: Duration,
    pub max_idle: Option<Duration>,
    pub protect: Vec<PathBuf>,
    pub scan_files: Vec<PathBuf>,
    /// Process names whose cwd in a project holds its build directory.
    pub writers: Vec<String>,
    /// Superseded `deps/` artifacts older than this are trimmed from kept
    /// build directories. `None` disables the trim. See [`crate::trim`].
    pub trim_after: Option<Duration>,
    /// Unused build directories at least this big are proposed for an
    /// approved eviction. `None` disables proposals. See [`crate::propose`].
    pub bloat_min: Option<u64>,
    /// `node_modules` of projects idle this long are removed. `None` disables
    /// it. See [`crate::node`].
    pub node_idle: Option<Duration>,
    /// Sparse disk images compacted after space inside them is freed. Empty
    /// disables it. See [`crate::compact`].
    pub compact_images: Vec<PathBuf>,
    pub compact_min: u64,
    /// The only processes a compaction may stop (SIGTERM, then a plain detach
    /// again) when their open files make the detach refuse.
    pub compact_force_holders: Vec<String>,
    pub max_depth: usize,
    pub deadline: Duration,
}

/// `None` when `HOME` is unset or not absolute. Callers stop rather than fall
/// back to `/`, which would make the whole filesystem the scan root.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.parent().is_some())
}

pub fn expand(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(raw),
    }
}

/// `$TARGET_GC_CONFIG`, else `$XDG_CONFIG_HOME/target-gc/config.toml`, else
/// `~/.config/target-gc/config.toml`.
pub fn default_path(home: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os("TARGET_GC_CONFIG") {
        return PathBuf::from(p);
    }
    let base =
        std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    base.join("target-gc/config.toml")
}

/// `$XDG_STATE_HOME/target-gc`, else `~/.local/state/target-gc`.
pub fn state_dir(home: &Path) -> PathBuf {
    let base =
        std::env::var_os("XDG_STATE_HOME").map_or_else(|| home.join(".local/state"), PathBuf::from);
    base.join("target-gc")
}

impl Settings {
    pub fn defaults(home: &Path) -> Settings {
        let paths = |raw: &[&str]| raw.iter().map(|r| expand(r, home)).collect::<Vec<_>>();
        Settings {
            roots: default_roots(home),
            skip: paths(&[
                "~/Library",
                "~/Pictures",
                "~/Music",
                "~/Movies",
                "~/OrbStack",
            ]),
            keep_free: Level::Percent(10),
            target_free: Level::Percent(20),
            min_idle: 2 * DAY,
            pressure_min_idle: HOUR,
            max_idle: Some(30 * DAY),
            protect: Vec::new(),
            scan_files: paths(&[
                "~/.claude.json",
                "~/.claude/settings.json",
                "~/.codex/config.toml",
                "~/.zshrc",
                "~/.bashrc",
                "~/.profile",
                "~/.config/fish/config.fish",
                "~/Library/Application Support/Claude/claude_desktop_config.json",
                "~/.cursor/mcp.json",
            ]),
            writers: DEFAULT_WRITERS.iter().map(|w| (*w).to_string()).collect(),
            trim_after: Some(3 * DAY),
            bloat_min: Some(5 * 1024 * 1024 * 1024),
            node_idle: Some(60 * DAY),
            compact_images: Vec::new(),
            compact_min: 10 * 1024 * 1024 * 1024,
            compact_force_holders: DEFAULT_FORCE_HOLDERS
                .iter()
                .map(|h| (*h).to_string())
                .collect(),
            max_depth: 10,
            deadline: Duration::from_secs(240),
        }
    }

    /// Defaults overlaid with the file at `path`. A missing file means
    /// defaults; a malformed one, or a value that does not parse, is an error
    /// rather than a silently ignored line.
    pub fn load(path: &Path, home: &Path) -> Result<Settings, String> {
        let config = Config::read(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .unwrap_or_default();
        Settings::from_config(&config, home)
    }

    pub fn from_config(config: &Config, home: &Path) -> Result<Settings, String> {
        let mut s = Settings::defaults(home);
        let key = |k: &str| format!("{TABLE}.{k}");
        let paths = |list: Vec<String>| list.iter().map(|r| expand(r, home)).collect::<Vec<_>>();

        if let Some(v) = config.list(&key("roots")) {
            s.roots = canonical_roots(paths(v), home);
        }
        if let Some(v) = config.list(&key("skip")) {
            s.skip = paths(v);
        }
        if let Some(v) = config.list(&key("protect")) {
            s.protect = paths(v);
        }
        if let Some(v) = config.list(&key("scan_files")) {
            s.scan_files = paths(v);
        }
        if let Some(v) = config.list(&key("writers")) {
            for w in v {
                if !s.writers.contains(&w) {
                    s.writers.push(w);
                }
            }
        }
        if let Some(v) = config.string(&key("keep_free")) {
            s.keep_free = Level::parse(v).ok_or(format!("keep_free: cannot read {v:?}"))?;
        }
        if let Some(v) = config.string(&key("target_free")) {
            s.target_free = Level::parse(v).ok_or(format!("target_free: cannot read {v:?}"))?;
        }
        if let Some(v) = config.string(&key("min_idle_days")) {
            s.min_idle = days(v, "min_idle_days")?;
        }
        if let Some(v) = config.string(&key("pressure_min_idle_hours")) {
            s.pressure_min_idle = units(v, HOUR, "pressure_min_idle_hours")?;
        }
        if let Some(v) = config.string(&key("max_idle_days")) {
            let d = days(v, "max_idle_days")?;
            s.max_idle = (!d.is_zero()).then_some(d);
        }
        if let Some(v) = config.string(&key("trim_after_days")) {
            let d = days(v, "trim_after_days")?;
            s.trim_after = (!d.is_zero()).then_some(d);
        }
        if let Some(v) = config.string(&key("bloat_min_size")) {
            let Some(Level::Bytes(b)) = Level::parse(v) else {
                return Err(format!(
                    "bloat_min_size: cannot read {v:?} as a size like 5G"
                ));
            };
            s.bloat_min = (b > 0).then_some(b);
        }
        if let Some(v) = config.string(&key("node_modules_idle_days")) {
            let d = days(v, "node_modules_idle_days")?;
            s.node_idle = (!d.is_zero()).then_some(d);
        }
        if let Some(v) = config.list(&key("compact_images")) {
            s.compact_images = paths(v);
        }
        if let Some(v) = config.string(&key("compact_min_size")) {
            let Some(Level::Bytes(b)) = Level::parse(v) else {
                return Err(format!(
                    "compact_min_size: cannot read {v:?} as a size like 10G"
                ));
            };
            s.compact_min = b;
        }
        if let Some(v) = config.list(&key("compact_force_holders")) {
            s.compact_force_holders = v;
        }
        if let Some(v) = config.string(&key("max_depth")) {
            s.max_depth = v
                .parse()
                .map_err(|_| format!("max_depth: cannot read {v:?}"))?;
        }
        if let Some(v) = config.string(&key("deadline_secs")) {
            let secs: u64 = v
                .parse()
                .map_err(|_| format!("deadline_secs: cannot read {v:?}"))?;
            s.deadline = Duration::from_secs(secs.min(270));
        }
        s.validate()?;
        Ok(s)
    }

    /// A directory built in the last day may be between two Cargo invocations
    /// of a running script, with no lock held at the instant we look. One day
    /// is the floor, like `target-sweep`'s `--age`. Under pressure that risk
    /// costs one rebuild against a disk that fails every build, so the
    /// pressure floor may go down to an hour.
    pub fn validate(&self) -> Result<(), String> {
        if self.min_idle < DAY {
            return Err("min_idle_days must be at least 1".into());
        }
        if self.pressure_min_idle < HOUR {
            return Err("pressure_min_idle_hours must be at least 1".into());
        }
        if self.pressure_min_idle > self.min_idle {
            return Err("pressure_min_idle_hours must not exceed min_idle_days".into());
        }
        if self.max_idle.is_some_and(|max| max < self.min_idle) {
            return Err("max_idle_days must not be below min_idle_days".into());
        }
        if self.trim_after.is_some_and(|t| t < DAY) {
            return Err("trim_after_days must be at least 1, or 0 to disable".into());
        }
        if self.node_idle.is_some_and(|n| n < self.min_idle) {
            return Err(
                "node_modules_idle_days must not be below min_idle_days, or 0 to disable".into(),
            );
        }
        if self.roots.is_empty() {
            return Err("roots is empty: nothing would be scanned".into());
        }
        if !self.compact_images.is_empty() && !cfg!(target_os = "macos") {
            return Err("compact_images: sparse bundles and hdiutil are macOS only".into());
        }
        for image in &self.compact_images {
            let sparse = image
                .extension()
                .is_some_and(|e| e == "sparsebundle" || e == "sparseimage");
            if !image.is_absolute() || !sparse {
                return Err(format!(
                    "compact_images: {} is not an absolute path to a .sparsebundle or .sparseimage",
                    image.display()
                ));
            }
        }
        Ok(())
    }
}

/// Home plus the temp directories, where agent worktrees are often created.
pub fn default_roots(home: &Path) -> Vec<PathBuf> {
    let mut raw = vec![home.to_path_buf(), PathBuf::from("/tmp")];
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        raw.push(PathBuf::from(tmpdir));
    }
    canonical_roots(raw, home)
}

/// Roots resolved to real paths, in the order given. `/tmp` is a symlink on
/// macOS and process evidence reports `/private/tmp/…`, so a root left as
/// `/tmp` never matches a dev server's cwd and evicts under it.
///
/// A root inside one listed EARLIER is dropped: the earlier walk covers it. A
/// root listed BEFORE a broader one is kept, so it is walked first and cannot
/// lose the deadline to the rest of the broader tree; the broader walk skips
/// it ([`crate::discover::find`]).
pub fn canonical_roots(raw: Vec<PathBuf>, home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for r in raw {
        let real = std::fs::canonicalize(&r).unwrap_or(r);
        if !roots.iter().any(|kept| real.starts_with(kept)) {
            roots.push(real);
        }
    }
    if roots.is_empty() {
        roots.push(home.to_path_buf());
    }
    roots
}

fn days(raw: &str, name: &str) -> Result<Duration, String> {
    units(raw, DAY, name)
}

fn units(raw: &str, unit: Duration, name: &str) -> Result<Duration, String> {
    let n: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{name}: cannot read {raw:?}"))?;
    Ok(unit * u32::try_from(n).map_err(|_| format!("{name}: {raw} is too large"))?)
}
