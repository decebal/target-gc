//! Trimming superseded `deps/` artifacts from a build directory that is kept.

mod common;

use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use common::{backdate, cargo_target, far, scratch, DAY};
use target_gc::trim::{self, split_name, KEEP_PER_STEM};

fn artifact(deps: &Path, name: &str, ago: Duration) {
    let path = deps.join(name);
    fs::write(&path, vec![0u8; 4096]).expect("write artifact");
    backdate(&path, ago);
}

fn names(deps: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(deps)
        .expect("read deps")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn never(_: &Path) -> bool {
    false
}

#[test]
fn a_name_needs_a_sixteen_hex_hash_to_be_planned() {
    assert_eq!(
        split_name("libfoo-0123456789abcdef.rlib"),
        Some(("libfoo", "0123456789abcdef"))
    );
    assert_eq!(
        split_name("my_app-0123456789abcdef"),
        Some(("my_app", "0123456789abcdef"))
    );
    assert_eq!(
        split_name("my_app-0123456789abcdef.dSYM"),
        Some(("my_app", "0123456789abcdef"))
    );
    assert_eq!(split_name("libfoo.rlib"), None);
    assert_eq!(split_name("rustcXyZ123"), None);
    assert_eq!(split_name("foo-bar"), None);
    assert_eq!(split_name("-0123456789abcdef"), None);
}

#[test]
fn old_hashes_go_and_the_newest_ones_stay() {
    let root = scratch("trim-old");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    for (i, hash) in [
        "aaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbb",
        "cccccccccccccccc",
        "dddddddddddddddd",
    ]
    .iter()
    .enumerate()
    {
        let ago = (10 - i as u32) * DAY;
        artifact(&deps, &format!("app-{hash}"), ago);
        artifact(&deps, &format!("app-{hash}.d"), ago);
    }

    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &never, far());
    assert_eq!(plan.artifacts.len(), 4 - KEEP_PER_STEM);
    trim::trim(&target, &plan, far()).expect("trim");

    let left = names(&deps);
    assert!(left.contains(&"app-dddddddddddddddd".to_string()));
    assert!(left.contains(&"app-cccccccccccccccc.d".to_string()));
    assert!(
        !left.iter().any(|n| n.starts_with("app-aaaaaaaaaaaaaaaa")),
        "{left:?}"
    );
    assert!(
        !left.iter().any(|n| n.starts_with("app-bbbbbbbbbbbbbbbb")),
        "{left:?}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_superseded_artifact_built_recently_stays() {
    let root = scratch("trim-recent");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    artifact(&deps, "app-aaaaaaaaaaaaaaaa", Duration::from_secs(3600));
    artifact(&deps, "app-bbbbbbbbbbbbbbbb", Duration::from_secs(1800));
    artifact(&deps, "app-cccccccccccccccc", Duration::from_secs(60));

    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &never, far());
    assert!(plan.artifacts.is_empty(), "{:?}", plan.artifacts);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_lone_old_dependency_is_never_touched() {
    let root = scratch("trim-lone");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    artifact(&deps, "libserde-aaaaaaaaaaaaaaaa.rlib", 90 * DAY);
    artifact(&deps, "libserde-aaaaaaaaaaaaaaaa.rmeta", 90 * DAY);

    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &never, far());
    assert!(plan.artifacts.is_empty());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_running_build_blocks_the_trim_and_nothing_is_removed() {
    let root = scratch("trim-locked");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    for (i, hash) in ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "cccccccccccccccc"]
        .iter()
        .enumerate()
    {
        artifact(&deps, &format!("app-{hash}"), (10 - i as u32) * DAY);
    }
    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &never, far());
    assert_eq!(plan.artifacts.len(), 1);

    let build = File::open(target.join("debug/.cargo-lock")).expect("open lock");
    build.lock().expect("lock");
    assert!(trim::trim(&target, &plan, far()).is_err());
    assert!(deps.join("app-aaaaaaaaaaaaaaaa").exists());
    drop(build);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_artifact_the_caller_keeps_survives() {
    let root = scratch("trim-keep");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    for (i, hash) in ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "cccccccccccccccc"]
        .iter()
        .enumerate()
    {
        artifact(&deps, &format!("app-{hash}"), (10 - i as u32) * DAY);
    }
    let running = deps.join("app-aaaaaaaaaaaaaaaa");
    let keep = |p: &Path| p == running;

    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &keep, far());
    assert!(plan.artifacts.is_empty(), "{:?}", plan.artifacts);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn planning_and_trimming_stop_at_the_deadline() {
    let root = scratch("trim-deadline");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    for (i, hash) in [
        "aaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbb",
        "cccccccccccccccc",
        "dddddddddddddddd",
    ]
    .iter()
    .enumerate()
    {
        artifact(&deps, &format!("app-{hash}"), (10 - i as u32) * DAY);
    }
    let cutoff = SystemTime::now() - 3 * DAY;
    assert!(trim::plan(&target, cutoff, &never, Instant::now())
        .artifacts
        .is_empty());

    let plan = trim::plan(&target, cutoff, &never, far());
    assert!(!plan.artifacts.is_empty());
    let before = names(&deps);
    let (removed, errors) = trim::trim(&target, &plan, Instant::now()).expect("trim");
    assert_eq!((removed, errors.len()), (0, 0));
    assert_eq!(names(&deps), before, "nothing goes past the deadline");
    let _ = fs::remove_dir_all(&root);
}

fn four_hashes(deps: &Path) {
    for (i, hash) in [
        "aaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbb",
        "cccccccccccccccc",
        "dddddddddddddddd",
    ]
    .iter()
    .enumerate()
    {
        artifact(deps, &format!("app-{hash}"), (10 - i as u32) * DAY);
    }
}

#[test]
fn a_symlinked_deps_or_build_directory_is_never_planned() {
    let root = scratch("trim-linked");
    let outside = root.join("outside/deps");
    fs::create_dir_all(&outside).expect("mkdir outside");
    four_hashes(&outside);
    let cutoff = SystemTime::now() - 3 * DAY;

    let target = cargo_target(&root.join("proj/target"));
    fs::remove_dir_all(target.join("debug/deps")).expect("rm deps");
    symlink(&outside, target.join("debug/deps")).expect("symlink deps");
    let plan = trim::plan(&target, cutoff, &never, far());
    assert!(plan.artifacts.is_empty(), "{:?}", plan.artifacts);

    let real = cargo_target(&root.join("real/target"));
    four_hashes(&real.join("debug/deps"));
    fs::create_dir_all(root.join("linked")).expect("mkdir linked");
    let linked = root.join("linked/target");
    symlink(&real, &linked).expect("symlink target");
    let plan = trim::plan(&linked, cutoff, &never, far());
    assert!(plan.artifacts.is_empty(), "{:?}", plan.artifacts);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_deps_swapped_for_a_symlink_after_the_plan_is_left_alone() {
    let root = scratch("trim-swapped");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    four_hashes(&deps);
    let plan = trim::plan(&target, SystemTime::now() - 3 * DAY, &never, far());
    assert!(!plan.artifacts.is_empty());

    let outside = root.join("outside");
    fs::rename(&deps, &outside).expect("move deps out");
    symlink(&outside, &deps).expect("symlink deps");
    let before = names(&outside);
    let (removed, errors) = trim::trim(&target, &plan, far()).expect("trim");
    assert_eq!(removed, 0);
    assert_eq!(errors.len(), plan.artifacts.len(), "{errors:?}");
    assert_eq!(names(&outside), before, "deleted through the link");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_artifact_that_is_a_symlink_to_a_directory_is_sized_as_a_link() {
    let root = scratch("trim-size-link");
    let target = cargo_target(&root.join("proj/target"));
    let deps = target.join("debug/deps");
    let big = root.join("big");
    fs::create_dir_all(&big).expect("mkdir big");
    fs::write(big.join("blob"), vec![1u8; 4 << 20]).expect("blob");
    // The link is the oldest hash; the two newer ones are dated ahead.
    symlink(&big, deps.join("app-aaaaaaaaaaaaaaaa.dSYM")).expect("symlink artifact");
    for (hash, ahead) in [("bbbbbbbbbbbbbbbb", 3600), ("cccccccccccccccc", 7200)] {
        let path = deps.join(format!("app-{hash}"));
        fs::write(&path, b"x").expect("write");
        File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(SystemTime::now() + Duration::from_secs(ahead)))
            .expect("date ahead");
    }
    let plan = trim::plan(&target, SystemTime::now() + DAY, &never, far());
    assert_eq!(plan.artifacts.len(), 1, "{:?}", plan.artifacts);
    assert!(
        plan.allocated < 1 << 20,
        "sized the link's target: {}",
        plan.allocated
    );
    let _ = fs::remove_dir_all(&root);
}
