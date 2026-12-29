//! Removing a build directory: re-verify, hold the locks, rename aside, delete.

mod common;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{backdate, backdate_tree, cargo_target, far, scratch, DAY};
use target_gc::delete::Removed;
use target_gc::discover::{find, target_at, Found, Walk};
use target_gc::evict::{evict, remove_trash, Refusal};
use target_gc::liveness::{Evidence, Kind, DEFAULT_WRITERS};

fn leftovers(dir: &std::path::Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("read")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn an_idle_directory_is_removed_and_leaves_nothing_behind() {
    let root = scratch("evict-ok");
    let target = cargo_target(&root.join("proj/target"));
    fs::write(root.join("proj/Cargo.toml"), "[package]\n").expect("manifest");
    backdate_tree(&target, 40 * DAY);

    evict(&target_at(target.clone()), &[], &[], far()).expect("evict");
    assert!(!target.exists());
    assert_eq!(leftovers(&root.join("proj")), ["Cargo.toml"]);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_build_that_holds_a_lock_keeps_its_directory() {
    let root = scratch("evict-locked");
    let target = cargo_target(&root.join("proj/target"));
    let t = target_at(target.clone());
    let build = File::open(target.join("debug/.cargo-lock")).expect("open");
    build.lock().expect("lock");

    let refused = evict(&t, &[], &[], far()).expect_err("evicted under a held lock");
    assert!(matches!(refused, Refusal::Skipped(_)), "{refused:?}");
    assert!(target.join("debug/deps").exists());
    drop(build);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_directory_built_after_the_scan_is_left_alone() {
    let root = scratch("evict-rebuilt");
    let target = cargo_target(&root.join("proj/target"));
    backdate_tree(&target, 40 * DAY);
    let scanned = target_at(target.clone());
    backdate(&target.join("debug/deps"), Duration::from_secs(5));

    let refused = evict(&scanned, &[], &[], far()).expect_err("evicted a rebuilt directory");
    assert_eq!(refused.reason(), "built since the scan");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_process_in_the_project_keeps_it() {
    let root = scratch("evict-in-use");
    let target = cargo_target(&root.join("proj/target"));
    let t = target_at(target.clone());
    let dev_server = Evidence {
        pid: 7,
        command: "dx".into(),
        kind: Kind::Cwd,
        path: root.join("proj"),
    };
    assert!(evict(&t, &[dev_server], &writers(), far()).is_err());
    assert!(target.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_session_that_only_sits_in_the_project_does_not_keep_it() {
    let root = scratch("evict-idle-session");
    let target = cargo_target(&root.join("proj/target"));
    backdate_tree(&target, 40 * DAY);
    let session = Evidence {
        pid: 8,
        command: "2.1.287".into(),
        kind: Kind::Cwd,
        path: root.join("proj"),
    };
    evict(&target_at(target.clone()), &[session], &writers(), far()).expect("evict");
    assert!(!target.exists());
    let _ = fs::remove_dir_all(&root);
}

fn writers() -> Vec<String> {
    DEFAULT_WRITERS.iter().map(|w| (*w).to_string()).collect()
}

#[test]
fn an_untagged_directory_is_refused_even_if_the_plan_named_it() {
    let root = scratch("evict-untagged");
    let dir = root.join("proj/target");
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(dir.join("es5.js"), "x").expect("write");
    let t = target_gc::Target {
        path: dir.clone(),
        project: root.join("proj"),
        last_activity: std::time::SystemTime::now(),
    };
    assert!(evict(&t, &[], &[], far()).is_err());
    assert!(dir.join("es5.js").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn trash_is_finished_only_when_it_is_ours() {
    let root = scratch("trash-finish");
    let ours = cargo_target(&root.join(".target-gc-trash.target.1.2"));
    let not_ours = cargo_target(&root.join("target"));
    let untagged: PathBuf = root.join(".target-gc-trash.docs.1.2");
    fs::create_dir_all(&untagged).expect("mkdir");
    fs::write(untagged.join("notes"), "x").expect("not cargo's");

    remove_trash(&ours, far()).expect("remove ours");
    assert!(!ours.exists());
    assert!(remove_trash(&not_ours, far()).is_err());
    assert!(remove_trash(&untagged, far()).is_err());
    assert!(not_ours.exists() && untagged.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_delete_that_stops_partway_keeps_the_tag_so_the_next_run_finishes_it() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = scratch("trash-tag-last");
    // The trash sits in a read-only directory reached through a symlink,
    // which the delete never makes writable, so the last step fails.
    let real = root.join("real");
    let trash = cargo_target(&real.join(".target-gc-trash.target.1.2"));
    fs::write(trash.join("debug/deps/file"), b"x").expect("write");
    let via = root.join("via");
    symlink(&real, &via).expect("symlink");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o555)).expect("chmod");

    let through = via.join(".target-gc-trash.target.1.2");
    assert!(remove_trash(&through, far()).is_err());
    assert!(trash.join("CACHEDIR.TAG").is_file());

    fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).expect("chmod back");
    remove_trash(&trash, far()).expect("finish");
    assert!(!trash.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_eviction_whose_deadline_has_passed_leaves_the_directory_where_it_is() {
    let root = scratch("evict-stopped");
    let target = cargo_target(&root.join("proj/target"));
    fs::write(root.join("proj/Cargo.toml"), "[package]\n").expect("manifest");
    backdate_tree(&target, 40 * DAY);

    let stopped = evict(&target_at(target.clone()), &[], &[], Instant::now())
        .expect_err("renamed past the deadline");
    assert!(matches!(stopped, Refusal::Stopped(_)), "{stopped:?}");
    assert!(target.join("CACHEDIR.TAG").is_file(), "moved or deleted");
    assert!(!leftovers(&root.join("proj"))
        .iter()
        .any(|n| n.starts_with(".target-gc-trash")));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn trash_stopped_at_the_deadline_is_finished_by_the_next_run() {
    let root = scratch("trash-stopped");
    let trash = cargo_target(&root.join("proj/.target-gc-trash.target.1.2"));
    assert_eq!(remove_trash(&trash, Instant::now()), Ok(Removed::Stopped));
    assert!(trash.join("CACHEDIR.TAG").is_file());
    assert_eq!(remove_trash(&trash, far()), Ok(Removed::All));
    assert!(!trash.exists());
    let _ = fs::remove_dir_all(&root);
}

fn walk(root: &Path) -> Found {
    find(&Walk {
        roots: &[root.to_path_buf()],
        skip_paths: &[],
        max_depth: 8,
        deadline: far(),
    })
}

#[test]
fn an_untagged_build_directory_is_tagged_before_its_delete_so_a_stopped_one_is_found_again() {
    let root = scratch("trash-untagged");
    // Cargo's without a tag: `.rustc_info.json` and a profile lock.
    let trash = root.join("proj/.target-gc-trash.target.1.2");
    fs::create_dir_all(trash.join("debug/deps")).expect("mkdir");
    fs::write(trash.join(".rustc_info.json"), "{}").expect("rustc info");
    fs::write(trash.join("debug/.cargo-lock"), "").expect("lock");
    fs::write(trash.join("debug/deps/libx.rlib"), vec![0u8; 64]).expect("rlib");
    assert_eq!(walk(&root).trash, vec![trash.clone()]);

    assert_eq!(remove_trash(&trash, Instant::now()), Ok(Removed::Stopped));
    assert!(trash.join("CACHEDIR.TAG").is_file(), "left untagged");
    // What marked it as Cargo's went first; the tag still does.
    fs::remove_file(trash.join(".rustc_info.json")).expect("rm rustc info");
    fs::remove_file(trash.join("debug/.cargo-lock")).expect("rm lock");
    assert_eq!(walk(&root).trash, vec![trash.clone()], "stranded");
    assert_eq!(remove_trash(&trash, far()), Ok(Removed::All));
    assert!(!trash.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_empty_trash_directory_is_found_and_removed() {
    let root = scratch("trash-empty");
    let empty = root.join("proj/.target-gc-trash.target.1.2");
    fs::create_dir_all(&empty).expect("mkdir");
    let other = root.join("proj/.target-gc-trash.notes");
    fs::create_dir_all(&other).expect("mkdir other");
    fs::write(other.join("keep"), "x").expect("keep");
    assert_eq!(walk(&root).trash, vec![empty.clone()]);
    assert_eq!(remove_trash(&empty, far()), Ok(Removed::All));
    assert!(!empty.exists());
    assert!(other.join("keep").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_symlinked_tag_in_read_only_trash_is_replaced_not_written_through() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = scratch("trash-tag-link");
    let precious = root.join("precious");
    fs::write(&precious, "keep me").expect("precious");
    let trash = root.join("proj/.target-gc-trash.target.1.2");
    fs::create_dir_all(trash.join("debug")).expect("mkdir");
    fs::write(trash.join(".rustc_info.json"), "{}").expect("rustc info");
    fs::write(trash.join("debug/.cargo-lock"), "").expect("lock");
    symlink(&precious, trash.join("CACHEDIR.TAG")).expect("symlink tag");
    fs::set_permissions(&trash, fs::Permissions::from_mode(0o555)).expect("read-only");

    let result = remove_trash(&trash, far());
    let _ = fs::set_permissions(&trash, fs::Permissions::from_mode(0o755));
    assert_eq!(result, Ok(Removed::All));
    assert_eq!(fs::read_to_string(&precious).expect("read"), "keep me");
    let _ = fs::remove_dir_all(&root);
}
