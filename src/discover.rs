//! Finding Cargo build directories under a set of roots.
//!
//! A directory counts only when Cargo's own files say Cargo built there: the
//! `CACHEDIR.TAG` Cargo writes, or, where Cargo found the directory already
//! made and wrote no tag, its `.rustc_info.json` beside a profile directory
//! holding Cargo's locks. The name is never evidence: a directory called
//! `target` inside `node_modules` is a package's source, and a build directory
//! moved by `CARGO_TARGET_DIR` or `build.target-dir` may be called anything.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::{node, Target};

/// The standard cache-directory signature (bford.info/cachedir).
/// The file Cargo tags a build directory with.
pub const TAG: &str = "CACHEDIR.TAG";

const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
/// What Cargo writes on the tag's second line. Other tools use the same
/// signature for their own caches, so the signature alone is not enough.
const CARGO_TAG_MARK: &str = "created by cargo";
/// The tag as Cargo writes it, given to an untagged build directory once it
/// is renamed aside so a delete that stops partway still leaves it
/// recognisable.
pub const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
# This file is a cache directory tag created by cargo.\n\
# For information about cache directory tags see https://bford.info/cachedir/\n";
/// Cargo's cache of `rustc -vV`, written at the root of every build directory.
const RUSTC_INFO: &str = ".rustc_info.json";

/// Prefix of a build directory already renamed aside for deletion by an
/// earlier run that was interrupted before the delete finished.
pub const TRASH_PREFIX: &str = ".target-gc-trash.";

/// Never descended into. None of them holds a build directory worth finding,
/// and `node_modules` is where a name-matching cleaner does its damage.
const SKIP_NAMES: [&str; 8] = [
    ".git",
    "node_modules",
    ".Trash",
    ".npm",
    ".bun",
    ".pnpm-store",
    ".rustup",
    ".cargo",
];

/// The files Cargo keeps its per-profile locks in. Their presence marks a
/// profile directory; see [`crate::liveness`] for what holding them means.
pub const LOCK_FILES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

#[derive(Debug, Default)]
pub struct Found {
    pub targets: Vec<Target>,
    /// Build directories an interrupted run renamed aside and never finished
    /// deleting.
    pub trash: Vec<PathBuf>,
    /// `node_modules` that belong to a project; see [`crate::node`].
    pub node_modules: Vec<PathBuf>,
    /// `node_modules` an interrupted run renamed aside.
    pub node_trash: Vec<PathBuf>,
    /// Directories that could not be read (permission, a vanished path).
    pub unreadable: usize,
    /// The walk hit its deadline; what was found is still accurate, the rest
    /// was not looked at.
    pub incomplete: bool,
}

pub struct Walk<'a> {
    pub roots: &'a [PathBuf],
    /// Absolute paths never descended into (e.g. `~/Library`).
    pub skip_paths: &'a [PathBuf],
    pub max_depth: usize,
    pub deadline: Instant,
}

/// Walks the roots in the order given, each to completion before the next, so
/// the roots listed first are the ones a deadline cannot cut.
pub fn find(walk: &Walk<'_>) -> Found {
    let mut found = Found::default();
    let mut stack: Vec<(PathBuf, usize)> =
        walk.roots.iter().rev().map(|r| (r.clone(), 0)).collect();

    while let Some((dir, depth)) = stack.pop() {
        if Instant::now() >= walk.deadline {
            found.incomplete = true;
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            found.unreadable += 1;
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // A nested root is walked on its own; reaching it again through a
            // broader root would list its build directories twice.
            if walk.skip_paths.contains(&path) || walk.roots.contains(&path) {
                continue;
            }
            if name == node::DIR_NAME {
                if node::is_project_deps(&path, walk.roots) {
                    found.node_modules.push(path);
                }
                continue;
            }
            if name.starts_with(node::TRASH_PREFIX) {
                found.node_trash.push(path);
                continue;
            }
            if SKIP_NAMES.contains(&name.as_ref()) {
                continue;
            }
            if name.starts_with(TRASH_PREFIX) {
                // Empty: a run stopped between the tag and the directory.
                if is_cargo_build_dir(&path) || is_empty_dir(&path) {
                    found.trash.push(path);
                }
                continue;
            }
            if is_cargo_build_dir(&path) {
                found.targets.push(target_at(path));
                continue;
            }
            if depth + 1 < walk.max_depth {
                stack.push((path, depth + 1));
            }
        }
    }
    found.targets.sort_by(|a, b| a.path.cmp(&b.path));
    found.node_modules.sort();
    found
}

pub fn target_at(path: PathBuf) -> Target {
    let project = path
        .parent()
        .map_or_else(|| path.clone(), Path::to_path_buf);
    let last_activity = last_activity(&path);
    Target {
        path,
        project,
        last_activity,
    }
}

/// `true` when Cargo built into `dir`: it holds a `CACHEDIR.TAG` Cargo wrote,
/// or Cargo's own root file and a profile directory with Cargo's locks.
pub fn is_cargo_build_dir(dir: &Path) -> bool {
    has_cargo_tag(dir) || is_untagged_cargo_build_dir(dir)
}

/// A directory, not a symlink to one. A path built under a build directory
/// and then deleted from must pass this at every level it was not listed at,
/// or the delete lands in whatever the link points at.
pub fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

/// `path` lies inside `root`, and `root` and every directory between them is
/// a real directory, so a delete of `path` cannot land outside `root`.
pub fn reached_without_links(root: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<Component> = rest.components().collect();
    let Some((_, between)) = parts.split_last() else {
        return false;
    };
    if !is_real_dir(root) || !parts.iter().all(|c| matches!(c, Component::Normal(_))) {
        return false;
    }
    let mut dir = root.to_path_buf();
    between.iter().all(|c| {
        dir.push(c);
        is_real_dir(&dir)
    })
}

/// A real directory (not a symlink) with nothing in it.
pub fn is_empty_dir(dir: &Path) -> bool {
    is_real_dir(dir) && fs::read_dir(dir).is_ok_and(|mut rd| rd.next().is_none())
}

pub fn has_cargo_tag(dir: &Path) -> bool {
    let Ok(tag) = fs::read_to_string(dir.join(TAG)) else {
        return false;
    };
    tag.starts_with(CACHEDIR_SIGNATURE) && tag.contains(CARGO_TAG_MARK)
}

/// Cargo writes the tag only when it creates the directory. One something else
/// created first (an editor's check run, `mkdir target/tmp`, or a copy of
/// such a directory) never gets one, yet it holds builds like any other. Cargo
/// rewrites `.rustc_info.json` at its root on every build, and a profile
/// directory holds Cargo's lock files; together they are Cargo's, whatever
/// the directory is called.
fn is_untagged_cargo_build_dir(dir: &Path) -> bool {
    dir.join(RUSTC_INFO).is_file() && !profile_dirs(dir).is_empty()
}

/// A profile directory is where Cargo keeps its lock files: `<target>/debug`,
/// or `<target>/<triple>/release` for a cross build.
pub fn is_profile_dir(dir: &Path) -> bool {
    LOCK_FILES.iter().any(|lock| dir.join(lock).is_file())
}

/// Every profile directory in a build directory: one level down for host
/// builds, two for cross builds.
pub fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for level1 in subdirs(target) {
        if is_profile_dir(&level1) {
            out.push(level1);
            continue;
        }
        out.extend(subdirs(&level1).into_iter().filter(|d| is_profile_dir(d)));
    }
    out.sort();
    out
}

/// Every profile's `deps/` in a build directory, none of them reached
/// through a symlink: empty when `target` is itself a link.
pub fn deps_dirs(target: &Path) -> Vec<PathBuf> {
    if !is_real_dir(target) {
        return Vec::new();
    }
    profile_dirs(target)
        .into_iter()
        .map(|p| p.join("deps"))
        .filter(|d| is_real_dir(d))
        .collect()
}

/// When Cargo last wrote into this build directory.
///
/// Compiling a crate creates files in `<profile>/deps`, `.fingerprint`, `build`
/// and `incremental`, which moves THOSE directories' mtimes; the build
/// directory's own mtime barely moves. So this reads the build directory, its
/// children, their children, and the children of every profile directory —
/// a few hundred stats, never a walk of the tens of thousands of artifacts.
/// Access time is not used: APFS does not maintain it and Linux coalesces it.
pub fn last_activity(target: &Path) -> SystemTime {
    let mut newest = mtime(target);
    for level1 in children(target) {
        newest = newest.max(mtime(&level1));
        if !level1.is_dir() {
            continue;
        }
        for level2 in children(&level1) {
            newest = newest.max(mtime(&level2));
            if level2.is_dir() && is_profile_dir(&level2) {
                for level3 in children(&level2) {
                    newest = newest.max(mtime(&level3));
                }
            }
        }
    }
    newest
}

fn mtime(path: &Path) -> SystemTime {
    fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn children(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Allocated bytes under `dir` — an UPPER bound on what deleting it frees,
/// because copy-on-write clones share blocks. Shown for orientation only; an
/// eviction measures the real number with `df`.
pub fn allocated_bytes(dir: &Path) -> u64 {
    allocated_bytes_until(dir, None).unwrap_or(0)
}

/// [`allocated_bytes`], or `None` once `deadline` passes. A build directory
/// holds tens of thousands of files, so sizing a hundred of them takes minutes;
/// a caller with a deadline must not spend it on a number shown for
/// orientation.
pub fn allocated_bytes_until(dir: &Path, deadline: Option<Instant>) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return None;
        }
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for (i, entry) in entries.flatten().enumerate() {
            // One directory can hold tens of thousands of entries.
            if i % 1024 == 1023 && deadline.is_some_and(|at| Instant::now() >= at) {
                return None;
            }
            let Ok(meta) = entry.metadata() else { continue };
            total += meta.blocks() * 512;
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Some(total)
}
