//! Deleting a tree in this process, one entry at a time, never past a
//! deadline.
//!
//! A delete runs in-process rather than as a helper, so no timeout can stop
//! it; under the scheduled job's low-priority I/O a 50 GiB build directory
//! takes minutes. Every eviction, trash, trim, `node_modules` and scratch
//! delete goes through here so the run's deadline is checked before each
//! entry. What a stopped delete leaves sits in a trash directory the next run
//! finishes, or is planned again from scratch.
//!
//! Known limit: directories are listed and recursed by path. A process of the
//! same user that swaps a directory inside the tree for a symlink between the
//! listing and the recursion has the link's target emptied. Closing that needs
//! `openat` with `O_NOFOLLOW`, which std does not expose and this crate does
//! not add `libc` for; the trees deleted here are renamed aside first (or are
//! rustc scratch), so no other process is expected inside them.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    All,
    /// The deadline came first; part of the tree is still there.
    Stopped,
}

/// Delete `dir` and everything in it, or as much as fits before `until`.
pub fn tree(dir: &Path, until: Instant) -> io::Result<Removed> {
    tree_except(dir, None, until)
}

/// [`tree`], with the entry named `last` in `dir` itself removed only after
/// everything else, so a stopped or failed delete still leaves it. A symlink
/// in `dir`'s place is removed as a link; what it points at is never read.
pub fn tree_except(dir: &Path, last: Option<&OsStr>, until: Instant) -> io::Result<Removed> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        retry_outside(dir.parent(), || fs::remove_file(dir))?;
        return Ok(Removed::All);
    }
    if dir
        .parent()
        .and_then(|p| fs::metadata(p).ok())
        .is_some_and(|p| p.dev() != meta.dev())
    {
        return Err(mount_point(dir));
    }
    // A second pass catches what was written into the tree while the first
    // ran, before `last` goes.
    for _ in 0..2 {
        if !empty(dir, meta.dev(), last, until)? {
            return Ok(Removed::Stopped);
        }
    }
    let Some(name) = last else {
        retry_outside(dir.parent(), || fs::remove_dir(dir))?;
        return Ok(Removed::All);
    };
    if Instant::now() >= until {
        return Ok(Removed::Stopped);
    }
    let kept = dir.join(name);
    let saved = fs::read(&kept).ok();
    match fs::remove_file(&kept) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    if let Err(e) = retry_outside(dir.parent(), || fs::remove_dir(dir)) {
        // Left without `last`, the directory would never be recognised again.
        if let Some(bytes) = saved {
            let _ = fs::write(&kept, bytes);
        }
        return Err(e);
    }
    Ok(Removed::All)
}

/// Remove `path`, a file, a symlink or a whole directory, before `until`.
pub fn path(path: &Path, until: Instant) -> io::Result<Removed> {
    if Instant::now() >= until {
        return Ok(Removed::Stopped);
    }
    if fs::symlink_metadata(path)?.is_dir() {
        tree(path, until)
    } else {
        retry_outside(path.parent(), || fs::remove_file(path))?;
        Ok(Removed::All)
    }
}

fn mount_point(dir: &Path) -> io::Error {
    io::Error::other(format!(
        "{} is another filesystem's mount point; left in place",
        dir.display()
    ))
}

/// Everything in `dir` except `keep`; `false` once `until` stops it. An
/// entry's type comes from the listing, which never follows a link, so a
/// symlink is removed as a link; a directory on another filesystem (a mount
/// point) stops the delete with an error and is left in place.
fn empty(dir: &Path, dev: u64, keep: Option<&OsStr>, until: Instant) -> io::Result<bool> {
    for entry in read_dir(dir)? {
        if Instant::now() >= until {
            return Ok(false);
        }
        let entry = entry?;
        if keep.is_some_and(|k| entry.file_name() == k) {
            continue;
        }
        let p = entry.path();
        let is_dir = match with_search(dir, || entry.file_type()) {
            Ok(t) => t.is_dir(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if is_dir {
            let meta = match with_search(dir, || fs::symlink_metadata(&p)) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !meta.is_dir() {
                // Swapped for a file or a symlink since the listing.
                retry_in(Some(dir), || fs::remove_file(&p))?;
                continue;
            }
            if meta.dev() != dev {
                return Err(mount_point(&p));
            }
            if !empty(&p, dev, None, until)? {
                return Ok(false);
            }
            retry_in(Some(dir), || fs::remove_dir(&p))?;
        } else {
            retry_in(Some(dir), || fs::remove_file(&p))?;
        }
    }
    Ok(true)
}

/// A directory shipped without read or search permission is opened, and its
/// entries looked at, once its owner may; never through a symlink.
fn read_dir(dir: &Path) -> io::Result<fs::ReadDir> {
    with_search(dir, || fs::read_dir(dir))
}

fn with_search<T>(dir: &Path, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match op() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if !owner_may_enter(dir)? {
                return Err(e);
            }
            op()
        }
        other => other,
    }
}

/// Give `dir` u+rwx, unless it is a symlink (its mode would be the link's and
/// the chmod would land on its target). `false` when left alone.
fn owner_may_enter(dir: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Ok(false);
    }
    let mut perms = meta.permissions();
    perms.set_mode(perms.mode() | 0o700);
    fs::set_permissions(dir, perms)?;
    Ok(true)
}

/// [`retry_in`] for an entry whose parent is outside the tree being deleted:
/// the parent gets its mode back afterwards.
fn retry_outside(parent: Option<&Path>, remove: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mode = parent
        .and_then(|p| fs::symlink_metadata(p).ok())
        .map(|m| m.permissions());
    let result = retry_in(parent, remove);
    if let (Some(parent), Some(mode)) = (parent, mode) {
        if fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir() && m.permissions() != mode) {
            let _ = fs::set_permissions(parent, mode);
        }
    }
    result
}

/// Put `bytes` at `path` as a new file, replacing whatever entry is there
/// (a symlink is removed as a link, never written through). A read-only
/// parent is made writable by its owner, as for a delete.
pub fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    retry_in(path.parent(), || fs::remove_file(path))?;
    retry_in(path.parent(), || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .write_all(bytes)
    })
}

/// Packages ship read-only directories, whose entries cannot be removed.
/// On a refusal the parent is made writable by its owner and the remove is
/// tried once more. A parent that is a symlink is left alone: its mode is the
/// link's, and the chmod would land on whatever it points at.
fn retry_in(parent: Option<&Path>, mut remove: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    match remove() {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let Some(parent) = parent else {
                return Err(e);
            };
            if !owner_may_enter(parent)? {
                return Err(e);
            }
            match remove() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }
        Err(e) => Err(e),
    }
}
