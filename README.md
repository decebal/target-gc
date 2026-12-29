<div align="center">

# target-gc

**Garbage collection for Cargo `target/` directories.**<br>
Frees disk space when it runs low, and never touches a build directory that a build, a running program or a service is using.

[![crates.io](https://img.shields.io/crates/v/target-gc?logo=rust&logoColor=white&color=e43716)](https://crates.io/crates/target-gc)
[![downloads](https://img.shields.io/crates/d/target-gc?logo=rust&logoColor=white&color=dea584)](https://crates.io/crates/target-gc)
[![docs.rs](https://img.shields.io/docsrs/target-gc?logo=docsdotrs&label=docs.rs)](https://docs.rs/target-gc)
[![CI](https://img.shields.io/github/actions/workflow/status/decebal/target-gc/ci.yml?branch=main&logo=githubactions&logoColor=white&label=CI)](https://github.com/decebal/target-gc/actions/workflows/ci.yml)
[![license](https://img.shields.io/crates/l/target-gc?color=blue)](LICENSE)
[![MSRV](https://img.shields.io/crates/msrv/target-gc?logo=rust&label=MSRV)](Cargo.toml)

[![macOS](https://img.shields.io/badge/macOS-launchd-000000?logo=apple&logoColor=white)](#install)
[![Linux](https://img.shields.io/badge/Linux-systemd-FCC624?logo=linux&logoColor=black)](#install)
[![Claude Code](https://img.shields.io/badge/Claude_Code-plugin_%2B_skill-D97757?logo=claude&logoColor=white)](#install)
[![binstall](https://img.shields.io/badge/cargo--binstall-supported-2ea44f?logo=rust&logoColor=white)](https://github.com/cargo-bins/cargo-binstall)

[![Built with Rust, for macOS and Linux, tested on GitHub Actions](https://skillicons.dev/icons?i=rust,apple,linux,githubactions)](https://skillicons.dev)

[crates.io](https://crates.io/crates/target-gc) · [docs.rs](https://docs.rs/target-gc) · [Install](#install) · [What it does](#what-it-does) · [Why not an existing tool](#why-not-an-existing-tool) · [Limits](#limits)

</div>

---

A machine that builds Rust for several projects and agent worktrees fills its
disk with `target/` directories nobody is using. Measured on one laptop: 38 of
them, 152 GB by `du`, 9.3 GiB free. Clearing them by hand is where the damage
happens: a dev server writing into `target/`, a launchd service running its
binary out of `target/release`.

target-gc checks each of those before it deletes anything. It also ships a
Claude Code skill and plugin, so an agent frees space the same safe way instead
of running `rm -rf target/`.

| | |
|---|---|
| **Finds build dirs by** | Cargo's own `CACHEDIR.TAG`, or its `.rustc_info.json` beside a locked profile directory; never by the name `target` |
| **Keeps a build dir when** | a build holds its lock, a program runs from it, a dev server or watcher works in its project, or a service file names its binary |
| **Deletes** | after a rename aside, holding every Cargo lock, so a build that starts meanwhile builds cold instead of into a half-deleted directory |
| **Reports** | free space measured with `df` before and after every eviction, in `last-run.json` |

## Install

```sh
cargo install target-gc          # or: cargo binstall target-gc
target-gc scan                   # every Cargo build directory, and why each is held
target-gc run --dry-run          # what a run would remove today
target-gc install                # run hourly (launchd on macOS, systemd user timer on Linux)
```

For Claude Code, add the plugin. It brings the skill and a session-start line
that speaks only when the disk is under the floor, the last run failed, or runs
stopped:

```
/plugin marketplace add decebal/target-gc
/plugin install target-gc@target-gc
```

Without the plugin, `target-gc skill install` writes the same skill to
`~/.claude/skills/target-gc/`, and the session hook is one entry in
`~/.claude/settings.json`:

```json
{ "hooks": { "SessionStart": [
  { "hooks": [{ "type": "command", "command": "target-gc hook", "timeout": 10 }] }
] } }
```

## What it does

| | |
|---|---|
| **Finds** | Every directory holding the `CACHEDIR.TAG` Cargo writes, or, where Cargo found the directory already made and wrote no tag, its `.rustc_info.json` beside a profile directory with Cargo's locks, under the configured roots (walked in the order listed) (default: home, `/tmp` and `$TMPDIR`, where agent worktrees often live). A directory merely *named* `target` is somebody's source, and is never touched |
| **Holds** | A directory whose Cargo profile lock is held (`<target>/[<triple>/]<profile>/.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`), whose project is the cwd of a known build writer (`cargo`, `cargo-watch`, `cargo-leptos`, `cargo-nextest`, `cargo-llvm-cov`, `bacon`, `dx`, `trunk`, `watchexec`, `rust-analyzer`, plus `writers` from the config), whose files include a running executable, or whose path a launchd plist, systemd unit or listed config file names |
| **Evicts** | Directories idle past `max_idle_days` (30); and when free space is under `keep_free` (10%), the least recently built until it reaches `target_free` (20%). Without pressure, nothing built in the last `min_idle_days` (2); under pressure, nothing built in the last `pressure_min_idle_hours` (1) in a project no process sits in, because a full disk fails every build and an evicted directory nobody is near costs one rebuild. Free space is measured per volume: a directory is evicted for pressure only on the volume that is short |
| **Trims** | In a directory built recently, or kept because a service names a binary in it: `deps/` artifacts superseded by two newer hashes of the same crate and untouched for `trim_after_days` (3). Cargo never deletes an old hash; one cloned build directory carried sixteen 230 MB copies of the same test binary. Every Cargo lock is held while it deletes, and a removed artifact costs at most a rebuild of that crate |
| **Removes `node_modules`** | In a project whose git checkout has not changed for `node_modules_idle_days` (60), with no process in the checkout, none running from the `node_modules`, and no service or scanned config (`~/.claude.json`, Claude Desktop, Cursor) naming the project. One install brings it back. A `node_modules` under a dot-directory (editor extensions, version managers, package caches) is never touched, and removing one leaves the project's mtime where it was so its monorepo siblings stay idle |
| **Proposes** | A directory of `bloat_min_size` (5G) or more that nothing holds and no process has its cwd in, whatever its age. It is never removed unasked: the session hook names it, and `target-gc evict <path>` or `target-gc review` removes it once a person approves, after re-checking every hold and occupancy |
| **Removes safely** | Re-checks, takes every profile lock, renames the directory aside, releases the locks, deletes. A Cargo that starts meanwhile waits, then builds cold, never into a half-deleted directory. An interrupted delete is finished by the next run |
| **Compacts images** | A build directory on an APFS sparse bundle frees space inside the image and nothing on the drive that holds it. For each bundle in `compact_images`, once the drive would get `compact_min_size` (10G) back, the run first detaches it, runs `hdiutil compact` and attaches it again at the same mount point. A process with a file open on the image defers it to the next run, unless every holder is in `compact_force_holders` (rust-analyzer's proc-macro server). If such holders make the detach refuse, they get SIGTERM and the detach is tried again; it is never forced. What the last compaction could not reclaim (free space scattered in part-used bands) is remembered, so an image is not detached hourly for nothing. One image went from 224 GiB on the drive to its 22 GiB of data. Off until bundles are listed: an image mounted inside a root may be another tool's |
| **Measures** | Free space with `df` before and after every eviction. Copy-on-write clones share blocks, so allocated size overstates what a delete frees |
| **Reports** | `~/.local/state/target-gc/last-run.json`: every eviction, refusal and held directory |

Settings live in `~/.config/target-gc/config.toml`; [`config.example.toml`](config.example.toml)
is the defaults, and `target-gc install` writes it if missing.

## Why not an existing tool

Checked against source on 2026-09-28:

| Tool | Finding |
|---|---|
| [cargo-sweep](https://github.com/holmgr/cargo-sweep) | Prunes inside one build directory by age or toolchain, so it deletes a crate's only build once it is old enough. No liveness check; its README says it lacks a maintainer |
| [cargo-clean-all](https://github.com/dnlmlr/cargo-clean-all) | Whole-directory deletion by last compile. Activity is the directory's mtime; no lock or process check |
| [kondo](https://github.com/tbillington/kondo), cargo-wipe, cargo-cleaner | Cross-ecosystem artifact cleaners. No liveness check, no disk budget |
| [cargo-broom](https://github.com/casoon/broom), [rldyour-cleaner](https://github.com/NDDev-OpenNetwork/rldyour-cleaner) | Lock `<target>/.cargo-lock`, which Cargo never creates (the lock is per profile), so the "build running" check can never fire |
| [worktree-gc](https://github.com/wycats/worktree-gc) | The most complete, and the source of much of this design: per-profile locks, process ownership, hysteresis, rename before delete. But it matches build directories by name (on a real machine it planned to delete a JavaScript package's own `target/` inside `node_modules`), its pressure mode is not in the published crate, and it only sees git repositories |
| Cargo | Automatic GC covers `~/.cargo` only. Build-directory GC is accepted upstream (rust-lang/cargo#13136) with no schedule |

## Limits

- **A dry run from your terminal can see less than the scheduled job.** macOS
  privacy protection decides per process whether `~/Documents`, `~/Desktop` and
  `~/Downloads` are readable. Read `last-run.json` after the first scheduled
  run, and add those folders to `skip` if they should never be touched.
- **A deletion inside a build directory restarts its idle clock.** Activity is
  read from directory mtimes; `cargo sweep` on a directory makes it look freshly
  built.
- **Only a known build writer's cwd holds a build directory.** A shell, an agent
  session or a service sitting in the project root does not: on 2026-10-07 two
  such sessions and one service held 225 GiB for four to six days without
  building. Such a process still keeps its directory for `min_idle_days`,
  even under pressure, so a dev server missing from the built-in list is
  covered while it builds, and belongs in `writers` if it recreates `target/`
  straight after a delete.
- **The scheduled job cannot size a bundle on an external drive.** macOS
  privacy protection refuses a launchd job a read of a removable volume while
  `df` and every `hdiutil` step still work, so the job counts how far the
  image's volume fell below its peak since the last compaction instead. That
  misses space written and freed between two runs; `target-gc compact` from a
  terminal sizes the bundle itself.
- **A holder in `compact_force_holders` is stopped.** When it makes the
  detach refuse, it gets SIGTERM (its pid's command checked again first) and
  a few seconds to exit, then lsof runs again and the plain detach is tried
  once more. One that keeps writing into the image loses those writes. When
  the image is still held after the stop (a restarted holder, or one lsof
  cannot see), the compaction backs off until another `compact_min_size` is
  freed, so the holders are not stopped every run. The detach is never
  forced: a holder lsof cannot see (lsof run as the user does not see
  root's files, such as Spotlight's) would lose its volume. Any other
  holder, including a shell sitting in the image, a refusal with no holder
  lsof can see, or one that outlasts the stop, defers the compaction.
- **A run ends inside `deadline_secs`** (default 240, at most 270). Every
  helper (`df`, `lsof`, `du`, `hdiutil`) is cut to what is left of it, and
  every delete (eviction, trash, trim, `node_modules`, rustc scratch) checks
  it before each entry; what a stopped delete leaves sits in a
  `.target-gc-trash*` directory the next run finishes. Deletes stop 10 s
  early so the `df` after them still measures what came back. A delete
  removes a symlink as a link and stops at another filesystem's mount point
  rather than deleting into it. Compaction runs first
  and starts only with 225 s left, the worst case of a whole cycle; with the
  run's start-up checks that needs a `deadline_secs` of at least 240, and
  below 240 it never compacts and says so ("raise deadline_secs"). When
  compaction leaves the scan less than 70 s, the scan waits for the next run.
- **Reinstalling the binary stops the macOS job until `target-gc install`
  runs again.** Background Task Management pins the job to the executable's
  code hash; after `cargo install` replaces it, launchd refuses to start it
  and `launchctl print gui/$(id -u)/dev.target-gc` shows
  `last exit code = 78: EX_CONFIG` with nothing in `scheduled.log`.
- **macOS and Linux only.** Image compaction is macOS only.

## License

MIT
