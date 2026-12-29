//! Compacting a sparse bundle after space inside it was freed: detach,
//! compact, attach again at the same mount point; deferred while a process
//! holds the image, except by holders the config allows to be stopped.

mod common;

use std::fs;
use std::path::PathBuf;

use common::scratch;
use target_gc::compact::{
    decide, decide_refused, hdiutil_error, parse_holders, parse_info, reclaimable, reclaimed_line,
    Detach, Holder,
};
use target_gc::config::Settings;
use target_gc::toml_subset::Config;

const INFO: &str = "framework       : 703.0.0.0.1
driver          : 10.0.0.0
================================================
image-path      : /Volumes/Example Drive/build.sparsebundle
image-alias     : /Volumes/Example Drive/build.sparsebundle
image-type      : sparse bundle disk image
/dev/disk9\tGUID_partition_scheme\t
/dev/disk9s1\tC12A7328-F81F-11D2-BA4B-00A0C93EC93B\t
/dev/disk10\tEF57347C-0000-11AA-AA11-00306543ECAC\t
/dev/disk10s1\t41504653-0000-11AA-AA11-00306543ECAC\t/Volumes/build cache
================================================
image-path      : /Users/example/Downloads/App.dmg
image-type      : read-only disk image
/dev/disk7\tGUID_partition_scheme\t
";

#[test]
fn hdiutil_info_names_each_image_its_whole_disk_and_its_mount() {
    let list = parse_info(INFO);
    assert_eq!(list.len(), 2);
    assert_eq!(
        list[0].image,
        PathBuf::from("/Volumes/Example Drive/build.sparsebundle")
    );
    assert_eq!(list[0].device, "/dev/disk9");
    assert_eq!(list[0].mount, Some(PathBuf::from("/Volumes/build cache")));
    assert_eq!(list[1].device, "/dev/disk7");
    assert_eq!(list[1].mount, None);
}

fn holder(pid: u32, command: &str) -> Holder {
    Holder {
        pid,
        command: command.into(),
    }
}

#[test]
fn lsof_fields_become_one_holder_per_process() {
    let out = "p12\ncrust-analyzer-proc-macro-srv\np40\nccargo\n";
    assert_eq!(
        parse_holders(out),
        [
            holder(12, "rust-analyzer-proc-macro-srv"),
            holder(40, "cargo")
        ]
    );
    assert!(parse_holders("").is_empty());
}

#[test]
fn only_holders_the_config_names_are_detached_by_force() {
    let force = vec!["rust-analyzer-proc-macro-srv".to_string()];
    assert_eq!(decide(&[], &force), Ok(Detach::Plain));

    let ra = holder(12, "rust-analyzer-proc-macro-srv");
    assert_eq!(
        decide(std::slice::from_ref(&ra), &force),
        Ok(Detach::Stop(vec![ra.clone()]))
    );
    // Linux cuts comm at 15 bytes.
    let cut = holder(13, "rust-analyzer-p");
    assert!(matches!(decide(&[cut], &force), Ok(Detach::Stop(_))));

    let why = decide(&[ra, holder(40, "cargo")], &force).unwrap_err();
    assert!(why.contains("pid 40 (cargo)"), "{why}");
    assert!(!why.contains("pid 12"), "{why}");
    assert!(decide(&[holder(41, "rust")], &force).is_err());
}

#[test]
fn a_refused_detach_with_no_holder_in_sight_is_never_forced() {
    let force = vec!["rust-analyzer-proc-macro-srv".to_string()];
    // The refusal proves a holder lsof cannot see, such as root's mds_stores.
    let why = decide_refused(&[], &force).unwrap_err();
    assert!(why.contains("sees no holder"), "{why}");

    let ra = holder(12, "rust-analyzer-proc-macro-srv");
    assert_eq!(
        decide_refused(std::slice::from_ref(&ra), &force),
        Ok(Detach::Stop(vec![ra.clone()]))
    );
    assert!(decide_refused(&[ra, holder(40, "cargo")], &force).is_err());
}

#[test]
fn hdiutil_failures_are_named_past_its_deprecation_warnings() {
    let err = "hdiutil: WARNING: 'hdiutil attach -mountpoint ...' is deprecated. Please use 'diskutil image attach --mountPoint ...' instead.\nhdiutil: attach failed - Resource temporarily unavailable\n";
    assert_eq!(
        hdiutil_error(err).as_deref(),
        Some("hdiutil: attach failed - Resource temporarily unavailable")
    );
    assert_eq!(hdiutil_error("hdiutil: WARNING: deprecated\n"), None);
}

#[test]
fn what_the_last_compaction_could_not_reclaim_is_not_counted_again() {
    let g = 1u64 << 30;
    assert_eq!(reclaimable(224 * g, 22 * g, 0), 202 * g);
    assert_eq!(reclaimable(30 * g, 22 * g, 6 * g), 2 * g);
    assert_eq!(reclaimable(20 * g, 22 * g, 0), 0);
}

#[test]
fn the_reclaimed_line_is_read_from_hdiutil_output() {
    let out = "Starting to compact…\nReclaiming free space…\nFinishing compaction…\nReclaimed 3.0 GB out of 5.8 GB possible.\n";
    assert_eq!(
        reclaimed_line(out).as_deref(),
        Some("Reclaimed 3.0 GB out of 5.8 GB possible.")
    );
    assert_eq!(reclaimed_line("nothing"), None);
}

fn settings(text: &str) -> Result<Settings, String> {
    let home = scratch("compact-config");
    let file = home.join("config.toml");
    fs::write(&file, format!("[target-gc]\n{text}\n")).expect("write config");
    let config = Config::read(&file).expect("read").expect("present");
    Settings::from_config(&config, &home)
}

#[test]
fn compaction_is_off_until_images_are_named() {
    let s = settings("").expect("defaults");
    assert!(s.compact_images.is_empty());
    assert_eq!(s.compact_force_holders, ["rust-analyzer-proc-macro-srv"]);

    let named = settings(
        "compact_images = [\"/Volumes/Example Drive/build.sparsebundle\"]\ncompact_min_size = \"2G\"",
    );
    if cfg!(target_os = "macos") {
        let s = named.expect("parse");
        assert_eq!(
            s.compact_images,
            [PathBuf::from("/Volumes/Example Drive/build.sparsebundle")]
        );
        assert_eq!(s.compact_min, 2 << 30);
    } else {
        let err = named.unwrap_err();
        assert!(err.contains("macOS"), "{err}");
    }

    for bad in [
        "\"/Volumes/Example Drive/build.dmg\"",
        "\"build.sparsebundle\"",
    ] {
        let err = settings(&format!("compact_images = [{bad}]")).unwrap_err();
        assert!(err.contains("compact_images"), "{err}");
    }
    assert!(settings("compact_min_size = \"lots\"").is_err());
}

/// Real disk images: `hdiutil`, `taskpolicy` and sparse bundles are macOS
/// only.
#[cfg(target_os = "macos")]
mod images {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use crate::common::scratch;
    use target_gc::compact::{self, Outcome};

    /// A real sparse bundle in a scratch directory, attached at its own mount
    /// point and detached when dropped.
    struct Image {
        root: PathBuf,
        bundle: PathBuf,
        mount: PathBuf,
        // One image at a time, as the tool works: `hdiutil info` can fail while
        // diskimages-helper compacts another image.
        _one_at_a_time: MutexGuard<'static, ()>,
    }

    static IMAGES: Mutex<()> = Mutex::new(());

    impl Image {
        fn new(name: &str) -> Image {
            let guard = IMAGES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let root = scratch(name);
            let bundle = root.join("t.sparsebundle");
            let mount = root.join("mnt");
            fs::create_dir_all(&mount).expect("mkdir mount");
            hdiutil(
                &[
                    "create",
                    "-quiet",
                    "-size",
                    "512m",
                    "-type",
                    "SPARSEBUNDLE",
                    "-fs",
                    "APFS",
                    "-volname",
                    "tgc-test",
                ],
                &bundle,
            );
            let ok = Command::new("/usr/bin/hdiutil")
                .args(["attach", "-quiet", "-nobrowse", "-mountpoint"])
                .arg(&mount)
                .arg(&bundle)
                .status()
                .expect("attach");
            assert!(ok.success());
            Image {
                root,
                bundle,
                mount,
                _one_at_a_time: guard,
            }
        }

        /// Write `mib` MiB, keep one small file, delete the rest.
        fn churn(&self, mib: usize) {
            fs::write(self.mount.join("keep"), b"kept").expect("keep");
            let blob = self.mount.join("blob");
            fs::write(&blob, vec![7u8; mib << 20]).expect("blob");
            let _ = Command::new("/bin/sync").status();
            fs::remove_file(blob).expect("rm blob");
            let _ = Command::new("/bin/sync").status();
        }

        fn mounted_here(&self) -> bool {
            compact::attached().is_some_and(|list| {
                list.iter().any(|a| {
                    a.image == self.bundle && a.mount.as_deref() == Some(self.mount.as_path())
                })
            })
        }

        fn options<'a>(
            &'a self,
            images: &'a [PathBuf],
            force: &'a [String],
        ) -> compact::Options<'a> {
            compact::Options {
                images,
                min: 1 << 20,
                force_holders: force,
                state_dir: &self.root,
                deadline: Instant::now() + Duration::from_secs(260),
                deadline_secs: Duration::from_secs(260),
                dry_run: false,
                runner: &compact::System,
            }
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.mount)
                .status();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn hdiutil(args: &[&str], path: &Path) {
        let ok = Command::new("/usr/bin/hdiutil")
            .args(args)
            .arg(path)
            .status()
            .expect("hdiutil");
        assert!(ok.success(), "hdiutil {args:?}");
    }

    fn allocated(path: &Path) -> u64 {
        target_gc::discover::allocated_bytes_until(path, None).expect("size")
    }

    /// A process sitting in the image, the way a shell or a build would.
    fn sitter(dir: &Path) -> Child {
        Command::new("/bin/sleep")
            .arg("60")
            .current_dir(dir)
            .spawn()
            .expect("spawn sleep")
    }

    #[test]
    fn a_freed_image_is_compacted_and_attached_again_where_it_was() {
        let img = Image::new("compact-real");
        img.churn(200);
        let before = allocated(&img.bundle);
        let images = [img.bundle.clone()];
        let force: Vec<String> = Vec::new();

        let out = compact::run(&img.options(&images, &force));
        assert!(
            matches!(&out[0].1, Outcome::Compacted { stopped, .. } if stopped.is_empty()),
            "{out:?}"
        );
        assert!(img.mounted_here());
        assert_eq!(fs::read(img.mount.join("keep")).expect("kept"), b"kept");
        let after = allocated(&img.bundle);
        assert!(after + (150 << 20) < before, "{before} -> {after}");

        // The residue is recorded, so the same image is not due again.
        let again = compact::run(&img.options(&images, &force));
        assert!(matches!(again[0].1, Outcome::NotDue { .. }), "{again:?}");
    }

    #[test]
    fn a_process_on_the_image_defers_it_unless_the_config_allows_stopping_it() {
        let img = Image::new("compact-held");
        img.churn(64);
        let images = [img.bundle.clone()];
        let mut child = sitter(&img.mount);

        let none: Vec<String> = Vec::new();
        let out = compact::run(&img.options(&images, &none));
        let Outcome::Deferred(why) = &out[0].1 else {
            panic!("{out:?}");
        };
        assert!(
            why.contains(&format!("pid {} (sleep)", child.id())),
            "{why}"
        );
        assert!(img.mounted_here());

        let sleep = vec!["sleep".to_string()];
        let out = compact::run(&img.options(&images, &sleep));
        assert!(
            matches!(&out[0].1, Outcome::Compacted { stopped, .. } if stopped.iter().any(|h| h.pid == child.id())),
            "{out:?}"
        );
        assert!(img.mounted_here());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_dry_run_reports_without_detaching() {
        let img = Image::new("compact-dry");
        img.churn(64);
        let images = [img.bundle.clone()];
        let force: Vec<String> = Vec::new();
        let before = allocated(&img.bundle);
        let mut opts = img.options(&images, &force);
        opts.dry_run = true;
        let out = compact::run(&opts);
        assert!(matches!(out[0].1, Outcome::Due { .. }), "{out:?}");
        assert_eq!(allocated(&img.bundle), before);
        assert!(img.mounted_here());
    }

    #[test]
    fn an_image_that_is_not_attached_is_deferred() {
        let root = scratch("compact-absent");
        let images = [root.join("gone.sparsebundle")];
        let force: Vec<String> = Vec::new();
        let out = compact::run(&compact::Options {
            images: &images,
            min: 1,
            force_holders: &force,
            state_dir: &root,
            deadline: Instant::now() + Duration::from_secs(30),
            deadline_secs: Duration::from_secs(30),
            dry_run: false,
            runner: &compact::System,
        });
        assert_eq!(out[0].1, Outcome::Deferred("not attached".into()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_image_a_killed_run_left_detached_is_attached_again_by_the_next() {
        let img = Image::new("compact-left");
        fs::write(img.mount.join("keep"), b"kept").expect("keep");
        let mut state = compact::State::default();
        state.detached.insert(img.bundle.clone(), img.mount.clone());
        state.save(&img.root).expect("save state");
        hdiutil(&["detach", "-quiet"], &img.mount);
        assert!(!img.mounted_here());

        let images = [img.bundle.clone()];
        let force: Vec<String> = Vec::new();
        let mut opts = img.options(&images, &force);
        opts.min = u64::MAX;
        let out = compact::run(&opts);
        assert!(
            matches!(&out[0].1, Outcome::Reattached { mount, hidden } if *mount == img.mount && hidden.is_empty()),
            "{out:?}"
        );
        assert!(img.mounted_here());
        assert_eq!(fs::read(img.mount.join("keep")).expect("kept"), b"kept");
        assert!(compact::State::load(&img.root).detached.is_empty());
    }

    #[test]
    fn a_bundle_is_measured_on_its_drive_and_never_past_the_deadline() {
        let root = scratch("compact-footprint");
        let bundle = root.join("b.sparsebundle");
        fs::create_dir_all(bundle.join("bands")).expect("mkdir");
        fs::write(bundle.join("bands/0"), vec![1u8; 3 << 20]).expect("band");
        let later = Instant::now() + Duration::from_secs(30);
        let size = compact::footprint(&compact::System, &bundle, later).expect("sized");
        assert!((3 << 20..4 << 20).contains(&size), "{size}");
        assert_eq!(
            compact::footprint(&compact::System, &bundle, Instant::now()),
            None
        );
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn without_a_read_of_the_bundle_the_drop_below_the_peak_is_what_is_due() {
    use target_gc::compact::estimate;
    let g = 1u64 << 30;
    // Bundle readable: its size past what the image uses and the residue.
    assert_eq!(estimate(Some(60 * g), 22 * g, 4 * g, 0), 34 * g);
    // Refused by privacy protection: how far the volume fell below its peak.
    assert_eq!(estimate(None, 22 * g, 4 * g, 52 * g), 30 * g);
    assert_eq!(estimate(None, 22 * g, 0, 22 * g), 0);
}
