//! An in-process delete checks the deadline before each entry and leaves the
//! rest; a later one finishes it.

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::time::Instant;

use common::{far, scratch};
use target_gc::delete::{self, Removed};

fn tree(root: &Path) {
    fs::create_dir_all(root.join("a/b")).expect("mkdir");
    for i in 0..20 {
        fs::write(root.join(format!("a/b/f{i}")), b"x").expect("write");
    }
    fs::write(root.join("TAG"), b"tag").expect("tag");
}

#[test]
fn a_delete_stops_at_its_deadline_and_a_later_one_finishes() {
    let root = scratch("delete-stop");
    let dir = root.join("t");
    tree(&dir);
    assert_eq!(
        delete::tree(&dir, Instant::now()).expect("stop"),
        Removed::Stopped
    );
    assert!(
        dir.join("a/b/f0").exists(),
        "nothing goes past the deadline"
    );
    assert_eq!(delete::tree(&dir, far()).expect("finish"), Removed::All);
    assert!(!dir.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn the_entry_kept_for_last_survives_a_stopped_delete() {
    let root = scratch("delete-last");
    let dir = root.join("t");
    tree(&dir);
    let tag = OsStr::new("TAG");
    assert_eq!(
        delete::tree_except(&dir, Some(tag), Instant::now()).expect("stop"),
        Removed::Stopped
    );
    assert!(dir.join("TAG").exists());
    assert_eq!(
        delete::tree_except(&dir, Some(tag), far()).expect("finish"),
        Removed::All
    );
    assert!(!dir.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn read_only_directories_are_emptied_and_symlinks_removed_not_followed() {
    let root = scratch("delete-readonly");
    let dir = root.join("t");
    let outside = root.join("outside");
    fs::create_dir_all(dir.join("pkg/lib")).expect("mkdir");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(outside.join("keep"), b"k").expect("keep");
    fs::write(dir.join("pkg/lib/index.js"), b"x").expect("write");
    symlink(&outside, dir.join("pkg/link")).expect("symlink");
    for d in ["pkg/lib", "pkg"] {
        fs::set_permissions(dir.join(d), fs::Permissions::from_mode(0o555)).expect("chmod");
    }
    assert_eq!(delete::tree(&dir, far()).expect("delete"), Removed::All);
    assert!(!dir.exists());
    assert!(outside.join("keep").exists());
    let _ = fs::remove_dir_all(&root);
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("lstat")
        .permissions()
        .mode()
        & 0o7777
}

#[test]
fn a_symlink_in_the_trees_place_is_removed_as_a_link() {
    let root = scratch("delete-root-link");
    let outside = root.join("outside");
    fs::create_dir_all(&outside).expect("mkdir");
    fs::write(outside.join("keep"), b"k").expect("keep");
    let link = root.join("t");
    symlink(&outside, &link).expect("symlink");
    assert_eq!(delete::tree(&link, far()).expect("delete"), Removed::All);
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(
        outside.join("keep").exists(),
        "the link's target was emptied"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn the_entry_kept_for_last_is_put_back_when_the_directory_cannot_go() {
    let root = scratch("delete-restore");
    // The tree sits in a read-only directory reached through a symlink, which
    // is never made writable, so its own removal fails after the tag went.
    let real = root.join("real");
    let dir = real.join("t");
    tree(&dir);
    let via = root.join("via");
    symlink(&real, &via).expect("symlink");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o555)).expect("chmod");

    let tag = OsStr::new("TAG");
    assert!(delete::tree_except(&via.join("t"), Some(tag), far()).is_err());
    assert_eq!(fs::read(dir.join("TAG")).expect("tag back"), b"tag");
    assert!(!dir.join("a").exists());
    assert_eq!(
        mode(&real),
        0o555,
        "chmod went through the symlinked parent"
    );

    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).expect("chmod back");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn files_written_during_a_large_delete_never_leave_it_without_its_tag() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    let root = scratch("delete-late-writes");
    let dir = root.join("t");
    fs::create_dir_all(dir.join("deps")).expect("mkdir");
    for i in 0..30_000 {
        fs::write(dir.join(format!("deps/f{i}")), b"").expect("write");
    }
    fs::write(dir.join("TAG"), b"tag").expect("tag");
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (dir, done) = (dir.clone(), Arc::clone(&done));
        thread::spawn(move || {
            // A build script or editor still writing into the old tree.
            let mut i = 0;
            while !done.load(Ordering::Relaxed) {
                let _ = fs::write(dir.join(format!("late{i}")), b"");
                i += 1;
            }
        })
    };
    let result = delete::tree_except(&dir, Some(OsStr::new("TAG")), far());
    done.store(true, Ordering::Relaxed);
    writer.join().expect("writer");
    assert!(
        !dir.exists() || dir.join("TAG").is_file(),
        "{result:?}: left without its tag, no run would recognise it"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_directory_without_read_permission_is_still_deleted() {
    let root = scratch("delete-unreadable");
    let dir = root.join("t");
    fs::create_dir_all(dir.join("pkg/locked")).expect("mkdir");
    fs::write(dir.join("pkg/locked/f"), b"x").expect("write");
    fs::set_permissions(dir.join("pkg/locked"), fs::Permissions::from_mode(0o000)).expect("chmod");
    assert_eq!(delete::tree(&dir, far()).expect("delete"), Removed::All);
    assert!(!dir.exists());
    let _ = fs::remove_dir_all(&root);
}

/// A real mount point needs `hdiutil`, so macOS only.
#[cfg(target_os = "macos")]
#[test]
fn a_mount_point_inside_the_tree_is_left_and_reported() {
    use std::process::Command;
    let root = scratch("delete-mount");
    let dir = root.join("t");
    let mnt = dir.join("mnt");
    fs::create_dir_all(&mnt).expect("mkdir");
    let image = root.join("m.dmg");
    let ok = Command::new("/usr/bin/hdiutil")
        .args([
            "create", "-quiet", "-size", "4m", "-fs", "HFS+", "-volname", "tgc-del",
        ])
        .arg(&image)
        .status()
        .expect("create");
    assert!(ok.success());
    let ok = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
        .arg(&mnt)
        .arg(&image)
        .status()
        .expect("attach");
    assert!(ok.success());
    fs::write(mnt.join("inside"), b"x").expect("write inside");

    let err = delete::tree(&dir, far()).expect_err("crossed a mount point");
    let kept = mnt.join("inside").exists();
    let _ = Command::new("/usr/bin/hdiutil")
        .args(["detach", "-quiet", "-force"])
        .arg(&mnt)
        .status();
    assert!(err.to_string().contains("mount point"), "{err}");
    assert!(kept, "a file on the mounted filesystem was deleted");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_directory_readable_but_not_searchable_is_still_deleted() {
    let root = scratch("delete-no-search");
    let dir = root.join("t");
    // Only a directory inside: the first thing looked at is its type, not a
    // file whose removal would make the parent writable anyway.
    fs::create_dir_all(dir.join("pkg/sub")).expect("mkdir");
    fs::write(dir.join("pkg/sub/f"), b"x").expect("write");
    fs::set_permissions(dir.join("pkg"), fs::Permissions::from_mode(0o444)).expect("chmod");
    assert_eq!(delete::tree(&dir, far()).expect("delete"), Removed::All);
    assert!(!dir.exists());
    let _ = fs::remove_dir_all(&root);
}

/// A real mount point needs `hdiutil`, so macOS only.
#[cfg(target_os = "macos")]
#[test]
fn a_tree_that_is_itself_a_mount_point_is_left_and_reported() {
    use std::process::Command;
    let root = scratch("delete-mount-root");
    let mnt = root.join("mnt");
    fs::create_dir_all(&mnt).expect("mkdir");
    let image = root.join("m.dmg");
    let ok = Command::new("/usr/bin/hdiutil")
        .args([
            "create", "-quiet", "-size", "4m", "-fs", "HFS+", "-volname", "tgc-root",
        ])
        .arg(&image)
        .status()
        .expect("create");
    assert!(ok.success());
    let ok = Command::new("/usr/bin/hdiutil")
        .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
        .arg(&mnt)
        .arg(&image)
        .status()
        .expect("attach");
    assert!(ok.success());
    fs::write(mnt.join("inside"), b"x").expect("write inside");

    let err = delete::tree(&mnt, far()).expect_err("emptied a mounted filesystem");
    let kept = mnt.join("inside").exists();
    let _ = Command::new("/usr/bin/hdiutil")
        .args(["detach", "-quiet", "-force"])
        .arg(&mnt)
        .status();
    assert!(err.to_string().contains("mount point"), "{err}");
    assert!(kept, "a file on the mounted filesystem was deleted");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_read_only_parent_of_the_tree_gets_its_mode_back() {
    let root = scratch("delete-parent-mode");
    let parent = root.join("parent");
    let dir = parent.join("t");
    tree(&dir);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).expect("read-only");
    let result = delete::tree(&dir, far());
    let mode = fs::metadata(&parent).expect("stat").permissions().mode() & 0o777;
    let _ = fs::set_permissions(&parent, fs::Permissions::from_mode(0o755));
    assert_eq!(result.expect("delete"), Removed::All);
    assert!(!dir.exists());
    assert_eq!(mode, 0o555, "parent left writable");
    let _ = fs::remove_dir_all(&root);
}

/// A directory swapped for a symlink after the listing saw it is removed as
/// a link. The swaps run ahead of the delete, inside the batch the listing
/// has already read.
#[test]
fn a_directory_swapped_for_a_symlink_mid_delete_is_removed_as_a_link() {
    use std::thread;
    let root = scratch("delete-swap");
    let outside = root.join("outside");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(outside.join("precious"), b"keep").expect("precious");
    let moved = root.join("moved");
    fs::create_dir_all(&moved).expect("mkdir moved");
    let dir = root.join("t");
    for i in 0..200 {
        let d = dir.join(format!("d{i:03}"));
        fs::create_dir_all(&d).expect("mkdir");
        for j in 0..40 {
            fs::write(d.join(format!("f{j}")), b"x").expect("write");
        }
    }
    let order: Vec<String> = fs::read_dir(&dir)
        .expect("list")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let swapper = {
        let (dir, outside, moved, order) =
            (dir.clone(), outside.clone(), moved.clone(), order.clone());
        thread::spawn(move || {
            while dir.join(&order[0]).exists() {
                thread::yield_now();
            }
            for name in &order[8..40] {
                if fs::rename(dir.join(name), moved.join(name)).is_ok() {
                    let _ = symlink(&outside, dir.join(name));
                }
            }
        })
    };
    let result = delete::tree(&dir, far());
    swapper.join().expect("swapper");
    assert!(
        outside.join("precious").exists(),
        "deleted through a swapped-in link"
    );
    assert_eq!(result.expect("delete"), Removed::All);
    let _ = fs::remove_dir_all(&root);
}
