//! Cleanup. Finds build directories, decides what no longer earns its space,
//! and removes it, cheapest-to-rebuild first:
//!
//! 1. stale codegen-unit objects (never used again);
//! 2. old-layout files of directories now built with the new layout;
//! 3. incremental caches and new-layout units no build has used lately;
//! 4. whole directories whose workspaces were all deleted, or that no build
//!    has used lately;
//! 5. when a disk runs low, whole directories, those whose bytes cost least
//!    to rebuild first.
//!
//! Each profile is listed once, when its build directory is inspected
//! ([`ProfileScan`]). When applying, each profile directory is cleaned while
//! holding cargo's own locks, and whatever the listing shows unused is dated
//! again under them before it goes, so a running build is never touched and
//! the decision can't go stale between looking and deleting. Nothing a
//! running program was started from is removed ([`guard`]). Build
//! directories are worked on in parallel, each by one thread.

pub mod document;
mod guard;
pub mod trash;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

pub use document::Document;
pub use guard::{Running, UnitExe};

use crate::config::{self, Paths, Policy};
use crate::fsutil::{self, Lock, human};
use crate::ledger::{self, Linked, Registry, RootInfo};
use crate::scan::{self, Dated, Profile};

/// A file a pinned build directory carries: only stale objects are removed
/// from it.
pub const PIN_FILE: &str = ".cargo-steward-keep";

/// How deep under a scan root build directories are searched for.
const SCAN_DEPTH: usize = 6;

/// Automatic cleanups truncate their log past this size.
const MAX_LOG: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    StaleObjects,
    OldSessions,
    LegacyLayout,
    IdleIncremental,
    IdleUnit,
    Orphaned,
    Idle,
    LowSpace,
    Requested,
    /// The TMPDIR the `cargo` proxy routed for a build directory removed
    /// whole.
    RoutedTmp,
    /// A TMPDIR the `cargo` proxy routed for a build directory that is gone.
    LeftoverTmp,
    InterruptedTrash,
}

impl Kind {
    pub fn describe(self) -> &'static str {
        match self {
            Kind::StaleObjects => "stale object files",
            Kind::OldSessions => "superseded incremental sessions",
            Kind::LegacyLayout => "old-layout build files",
            Kind::IdleIncremental => "idle incremental caches",
            Kind::IdleUnit => "idle build units",
            Kind::Orphaned => "build dirs of deleted workspaces",
            Kind::Idle => "idle build dirs",
            Kind::LowSpace => "build dirs removed for free space",
            Kind::Requested => "build dirs removed on request",
            Kind::RoutedTmp => "temporary dirs the proxy routed for them",
            Kind::LeftoverTmp => "temporary dirs of build dirs already gone",
            Kind::InterruptedTrash => "interrupted steward deletions",
        }
    }

    /// A stable name for `--json`.
    pub fn id(self) -> &'static str {
        match self {
            Kind::StaleObjects => "stale_objects",
            Kind::OldSessions => "old_sessions",
            Kind::LegacyLayout => "legacy_layout",
            Kind::IdleIncremental => "idle_incremental",
            Kind::IdleUnit => "idle_unit",
            Kind::Orphaned => "orphaned",
            Kind::Idle => "idle",
            Kind::LowSpace => "low_space",
            Kind::Requested => "requested",
            Kind::RoutedTmp => "routed_tmp",
            Kind::LeftoverTmp => "leftover_tmp",
            Kind::InterruptedTrash => "interrupted_trash",
        }
    }
}

/// Something removed, or that would be.
#[derive(Debug, Clone)]
pub struct Action {
    pub kind: Kind,
    /// What was removed: a directory, or for stale objects the directory
    /// holding them.
    pub path: PathBuf,
    pub files: usize,
    pub bytes: u64,
    pub note: String,
}

/// Something cleanup would have removed but left in place, and why.
#[derive(Debug, Clone)]
pub struct Skipped {
    pub kind: Kind,
    pub path: PathBuf,
    pub reason: String,
}

/// What a cleanup removed (or would), and what it kept back.
#[derive(Debug, Default)]
pub struct Cleanup {
    pub actions: Vec<Action>,
    pub skipped: Vec<Skipped>,
}

impl Cleanup {
    fn absorb(&mut self, other: Cleanup) {
        self.actions.extend(other.actions);
        self.skipped.extend(other.skipped);
    }
}

/// A build directory and what is known about its use.
#[derive(Debug, Clone)]
pub struct BuildDir {
    pub root: PathBuf,
    pub profiles: Vec<Profile>,
    pub last_used: SystemTime,
    pub workspaces: BTreeSet<PathBuf>,
    pub pinned: bool,
    pub device: Option<u64>,
    /// Compile time the wrapper has recorded here, in milliseconds: a rough
    /// measure of what rebuilding it costs. 0 when none is recorded.
    pub compile_ms: u64,
    /// The linked git worktree each of `workspaces` was in, for those in one.
    pub linked: BTreeMap<PathBuf, Linked>,
    /// What inspecting each of `profiles` found, in the same order: cleanup
    /// works from these rather than listing every profile again.
    pub scans: Vec<ProfileScan>,
}

/// One listing of a profile's units and incremental caches, with when builds
/// last used each. Cleanup decides from it, and checks again, under cargo's
/// locks, only what it is about to remove.
#[derive(Debug, Clone, Default)]
pub struct ProfileScan {
    /// When an old-layout build last used the profile.
    pub legacy_last_used: Option<SystemTime>,
    /// Old-layout unit fingerprint directories (`.fingerprint/<pkg>-<hash>/`).
    pub legacy_units: Vec<Dated>,
    /// New-layout units ([`scan::v2_units`]).
    pub units: Vec<Dated>,
    /// Incremental caches ([`scan::incremental_dirs`]).
    pub incremental: Vec<Dated>,
}

impl ProfileScan {
    pub fn read(profile: &Profile) -> ProfileScan {
        let (legacy_last_used, legacy_units) = if profile.legacy {
            scan::legacy_scan(&profile.path)
        } else {
            (None, Vec::new())
        };
        ProfileScan {
            legacy_last_used,
            legacy_units,
            units: if profile.v2 {
                scan::v2_units(&profile.path)
            } else {
                Vec::new()
            },
            incremental: scan::incremental_dirs(&profile.path),
        }
    }

    /// The latest use of anything in it.
    fn last_used(&self) -> Option<SystemTime> {
        self.legacy_last_used
            .into_iter()
            .chain(self.units.iter().map(|u| u.last_used))
            .chain(self.incremental.iter().map(|d| d.last_used))
            .max()
    }
}

impl BuildDir {
    fn inspect(root: &Path, info: Option<&RootInfo>) -> BuildDir {
        Self::inspect_with(root, info, true)
    }

    fn inspect_with(root: &Path, info: Option<&RootInfo>, detailed: bool) -> BuildDir {
        let profiles = scan::profiles(root);
        let scans: Vec<ProfileScan> = if detailed {
            profiles.iter().map(ProfileScan::read).collect()
        } else {
            Vec::new()
        };
        let mut last_used = info.map_or(UNIX_EPOCH, |i| {
            UNIX_EPOCH + Duration::from_secs(i.last_used)
        });
        for t in scans.iter().filter_map(ProfileScan::last_used) {
            last_used = last_used.max(t);
        }
        // A CI job's start reset fingerprint access times here and saved them.
        if let Some(t) = crate::ci::saved_last_use(root).into_values().max() {
            last_used = last_used.max(t);
        }
        if last_used == UNIX_EPOCH {
            // Never built anything we can date: go by the directory itself.
            last_used = fs::metadata(root)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
        }
        BuildDir {
            root: root.to_path_buf(),
            profiles,
            last_used,
            workspaces: info.map(|i| i.workspaces.clone()).unwrap_or_default(),
            pinned: root.join(PIN_FILE).exists(),
            device: fsutil::device(root),
            compile_ms: info.map_or(0, |i| i.compile_ms),
            linked: info.map(|i| i.linked.clone()).unwrap_or_default(),
            scans,
        }
    }

    /// Each profile with what inspecting it found, listing any it has no
    /// scan for.
    fn scanned(&self) -> Vec<(&Profile, Cow<'_, ProfileScan>)> {
        self.profiles
            .iter()
            .enumerate()
            .map(|(i, profile)| {
                let scan = match self.scans.get(i) {
                    Some(scan) => Cow::Borrowed(scan),
                    None => Cow::Owned(ProfileScan::read(profile)),
                };
                (profile, scan)
            })
            .collect()
    }

    /// Every workspace that built here is gone. Directories never seen by the
    /// wrapper have no recorded workspaces and are never orphans.
    pub fn orphaned(&self) -> bool {
        !self.workspaces.is_empty() && self.workspaces.iter().all(|w| !w.exists())
    }

    /// Orphaned, and git confirms it: every workspace was in a linked
    /// worktree that git no longer has ([`crate::proxy::worktree_dropped`]).
    /// Nothing will build here again, so there's no grace to wait out.
    pub fn dropped_by_git(&self) -> bool {
        self.orphaned()
            && self.workspaces.iter().all(|w| {
                self.linked
                    .get(w)
                    .is_some_and(|l| crate::proxy::worktree_dropped(&l.admin, &l.worktree))
            })
    }

    fn idle_for(&self, now: SystemTime) -> Duration {
        now.duration_since(self.last_used).unwrap_or_default()
    }
}

/// Where to search for build directories: the `scan-roots`, and the
/// directories the `cargo` proxy routes target directories under.
pub fn scan_roots(config: &config::Config) -> Vec<PathBuf> {
    let mut roots = config.scan_roots.clone();
    roots.extend(crate::proxy::target_roots(config));
    roots
}

/// Every known build directory: those the wrapper recorded and those found
/// under the scan roots. Registry entries are re-resolved to the build
/// directory's root (merging any recorded against a subdirectory), and
/// dropped once the directory is gone.
///
/// With `write` off nothing in the steward home changes (the ledger is read
/// but not compacted), so reports work where it's read-only.
pub fn inventory(
    paths: &Paths,
    scan_roots: &[PathBuf],
    write: bool,
) -> Result<(Registry, Vec<BuildDir>)> {
    let (registry, dirs, _) = inventory_discovered(paths, scan_roots, false, write)?;
    Ok((registry, dirs))
}

/// Every known build directory and every interrupted deletion under the scan
/// and routed temporary roots, in a single parallel tree walk.
pub fn inventory_with_trash(
    paths: &Paths,
    config: &config::Config,
    write: bool,
) -> Result<(Registry, Vec<BuildDir>, Vec<PathBuf>)> {
    let scan = scan_roots(config);
    let (registry, dirs, mut trash) = inventory_discovered(paths, &scan, true, write)?;
    let extra_tmp: Vec<PathBuf> = crate::proxy::tmp_roots(config)
        .into_iter()
        .filter(|root| !scan.contains(root))
        .collect();
    if !extra_tmp.is_empty() {
        trash.extend(scan::discover_trash(&extra_tmp, SCAN_DEPTH));
    }
    trash.extend(trash::near_builds(&dirs));
    Ok((registry, dirs, scan::outermost(trash)))
}

fn inventory_discovered(
    paths: &Paths,
    scan_roots: &[PathBuf],
    include_trash: bool,
    write: bool,
) -> Result<(Registry, Vec<BuildDir>, Vec<PathBuf>)> {
    let compacted = if write {
        ledger::compact(paths)?
    } else {
        ledger::peek(paths)
    };
    let registry = resolve_registry(&compacted, MOUNT_CONTAINERS);
    if write && registry != compacted {
        ledger::save(paths, &registry)?;
    }
    let mut roots: Vec<PathBuf> = registry
        .roots
        .keys()
        .filter(|root| root.exists())
        .cloned()
        .collect();
    let trash = if include_trash {
        let found = scan::discover_all(scan_roots, SCAN_DEPTH);
        roots.extend(found.builds);
        found.trash
    } else {
        roots.extend(scan::discover(scan_roots, SCAN_DEPTH));
        Vec::new()
    };
    // Directory entries can spell a path differently from Cargo (notably
    // on case-insensitive APFS). Match the registry before inspecting,
    // sizing or scheduling cleanup of the same directory twice.
    let roots = scan::outermost(roots.into_iter().map(resolved_root).collect());
    let dirs = fsutil::parallel_map(&roots, |root| {
        BuildDir::inspect(root, registry.roots.get(root))
    });
    Ok((registry, dirs, trash))
}

/// Cheap, read-only status of build directories the wrapper has recorded.
/// Full discovery and precise artifact-use scans remain in `inventory`.
pub fn recorded_inventory(paths: &Paths) -> Vec<BuildDir> {
    let registry = resolve_registry(&ledger::peek(paths), MOUNT_CONTAINERS);
    let roots = scan::outermost(
        registry
            .roots
            .keys()
            .filter(|p| p.exists())
            .cloned()
            .collect(),
    );
    fsutil::parallel_map(&roots, |root| {
        BuildDir::inspect_with(root, registry.roots.get(root), false)
    })
}

/// Where volumes are mounted: macOS's `/Volumes`, and Linux's `/media`,
/// `/media/<user>`, `/run/media/<user>` and `/mnt`.
const MOUNT_CONTAINERS: &[&str] = &["/Volumes", "/media", "/run/media", "/mnt"];

/// The registry with each entry re-resolved to its build directory's root.
/// Entries whose directory is gone are dropped, unless the volume it was on
/// isn't mounted (an external or scratch disk): its history (workspaces,
/// compile time) is kept for when it's back.
fn resolve_registry(compacted: &Registry, containers: &[&str]) -> Registry {
    resolve_registry_with(compacted, containers, config::cargo_home().as_deref())
}

fn resolved_root(root: PathBuf) -> PathBuf {
    root.canonicalize().unwrap_or(root)
}

fn resolve_registry_with(
    compacted: &Registry,
    containers: &[&str],
    cargo_home: Option<&Path>,
) -> Registry {
    let mut registry = Registry::default();
    for (root, info) in &compacted.roots {
        let mut cleaned = info.clone();
        cleaned
            .workspaces
            .retain(|w| !crate::wrapper::is_cargo_download_cache(w, cargo_home));
        cleaned.linked.retain(|w, _| cleaned.workspaces.contains(w));
        if let Some(found) = scan::find_root(root) {
            registry
                .roots
                .entry(resolved_root(found))
                .or_default()
                .absorb(&cleaned);
        } else if on_missing_volume(root, containers) {
            registry
                .roots
                .entry(root.clone())
                .or_default()
                .absorb(&cleaned);
        }
    }
    registry
}

/// Whether `path` is on a volume that isn't mounted: the nearest of its
/// ancestors that exists is a mount container itself (or a user's directory
/// in `/media` or `/run/media`).
fn on_missing_volume(path: &Path, containers: &[&str]) -> bool {
    let Some(existing) = path.ancestors().skip(1).find(|a| a.exists()) else {
        return false;
    };
    let is_container = |dir: &Path| containers.iter().any(|c| dir == Path::new(c));
    is_container(existing)
        || (existing.parent().is_some_and(is_container)
            && existing
                .parent()
                .is_some_and(|p| p.ends_with("media") || p.ends_with("run/media")))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Remove things; otherwise only report.
    pub apply: bool,
    /// Started by the wrapper: quiet, low priority, one at a time.
    pub auto: bool,
    pub verbose: bool,
    /// The command that produced the report, for its closing hint.
    pub command: &'static str,
    /// Print one JSON document instead of text.
    pub json: bool,
}

pub fn run(options: Options) -> Result<()> {
    let paths = Paths::resolve().context("cannot locate the home directory")?;
    if options.apply {
        fs::create_dir_all(&paths.home)
            .with_context(|| format!("creating {}", paths.home.display()))?;
    }
    let config = config::load_warning(&paths);
    let policy = config.policy()?;

    let _singleton = if options.apply {
        match fsutil::try_lock_file(&paths.gc_lock())? {
            Some(lock) => Some(lock),
            None => {
                if !options.auto {
                    eprintln!("another cleanup is already running");
                }
                if options.json {
                    let mut doc = Document::new(&Cleanup::default(), &[], options);
                    doc.busy = true;
                    crate::json::print(&doc)?;
                }
                return Ok(());
            }
        }
    } else {
        None
    };
    if options.apply {
        touch(&paths.stamp());
    }

    let (mut registry, dirs, trash) = inventory_with_trash(&paths, &config, options.apply)?;
    let running = if config.process_guard {
        Running::collect()
    } else {
        Running::default()
    };
    let tmp_paths: Vec<_> = dirs
        .iter()
        .filter_map(|d| crate::proxy::routed_tmp_dir(&config, &d.root))
        .chain(
            crate::proxy::orphaned_tmp_dirs(&config)
                .into_iter()
                .map(|(tmp, _)| tmp),
        )
        .collect();
    let volumes = if options.apply {
        Volume::measure_paths(
            dirs.iter()
                .map(|d| d.root.as_path())
                .chain(trash.iter().map(PathBuf::as_path))
                .chain(tmp_paths.iter().map(PathBuf::as_path)),
        )
    } else {
        Vec::new()
    };
    let sweep = Sweep {
        policy: &policy,
        running: &running,
        now: SystemTime::now(),
        apply: options.apply,
    };
    let mut cleanup = clean_with_trash(&dirs, &trash, sweep, !options.auto);

    let tmp = remove_routed_tmp_dirs(&config, &cleanup.actions, sweep);
    cleanup.absorb(tmp);
    cleanup.absorb(remove_leftover_tmp_dirs(&config, sweep));
    let freed = Volume::freed_by(&volumes, &cleanup.actions);
    for action in cleanup.actions.iter().filter(|a| a.kind >= Kind::Orphaned) {
        registry.roots.remove(&action.path);
    }
    if options.apply {
        ledger::save(&paths, &registry)?;
    }
    if !options.json {
        report(&cleanup, &freed, options);
    }
    let mut shared = None;

    // Share identical files across what's left. Only where the filesystem
    // can tell files that already share blocks apart (APFS clone IDs), so
    // repeated cleanups don't re-read and re-clone the same duplicates.
    if options.apply && config.dedup && cfg!(target_os = "macos") {
        let removed: BTreeSet<&PathBuf> = cleanup
            .actions
            .iter()
            .filter(|a| a.kind >= Kind::Orphaned)
            .map(|a| &a.path)
            .collect();
        let remaining: Vec<BuildDir> = dirs
            .iter()
            .filter(|d| !removed.contains(&d.root))
            .cloned()
            .collect();
        match crate::dedup::after_cleanup(&paths, &remaining) {
            Ok(summary) if options.json => shared = Some(summary),
            Ok(summary) if summary.files > 0 => println!(
                "{:>12} {:>10}  identical files now shared across build dirs ({} files)",
                "Shared",
                human(summary.bytes),
                summary.files
            ),
            Ok(_) => {}
            Err(e) => eprintln!("warning: cargo-steward: dedup: {e:#}"),
        }
    }
    if options.apply {
        // Low on space before, and not one low disk gained any or recovered.
        let low: Vec<&Volume> = volumes
            .iter()
            .filter(|v| v.before < policy.min_free)
            .collect();
        let freed = low.iter().any(|v| {
            v.freed().is_some_and(|gained| {
                gained >= i128::from(STALL_FLOOR)
                    || i128::from(v.before) + gained >= i128::from(policy.min_free)
            })
        });
        note_low_space(&paths, &policy, !low.is_empty(), freed);
    }
    if options.json {
        let mut doc = Document::new(&cleanup, &freed, options);
        doc.shared = shared.map(|s| document::Shared {
            files: s.files,
            bytes: s.bytes,
        });
        crate::json::print(&doc)?;
    }
    Ok(())
}

/// The shortest wait between cleanups the wrapper starts because a disk is
/// below `min-free`, before `gc-interval` has passed.
pub const LOW_SPACE_RECHECK: Duration = Duration::from_secs(300);

/// How long after the last cleanup low free space starts another:
/// [`LOW_SPACE_RECHECK`], or longer while cleanups find nothing to free
/// ([`note_low_space`]), up to `gc-interval`.
pub fn low_space_recheck(paths: &Paths, policy: &Policy) -> Duration {
    let backoff = fs::read_to_string(paths.gc_backoff())
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(LOW_SPACE_RECHECK, Duration::from_secs);
    backoff.min(policy.gc_interval).max(LOW_SPACE_RECHECK)
}

/// Records how a cleanup went for [`low_space_recheck`]: one that started
/// with a disk below `min-free` (`low`) and freed nothing on it doubles the
/// wait before the next, up to `gc-interval`; one that freed space, or found
/// none low, resets it. Best effort.
fn note_low_space(paths: &Paths, policy: &Policy, low: bool, freed: bool) {
    match next_recheck(low_space_recheck(paths, policy), low, freed, policy) {
        Some(wait) => {
            let _ = config::write_atomic(
                &paths.gc_backoff(),
                format!("{}\n", wait.as_secs()).as_bytes(),
            );
        }
        None => {
            let _ = fs::remove_file(paths.gc_backoff());
        }
    }
}

/// The wait before the next low-space cleanup after one that waited
/// `previous`; `None` for the shortest.
fn next_recheck(previous: Duration, low: bool, freed: bool, policy: &Policy) -> Option<Duration> {
    (low && !freed).then(|| {
        previous
            .saturating_mul(2)
            .min(policy.gc_interval)
            .max(LOW_SPACE_RECHECK)
    })
}

/// A volume holding build directories, and its free space before cleanup.
struct Volume {
    device: u64,
    /// A path on the volume that outlives the cleanup: the parent of one of
    /// its build directories.
    probe: PathBuf,
    before: u64,
}

impl Volume {
    fn measure_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<Volume> {
        let mut volumes: Vec<Volume> = Vec::new();
        for path in paths {
            let Some(device) = fsutil::device(path) else {
                continue;
            };
            if volumes.iter().any(|v| v.device == device) {
                continue;
            }
            let probe = path
                .parent()
                .filter(|p| fsutil::device(p) == Some(device))
                .unwrap_or(path)
                .to_path_buf();
            if let Some(before) = fsutil::free_space(&probe) {
                volumes.push(Volume {
                    device,
                    probe,
                    before,
                });
            }
        }
        volumes
    }

    /// The change in free space on each of `volumes` that `actions` removed
    /// something from, including trash and routed temporary directories.
    fn freed_by(volumes: &[Volume], actions: &[Action]) -> Vec<(PathBuf, i128)> {
        volumes
            .iter()
            .filter(|v| {
                actions
                    .iter()
                    .any(|a| a.path.ancestors().find_map(fsutil::device) == Some(v.device))
            })
            .filter_map(|v| Some((v.probe.clone(), v.freed()?)))
            .collect()
    }

    /// How much the volume's free space rose since [`Volume::measure_paths`]. Other
    /// writes meanwhile move it too, so it can be negative.
    fn freed(&self) -> Option<i128> {
        let after = fsutil::free_space_near(&self.probe)?;
        Some(i128::from(after) - i128::from(self.before))
    }
}

/// How one cleanup works: its thresholds, the programs running when it
/// started, its notion of now, and whether it removes anything.
#[derive(Clone, Copy)]
pub struct Sweep<'a> {
    pub policy: &'a Policy,
    pub running: &'a Running,
    pub now: SystemTime,
    pub apply: bool,
}

/// Plans, and when applying, carries out the cleanup of `dirs`. Each build
/// directory is handled by one thread, several at a time.
#[cfg(test)]
pub fn clean(dirs: &[BuildDir], sweep: Sweep) -> Cleanup {
    clean_with_trash(dirs, &trash::near_builds(dirs), sweep, true)
}

fn clean_with_trash(
    dirs: &[BuildDir],
    trash_paths: &[PathBuf],
    sweep: Sweep,
    recover: bool,
) -> Cleanup {
    let mut cleanup = trash::clean(trash_paths, sweep, recover);
    // A parent removal must not bypass a refused/live/automatic recovery.
    let protected: BTreeSet<_> = dirs
        .iter()
        .filter(|dir| {
            cleanup
                .skipped
                .iter()
                .any(|skip| skip.path.starts_with(&dir.root))
        })
        .map(|d| d.root.clone())
        .collect();
    let results = fsutil::parallel_map(dirs, |dir| {
        if protected.contains(&dir.root) {
            (Cleanup::default(), false)
        } else {
            clean_dir(dir, sweep)
        }
    });
    let mut removed = protected;
    for (dir, (mut result, whole)) in dirs.iter().zip(results) {
        if whole && !sweep.apply {
            // Recovery is already a separate preview action.
            for action in &mut result.actions {
                let recovered: u64 = cleanup
                    .actions
                    .iter()
                    .filter(|a| {
                        a.kind == Kind::InterruptedTrash && a.path.starts_with(&action.path)
                    })
                    .map(|a| a.bytes)
                    .sum();
                action.bytes = action.bytes.saturating_sub(recovered);
            }
        }
        if whole {
            removed.insert(dir.root.clone());
        }
        cleanup.absorb(result);
    }
    let low = free_space(dirs, &removed, &cleanup.actions, sweep, &fsutil::free_space);
    cleanup.absorb(low);
    cleanup
}

/// Cleans one build directory: removes it whole if it's orphaned or idle,
/// else cleans each profile. The flag says it was removed whole.
fn clean_dir(dir: &BuildDir, sweep: Sweep) -> (Cleanup, bool) {
    let mut out = Cleanup::default();
    if !dir.pinned {
        let idle = dir.idle_for(sweep.now);
        let whole = if dir.orphaned() && idle >= sweep.policy.orphan_grace {
            Some((
                Kind::Orphaned,
                format!(
                    "workspaces deleted, unused for {}",
                    fsutil::ago(dir.last_used)
                ),
            ))
        } else if dir.dropped_by_git() {
            Some((
                Kind::Orphaned,
                format!(
                    "worktrees removed from git, unused for {}",
                    fsutil::ago(dir.last_used)
                ),
            ))
        } else if idle >= sweep.policy.dir_idle {
            Some((
                Kind::Idle,
                format!("unused for {}", fsutil::ago(dir.last_used)),
            ))
        } else {
            None
        };
        if let Some((kind, note)) = whole {
            match remove_build_dir(dir, kind, note, None, sweep, &mut out) {
                Removal::Done => return (out, true),
                Removal::Busy | Removal::Failed => return (out, false),
                // A program runs from it: clean inside it instead.
                Removal::Guarded => {}
            }
        }
    }
    let saved = crate::ci::saved_last_use(&dir.root);
    let scanned = dir.scanned();
    // Which units builds still need is only worth working out (it reads
    // every fingerprint) when some unit is idle enough to go.
    let idle_unit = scanned.iter().any(|(_, scan)| {
        scan.units.iter().any(|unit| {
            let last_used = saved
                .get(&unit.path.join("fingerprint"))
                .map_or(unit.last_used, |t| unit.last_used.max(*t));
            sweep.now.duration_since(last_used).unwrap_or_default() >= sweep.policy.unit_idle
        }) || scan.legacy_units.iter().any(|unit| {
            let last_used = saved
                .get(&unit.path)
                .map_or(unit.last_used, |t| unit.last_used.max(*t));
            sweep.now.duration_since(last_used).unwrap_or_default() >= sweep.policy.unit_idle
        })
    });
    let live = if dir.pinned {
        None
    } else if idle_unit {
        live_units(&dir.profiles, &saved, sweep)
    } else {
        Some(BTreeSet::new())
    };
    for (profile, scan) in &scanned {
        out.absorb(clean_profile(
            profile,
            scan,
            &dir.root,
            dir.pinned,
            live.as_ref(),
            &saved,
            sweep,
        ));
    }
    (out, false)
}

/// The build units (both Cargo 1.100 v2 and legacy layout) that builds still
/// need, keyed by their fingerprint directory: those used within `unit-idle`,
/// and every unit they were built from, followed through cargo's fingerprints
/// across all of the directory's profiles (with `--target`, build scripts and
/// proc macros live in the host's).
///
/// A unit's own times only change when it's rebuilt: reading its outputs
/// doesn't move them (APFS, and `noatime` mounts, keep a file's access time
/// once it's newer than its modification time). So a dependency every
/// build links against looks as old as its last rebuild, and only what
/// depends on it shows it's in use.
///
/// `saved`: when units were last used before a CI job's start reset their
/// fingerprints' access times ([`crate::ci::saved_last_use`]).
///
/// `None` when a unit in use has a fingerprint that doesn't parse: what it
/// depends on is unknown, so no unit is removed.
fn live_units(
    profiles: &[Profile],
    saved: &BTreeMap<PathBuf, SystemTime>,
    sweep: Sweep,
) -> Option<BTreeSet<PathBuf>> {
    let mut nodes: Vec<(PathBuf, scan::UnitNode)> = Vec::new();
    for profile in profiles {
        if profile.v2 {
            nodes.extend(
                scan::v2_unit_nodes(&profile.path)
                    .into_iter()
                    .map(|node| (node.unit.path.join("fingerprint"), node)),
            );
        }
        if profile.legacy {
            nodes.extend(
                scan::legacy_unit_nodes(&profile.path)
                    .into_iter()
                    .map(|node| (node.unit.path.clone(), node)),
            );
        }
    }
    let mut by_hash: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (i, (_, node)) in nodes.iter().enumerate() {
        for &hash in &node.hashes {
            by_hash.entry(hash).or_default().push(i);
        }
    }
    let recent = |(fp, node): &(PathBuf, scan::UnitNode)| {
        let last_used = saved
            .get(fp)
            .map_or(node.unit.last_used, |t| node.unit.last_used.max(*t));
        sweep.now.duration_since(last_used).unwrap_or_default() < sweep.policy.unit_idle
    };
    let mut live = vec![false; nodes.len()];
    let mut stack: Vec<usize> = (0..nodes.len()).filter(|&i| recent(&nodes[i])).collect();
    while let Some(i) = stack.pop() {
        if std::mem::replace(&mut live[i], true) {
            continue;
        }
        if !nodes[i].1.readable {
            return None;
        }
        for dep in &nodes[i].1.deps {
            stack.extend(by_hash.get(dep).into_iter().flatten().copied());
        }
    }
    Some(
        nodes
            .into_iter()
            .zip(live)
            .filter(|(_, live)| *live)
            .map(|((fp, _), _)| fp)
            .collect(),
    )
}

/// `scan`: what inspecting the profile found. What it shows idle is checked
/// again (under the locks, when applying) before it goes: a build may have
/// used it since. `live`: the new-layout units builds still need
/// ([`live_units`]); `None` keeps every unit. `saved`: when units were last
/// used before a CI job's start reset their fingerprints' access times
/// ([`crate::ci::saved_last_use`]). What's removed is renamed aside into
/// `root`, the build directory, first.
fn clean_profile(
    profile: &Profile,
    scan: &ProfileScan,
    root: &Path,
    pinned: bool,
    live: Option<&BTreeSet<PathBuf>>,
    saved: &BTreeMap<PathBuf, SystemTime>,
    sweep: Sweep,
) -> Cleanup {
    let _lock = if sweep.apply {
        match fsutil::lock_profile(&profile.path) {
            Lock::Busy => return Cleanup::default(),
            held => Some(held),
        }
    } else {
        None
    };
    let mut out = Cleanup::default();
    let policy = sweep.policy;
    let now = sweep.now;
    let idle = |t: SystemTime, limit: Duration| now.duration_since(t).unwrap_or_default() >= limit;
    let keep_after = now.checked_sub(policy.object_grace).unwrap_or(UNIX_EPOCH);

    for dir in scan::object_dirs_of(profile, &scan.units) {
        // Older objects within the grace stay only for programs that may
        // need them; with the process guard off, for the whole grace.
        let started = |unit: &str| {
            sweep
                .running
                .started_from(&UnitExe::new(&dir, unit))
                .is_some()
        };
        let running = sweep
            .running
            .listed()
            .then_some(&started as &dyn Fn(&str) -> bool);
        let stale = scan::stale_objects_in(&dir, keep_after, running);
        if stale.is_empty() {
            continue;
        }
        let files: Vec<&PathBuf> = stale.iter().flat_map(|s| &s.files).collect();
        let mut gone = 0;
        if sweep.apply {
            gone = files.iter().filter(|f| fs::remove_file(f).is_ok()).count();
        }
        out.actions.push(Action {
            kind: Kind::StaleObjects,
            path: dir,
            files: if sweep.apply { gone } else { files.len() },
            bytes: stale.iter().map(|s| s.bytes).sum(),
            note: match stale.as_slice() {
                [one] => one.unit.clone(),
                many => format!("{} units", many.len()),
            },
        });
    }
    if pinned {
        return out;
    }

    // Old-layout files, once the new layout is in use here and no old-layout
    // build (an older pinned toolchain) has run for a while.
    let legacy_idle = |last_used: Option<SystemTime>| {
        last_used
            .max(saved_under(saved, &profile.path.join(".fingerprint")))
            .is_none_or(|t| idle(t, policy.legacy_idle))
    };
    let mut swept_legacy_layout = false;
    if profile.legacy
        && profile.v2
        && legacy_idle(scan.legacy_last_used)
        && (!sweep.apply || legacy_idle(scan::legacy_last_used(&profile.path)))
    {
        swept_legacy_layout = true;
        for path in scan::legacy_paths(&profile.path) {
            remove_dir(
                Kind::LegacyLayout,
                &path,
                String::new(),
                None,
                root,
                sweep,
                &mut out,
            );
        }
    }
    if let Some(live) = live {
        for unit in &scan.units {
            let fp = unit.path.join("fingerprint");
            let saved = saved.get(&fp);
            let with_saved = |t: SystemTime| saved.map_or(t, |s| t.max(*s));
            if !idle(with_saved(unit.last_used), policy.unit_idle) || live.contains(&fp) {
                continue;
            }
            let Some(now_used) = scan::unit_last_used(&unit.path).map(with_saved) else {
                continue;
            };
            if idle(now_used, policy.unit_idle) {
                let unit = Dated {
                    path: unit.path.clone(),
                    last_used: now_used,
                };
                remove_dated(Kind::IdleUnit, &unit, root, sweep, &mut out);
            }
        }
        // Prune stale old-layout units only while the build directory still has
        // live units; a completely dormant build dir is left intact until
        // `dir-idle` / `orphaned` / `low_space` removes it whole.
        let has_idle_legacy = !swept_legacy_layout
            && profile.legacy
            && !live.is_empty()
            && scan.legacy_units.iter().any(|unit| {
                let with_saved = saved
                    .get(&unit.path)
                    .map_or(unit.last_used, |s| unit.last_used.max(*s));
                idle(with_saved, policy.unit_idle) && !live.contains(&unit.path)
            });
        if has_idle_legacy {
            for unit in crate::ci::units::legacy_units(&profile.path) {
                let Some(fp) = &unit.fingerprint else {
                    continue;
                };
                if live.contains(fp) {
                    continue;
                }
                let saved_t = saved.get(fp);
                let with_saved = |t: SystemTime| saved_t.map_or(t, |s| t.max(*s));
                if !idle(with_saved(unit.last_used), policy.unit_idle) {
                    continue;
                }
                let Some(now_used) = scan::dir_last_used(fp).map(with_saved) else {
                    continue;
                };
                if !idle(now_used, policy.unit_idle) {
                    continue;
                }
                remove_legacy_unit(&unit, fp, now_used, root, sweep, &mut out);
            }
        }
    }
    let mut sessions: Vec<PathBuf> = Vec::new();
    for cache in &scan.incremental {
        let now_used = if idle(cache.last_used, policy.incremental_idle) {
            match scan::cache_last_used(&cache.path) {
                Some(t) => t,
                None => continue,
            }
        } else {
            cache.last_used
        };
        if idle(now_used, policy.incremental_idle) {
            let cache = Dated {
                path: cache.path.clone(),
                last_used: now_used,
            };
            remove_dated(Kind::IdleIncremental, &cache, root, sweep, &mut out);
        } else {
            sessions.extend(scan::superseded_sessions(&cache.path));
        }
    }
    if !sessions.is_empty() {
        // Each session directory, and the lock file next to it.
        let mut count = 0;
        let mut bytes = 0;
        for path in &sessions {
            let is_session = path.is_dir();
            let session_bytes = if is_session {
                fsutil::tree_size(path)
            } else {
                0
            };
            if sweep.apply
                && let Err(e) = fsutil::remove_into(path, root)
            {
                eprintln!(
                    "warning: cargo-steward: failed to remove {}: {e}",
                    path.display()
                );
                out.skipped.push(Skipped {
                    kind: Kind::OldSessions,
                    path: path.clone(),
                    reason: format!("failed to remove: {e}"),
                });
                continue;
            }
            if is_session {
                count += 1;
                bytes += session_bytes;
            }
        }
        if count > 0 {
            out.actions.push(Action {
                kind: Kind::OldSessions,
                path: profile.path.join("incremental"),
                files: 0,
                bytes,
                note: format!("{count} sessions"),
            });
        }
    }
    out
}

/// How a removal went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Removal {
    Done,
    /// A running program was started from inside it.
    Guarded,
    /// A build holds its locks.
    Busy,
    Failed,
}

/// The latest of the saved times of fingerprint directories under `dir`.
fn saved_under(saved: &BTreeMap<PathBuf, SystemTime>, dir: &Path) -> Option<SystemTime> {
    saved
        .range(dir.to_path_buf()..)
        .take_while(|(path, _)| path.starts_with(dir))
        .map(|(_, t)| *t)
        .max()
}

fn remove_dated(
    kind: Kind,
    item: &Dated,
    trash: &Path,
    sweep: Sweep,
    out: &mut Cleanup,
) -> Removal {
    let note = format!("unused for {}", fsutil::ago(item.last_used));
    remove_dir(kind, &item.path, note, None, trash, sweep, out)
}

/// Removes one old-layout build unit (fingerprint directory first, then its
/// `build/<pkg>-<hash>/` and `deps/`/`examples/` outputs) unless a running
/// process was started from it or an uplifted copy of its executable.
fn remove_legacy_unit(
    unit: &crate::ci::units::Unit,
    fp: &Path,
    last_used: SystemTime,
    trash: &Path,
    sweep: Sweep,
    out: &mut Cleanup,
) {
    if let Some(process) = running_in_legacy_unit(unit, sweep.running) {
        out.skipped.push(Skipped {
            kind: Kind::IdleUnit,
            path: fp.to_path_buf(),
            reason: format!(
                "{} is running from it (pid {})",
                process.exe.display(),
                process.pid
            ),
        });
        return;
    }
    let bytes = unit.bytes();
    let files = unit.paths.len();
    if sweep.apply {
        // Fingerprint comes first so cargo never sees a fingerprint whose
        // outputs were deleted. Stop if removing the fingerprint itself fails.
        if let Err(e) = fsutil::remove_into(fp, trash) {
            eprintln!(
                "warning: cargo-steward: failed to remove {}: {e}",
                fp.display()
            );
            return;
        }
        for path in &unit.paths {
            if path == fp {
                continue;
            }
            if let Err(e) = fsutil::remove_into(path, trash) {
                eprintln!(
                    "warning: cargo-steward: failed to remove {}: {e}",
                    path.display()
                );
            }
        }
    }
    out.actions.push(Action {
        kind: Kind::IdleUnit,
        path: fp.to_path_buf(),
        files,
        bytes,
        note: format!("unused for {}", fsutil::ago(last_used)),
    });
}

fn running_in_legacy_unit<'a>(
    unit: &crate::ci::units::Unit,
    running: &'a Running,
) -> Option<&'a guard::Process> {
    for path in &unit.paths {
        if let Some(process) = running.inside(path) {
            return Some(process);
        }
        if let (Some(parent), Some(name)) =
            (path.parent(), path.file_name().and_then(|n| n.to_str()))
            && !name.contains('.')
            && crate::ci::units::split_hashed(name).is_some()
        {
            let exe = UnitExe::new(parent, name);
            if let Some(process) = running.started_from(&exe) {
                return Some(process);
            }
        }
    }
    None
}

/// Removes `path` (when applying) and records it, unless a running program
/// was started from inside it, which is recorded instead. `bytes` is its
/// size if already measured.
fn remove_dir(
    kind: Kind,
    path: &Path,
    note: String,
    bytes: Option<u64>,
    trash: &Path,
    sweep: Sweep,
    out: &mut Cleanup,
) -> Removal {
    if let Some(process) = sweep.running.inside(path) {
        out.skipped.push(Skipped {
            kind,
            path: path.to_path_buf(),
            reason: format!(
                "{} is running from it (pid {})",
                process.exe.display(),
                process.pid
            ),
        });
        return Removal::Guarded;
    }
    let bytes = bytes.unwrap_or_else(|| fsutil::tree_size(path));
    if sweep.apply
        && let Err(e) = fsutil::remove_into(path, trash)
    {
        eprintln!(
            "warning: cargo-steward: failed to remove {}: {e}",
            path.display()
        );
        return Removal::Failed;
    }
    out.actions.push(Action {
        kind,
        path: path.to_path_buf(),
        files: 0,
        bytes,
        note,
    });
    Removal::Done
}

/// Removes a whole build directory, holding every profile's locks while it is
/// renamed aside.
fn remove_build_dir(
    dir: &BuildDir,
    kind: Kind,
    note: String,
    bytes: Option<u64>,
    sweep: Sweep,
    out: &mut Cleanup,
) -> Removal {
    if let Some((_, path)) = fsutil::entries(&dir.root)
        .find(|(_, path)| fsutil::trash_owner(path).is_some_and(fsutil::process_alive))
    {
        out.skipped.push(Skipped {
            kind,
            path: dir.root.clone(),
            reason: format!("live deletion owner in {}", path.display()),
        });
        return Removal::Guarded;
    }
    let trash = dir.root.parent().unwrap_or(&dir.root);
    if !sweep.apply {
        return remove_dir(kind, &dir.root, note, bytes, trash, sweep, out);
    }
    let Some(locks) = lock_build_dir(&dir.root, &dir.profiles) else {
        return Removal::Busy;
    };
    let removal = remove_dir(kind, &dir.root, note, bytes, trash, sweep, out);
    drop(locks);
    removal
}

/// Takes cargo's locks on every profile of the build directory at `root`:
/// those in `known` (seen when it was inspected), and any a build has started
/// since (`--release`, another `--target`), listing again after locking
/// until no new one turns up. `None` when a build holds one.
fn lock_build_dir(root: &Path, known: &[Profile]) -> Option<Vec<Lock>> {
    let mut locks = Vec::new();
    let mut locked: BTreeSet<PathBuf> = BTreeSet::new();
    loop {
        // A set: a second lock on the same file conflicts with the first,
        // even in one process.
        let listed: BTreeSet<PathBuf> = known
            .iter()
            .map(|p| p.path.clone())
            .chain(scan::profiles(root).into_iter().map(|p| p.path))
            .filter(|p| !locked.contains(p))
            .collect();
        if listed.is_empty() {
            return Some(locks);
        }
        for profile in listed {
            match fsutil::lock_profile(&profile) {
                Lock::Busy => return None,
                held => locks.push(held),
            }
            locked.insert(profile);
        }
    }
}

/// Removes the TMPDIRs the `cargo` proxy routed for build directories that
/// `actions` removed whole (`<tmp-root>/<repo>/<worktree>` for
/// `<target-root>/<repo>/<worktree>`): a deleted worktree's temporary files
/// otherwise stay forever. Only directories the proxy routed are touched.
fn remove_routed_tmp_dirs(config: &config::Config, actions: &[Action], sweep: Sweep) -> Cleanup {
    let mut out = Cleanup::default();
    for action in actions.iter().filter(|a| {
        matches!(
            a.kind,
            Kind::Orphaned | Kind::Idle | Kind::LowSpace | Kind::Requested
        )
    }) {
        if let Some(tmp) = crate::proxy::routed_tmp_dir(config, &action.path) {
            out.absorb(remove_tmp_dir(
                &tmp,
                &action.path,
                Kind::RoutedTmp,
                sweep.now,
                sweep,
            ));
        }
    }
    out
}

/// Shared safety checks for immediate retirement and delayed leftover GC.
fn remove_tmp_dir(
    tmp: &Path,
    build: &Path,
    kind: Kind,
    cutoff: SystemTime,
    sweep: Sweep,
) -> Cleanup {
    let mut out = Cleanup::default();
    if !fs::symlink_metadata(tmp).is_ok_and(|m| m.is_dir()) {
        return out;
    }
    let skip = |out: &mut Cleanup, reason: String| {
        out.skipped.push(Skipped {
            kind,
            path: tmp.to_path_buf(),
            reason,
        });
    };
    if tmp.canonicalize().as_deref().ok() != Some(tmp) {
        skip(
            &mut out,
            "temporary path contains a symlink or cannot be resolved".into(),
        );
        return out;
    }
    let Some(contents) = TmpContents::read(tmp, cutoff) else {
        if kind == Kind::RoutedTmp {
            skip(
                &mut out,
                "temporary files changed during inspection or could not be read; retry retirement"
                    .into(),
            );
        }
        return out;
    };
    if contents.contains_trash {
        skip(
            &mut out,
            "contains interrupted deletions; recover with explicit gc --apply first".into(),
        );
        return out;
    }
    if contents.pinned {
        skip(
            &mut out,
            "temporary directory contains pinned artifacts".into(),
        );
        return out;
    }
    if let Some(process) = sweep.running.inside(tmp) {
        skip(
            &mut out,
            format!(
                "{} is running from it (pid {})",
                process.exe.display(),
                process.pid
            ),
        );
        return out;
    }
    let mut locks = Vec::new();
    if sweep.apply {
        for root in &contents.build_dirs {
            match lock_build_dir(root, &[]) {
                Some(held) => locks.extend(held),
                None => {
                    skip(
                        &mut out,
                        "a cargo build is using its temporary directory".into(),
                    );
                    return out;
                }
            }
        }
        // A new build may have recreated its output after retirement.
        if !fs::symlink_metadata(build).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            skip(
                &mut out,
                "build directory exists again; keeping its temporary files".into(),
            );
            return out;
        }
        if let Err(err) = fsutil::remove(tmp) {
            skip(&mut out, format!("failed to remove temporary files: {err}"));
            return out;
        }
    }
    out.actions.push(Action {
        kind,
        path: tmp.to_path_buf(),
        files: 0,
        bytes: contents.bytes,
        note: format!("of {}", build.display()),
    });
    out
}

/// What [`remove_requested`] removed (or would), kept, and refused.
#[derive(Debug, Default)]
pub struct Requested {
    pub cleanup: Cleanup,
    /// Paths that aren't cargo build directories, and why.
    pub refused: Vec<(PathBuf, String)>,
    /// The command, for the report's closing hint and the document.
    pub command: &'static str,
    /// With `apply`: the measured change in free space on each disk
    /// something was removed from.
    pub freed: Vec<(PathBuf, i128)>,
}

/// Removes the TMPDIRs the `cargo` proxy routed for build directories that
/// are gone some other way (deleted by hand, or before cleanup removed
/// routed TMPDIRs with their build directories) once nothing in them has
/// been modified for `orphan-grace` ([`crate::proxy::orphaned_tmp_dirs`]). A
/// cargo build directory inside one (a test's) is locked like any other
/// before it goes.
fn remove_leftover_tmp_dirs(config: &config::Config, sweep: Sweep) -> Cleanup {
    let mut out = Cleanup::default();
    let cutoff = sweep
        .now
        .checked_sub(sweep.policy.orphan_grace)
        .unwrap_or(UNIX_EPOCH);
    for (tmp, build) in crate::proxy::orphaned_tmp_dirs(config) {
        let mut result = remove_tmp_dir(&tmp, &build, Kind::LeftoverTmp, cutoff, sweep);
        for action in &mut result.actions {
            action.note = format!(
                "unmodified for {}; {} is gone",
                humantime::format_duration(sweep.policy.orphan_grace),
                build.display()
            );
        }
        out.absorb(result);
    }
    out
}

/// What a leftover TMPDIR holds.
struct TmpContents {
    /// The newest modification time in it, its own included.
    modified: SystemTime,
    bytes: u64,
    /// Cargo build directories inside it.
    build_dirs: Vec<PathBuf>,
    pinned: bool,
    contains_trash: bool,
    live_deletion: bool,
}

impl TmpContents {
    /// Reads `dir`'s tree, without following symlinks. `None` if anything in
    /// it was modified after `cutoff`, or it can't be read.
    fn read(dir: &Path, cutoff: SystemTime) -> Option<TmpContents> {
        let meta = fs::symlink_metadata(dir).ok()?;
        let mut contents = TmpContents {
            modified: meta.modified().ok()?,
            bytes: 0,
            build_dirs: Vec::new(),
            pinned: false,
            contains_trash: false,
            live_deletion: false,
        };
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in fs::read_dir(&current).ok()?.flatten() {
                let meta = entry.metadata().ok()?;
                contents.modified = contents.modified.max(meta.modified().ok()?);
                if contents.modified > cutoff {
                    return None;
                }
                contents.bytes += fsutil::allocated(&meta);
                let name = entry.file_name();
                contents.pinned |= name == PIN_FILE;
                contents.contains_trash |= name.to_string_lossy().starts_with(fsutil::TRASH_PREFIX);
                contents.live_deletion |=
                    fsutil::trash_owner(&entry.path()).is_some_and(fsutil::process_alive);
                if meta.is_dir() {
                    stack.push(entry.path());
                } else if ((name == ".rustc_info.json" || name == ".rustc-info.json")
                    || (name == "CACHEDIR.TAG" && scan::is_cargo_root(&current)))
                    && !contents.build_dirs.contains(&current)
                {
                    contents.build_dirs.push(current.clone());
                }
            }
        }
        (contents.modified <= cutoff).then_some(contents)
    }
}

/// Removes whole build directories on request (`cargo steward remove`), the
/// way cleanup removes them: while holding cargo's locks, not while a running
/// program was started from inside, and renamed aside first. Anything that
/// isn't a cargo build directory is refused, and pinned ones need `force`.
///
/// With `orphaned`, also every known build directory whose recorded
/// workspaces are all gone, without waiting out `orphan-grace`.
pub fn remove_requested(
    roots: &[PathBuf],
    worktree_targets: &[(PathBuf, PathBuf)],
    orphaned: bool,
    apply: bool,
    force: bool,
) -> Result<Requested> {
    let paths = Paths::resolve().context("cannot locate the home directory")?;
    let config = config::load_warning(&paths);
    let policy = config.policy()?;
    let running = if config.process_guard {
        Running::collect()
    } else {
        Running::default()
    };
    let (mut registry, mut targets) = if orphaned {
        let (registry, dirs) = inventory(&paths, &scan_roots(&config), apply)?;
        let orphans = dirs
            .into_iter()
            .filter(BuildDir::orphaned)
            .map(|dir| (Kind::Orphaned, dir))
            .collect();
        (registry, orphans)
    } else {
        // Requested paths are canonical. Resolve recorded aliases too so
        // --worktree cannot miss another checkout sharing this output.
        let recorded = if apply {
            ledger::compact(&paths)?
        } else {
            ledger::peek(&paths)
        };
        // Leave unrelated records intact, including unreachable volumes.
        let cargo_home = config::cargo_home();
        let mut registry = Registry::default();
        for (path, mut info) in recorded.roots {
            info.workspaces
                .retain(|w| !crate::wrapper::is_cargo_download_cache(w, cargo_home.as_deref()));
            info.linked.retain(|w, _| info.workspaces.contains(w));
            let root = scan::find_root(&path).map(resolved_root).unwrap_or(path);
            registry.roots.entry(root).or_default().absorb(&info);
        }
        (registry, Vec::new())
    };
    let sweep = Sweep {
        policy: &policy,
        running: &running,
        now: SystemTime::now(),
        apply,
    };
    let mut out = Cleanup::default();
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
    for root in roots {
        let root = match root.canonicalize() {
            Ok(root) => root,
            Err(err) => {
                refused.push((root.clone(), format!("it doesn't exist ({err})")));
                continue;
            }
        };
        if !scan::is_cargo_root(&root) {
            refused.push((
                root,
                "not the root of a cargo build directory (no .rustc_info.json, or cargo \
                 CACHEDIR.TAG with build profiles)"
                    .into(),
            ));
            continue;
        }
        if !targets.iter().any(|(_, d)| d.root == root) {
            let dir = BuildDir::inspect(&root, registry.roots.get(&root));
            targets.push((Kind::Requested, dir));
        }
    }
    let measured: Vec<BuildDir> = targets.iter().map(|(_, dir)| dir.clone()).collect();
    let mut missing: Vec<(&PathBuf, PathBuf)> = Vec::new();
    for (_, root) in worktree_targets {
        if fs::symlink_metadata(root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && let Some(tmp) = crate::proxy::routed_tmp_dir(&config, root)
            && !missing.iter().any(|(_, seen)| seen == &tmp)
        {
            missing.push((root, tmp));
        }
    }
    let routed: Vec<_> = measured
        .iter()
        .filter_map(|d| crate::proxy::routed_tmp_dir(&config, &d.root))
        .collect();
    let volumes = if apply {
        Volume::measure_paths(
            measured
                .iter()
                .map(|d| d.root.as_path())
                .chain(routed.iter().map(PathBuf::as_path))
                .chain(missing.iter().map(|(_, t)| t.as_path())),
        )
    } else {
        Vec::new()
    };
    for (kind, dir) in &targets {
        if worktree_targets.iter().any(|(_, root)| root == &dir.root)
            && dir.workspaces.iter().any(|workspace| {
                let resolved = crate::proxy::route::resolve(workspace);
                !worktree_targets.iter().any(|(worktree, root)| {
                    root == &dir.root
                        && (workspace.starts_with(worktree) || resolved.starts_with(worktree))
                })
            })
        {
            out.skipped.push(Skipped {
                kind: *kind,
                path: dir.root.clone(),
                reason: "build output also belongs to another worktree; keeping shared artifacts"
                    .into(),
            });
            continue;
        }
        if dir.pinned && !force {
            out.skipped.push(Skipped {
                kind: *kind,
                path: dir.root.clone(),
                reason: "pinned (use --force to remove it anyway)".into(),
            });
            continue;
        }
        let note = match kind {
            Kind::Orphaned => format!(
                "workspaces deleted, last used {} ago",
                fsutil::ago(dir.last_used)
            ),
            _ => format!("last used {} ago", fsutil::ago(dir.last_used)),
        };
        match remove_build_dir(dir, *kind, note, None, sweep, &mut out) {
            Removal::Busy => out.skipped.push(Skipped {
                kind: *kind,
                path: dir.root.clone(),
                reason: "a cargo build is using it; try again when it finishes".into(),
            }),
            Removal::Done if apply => {
                registry.roots.remove(&dir.root);
            }
            _ => {}
        }
    }
    let tmp = remove_routed_tmp_dirs(&config, &out.actions, sweep);
    out.absorb(tmp);
    for (build, tmp) in missing {
        out.absorb(remove_tmp_dir(
            &tmp,
            build,
            Kind::RoutedTmp,
            sweep.now,
            sweep,
        ));
    }
    let freed = Volume::freed_by(&volumes, &out.actions);
    if apply {
        ledger::save(&paths, &registry)?;
    }
    for (path, reason) in &refused {
        eprintln!("refusing to remove {}: {reason}", path.display());
    }
    if !roots.is_empty() && refused.len() == roots.len() && !orphaned {
        anyhow::bail!("nothing to remove");
    }
    Ok(Requested {
        cleanup: out,
        refused,
        freed,
        command: if orphaned && roots.is_empty() {
            "remove --orphaned"
        } else {
            "remove"
        },
    })
}

/// Prints what `cargo steward remove` removed (or would) as text.
pub fn report_requested(requested: &Requested, apply: bool) {
    report(
        &requested.cleanup,
        &requested.freed,
        Options {
            apply,
            verbose: true,
            command: requested.command,
            ..Options::default()
        },
    );
}

/// The build directory a worktree builds into: where the `cargo` proxy routes
/// it, else what `cargo metadata` reports there (ignoring a target dir
/// exported for some other checkout).
pub fn build_dir_of(worktree: &Path) -> Result<PathBuf> {
    let worktree = worktree
        .canonicalize()
        .with_context(|| format!("{} doesn't exist", worktree.display()))?;
    let config = Paths::resolve()
        .map(|p| config::load_lenient(&p).0)
        .unwrap_or_default();
    if let Ok(plan) = crate::proxy::Plan::for_worktree(&config, &worktree)
        && plan.skip.is_none()
        && let Some(target) = plan.target
    {
        return Ok(target);
    }
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = std::process::Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(&worktree)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        anyhow::bail!(
            "cargo metadata failed in {}: {}",
            worktree.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let dir = meta["build_directory"]
        .as_str()
        .or_else(|| meta["target_directory"].as_str())
        .context("cargo metadata reported no target directory")?;
    Ok(PathBuf::from(dir))
}

/// Removes build directories from each disk that is below `min-free`, until
/// it has `target-free` again, those whose bytes cost least to rebuild first
/// ([`eviction_order`]). `measure` reads a disk's free space.
///
/// Directories are weighed by what removing each frees on its own: blocks a
/// copy-on-write clone shares (seeded worktrees, `dedup`) stay on disk while
/// another copy remains. And when removals stop raising free space (Time
/// Machine's local snapshots hold deleted files; clones share their blocks),
/// it stops rather than go on to remove every directory on the disk.
fn free_space(
    dirs: &[BuildDir],
    removed: &BTreeSet<PathBuf>,
    done: &[Action],
    sweep: Sweep,
    measure: &(dyn Fn(&Path) -> Option<u64> + Sync),
) -> Cleanup {
    let policy = sweep.policy;
    let mut by_device: BTreeMap<u64, Vec<&BuildDir>> = BTreeMap::new();
    for dir in dirs {
        if let Some(device) = dir.device
            && !removed.contains(&dir.root)
        {
            by_device.entry(device).or_default().push(dir);
        }
    }
    let mut out = Cleanup::default();
    for (_, mut candidates) in by_device {
        let Some(free) = measure(&candidates[0].root) else {
            continue;
        };
        // A dry run hasn't freed what it reported; assume it would have.
        let mut free = if sweep.apply {
            free
        } else {
            let device = candidates[0].device;
            free + done
                .iter()
                .filter(|a| fsutil::device(&a.path).is_none() || fsutil::device(&a.path) == device)
                .map(|a| a.bytes)
                .sum::<u64>()
        };
        if free >= policy.min_free {
            continue;
        }
        candidates.retain(|d| {
            !d.pinned
                && sweep.now.duration_since(d.last_used).unwrap_or_default() >= policy.recent_guard
        });
        let usages = fsutil::parallel_map(&candidates, |d| fsutil::tree_usage(&d.root));
        let allocated: BTreeMap<&Path, u64> = candidates
            .iter()
            .zip(&usages)
            .map(|(d, u)| (d.root.as_path(), u.allocated))
            .collect();
        let freeable = usages.iter().map(|u| u.private.unwrap_or(u.allocated));
        let ordered = eviction_order(candidates.into_iter().zip(freeable).collect(), sweep.now);
        let mut stalled = 0;
        for (dir, frees) in ordered {
            if free >= policy.target_free {
                break;
            }
            let note = format!("unused for {}", fsutil::ago(dir.last_used));
            let bytes = allocated.get(dir.root.as_path()).copied();
            if remove_build_dir(dir, Kind::LowSpace, note, bytes, sweep, &mut out) != Removal::Done
            {
                continue;
            }
            if !sweep.apply {
                free += frees;
                continue;
            }
            let after = dir.root.parent().and_then(measure).unwrap_or(free + frees);
            let gained = after.saturating_sub(free);
            free = after;
            if frees < STALL_FLOOR {
                continue;
            }
            if gained >= frees / 4 {
                stalled = 0;
                continue;
            }
            stalled += 1;
            if stalled >= 2 {
                out.skipped.push(Skipped {
                    kind: Kind::LowSpace,
                    path: dir.root.parent().unwrap_or(&dir.root).to_path_buf(),
                    reason: format!(
                        "stopped: removing build directories isn't freeing space on this disk \
                         (the last one freed {} of {}); Time Machine local snapshots or \
                         clones may be holding it",
                        human(gained),
                        human(frees)
                    ),
                });
                break;
            }
        }
    }
    out
}

/// Removals expected to free less than this aren't judged on whether free
/// space rose: other writes to the disk move it as much.
const STALL_FLOOR: u64 = 1 << 20;

/// Orders build directories, with their sizes, for removal when space runs
/// low: the bytes that cost least to rebuild and are least likely to be
/// needed go first. Each scores idle time × size ÷ (compile time + 1 s),
/// highest first, so a big directory nothing has used in weeks goes before
/// a small one used yesterday, and one that took an hour to build stays
/// longer than one as big that took a minute.
///
/// A directory without recorded compile time (the wrapper never saw it
/// build) is assumed to cost what the others do per byte (their median);
/// when none has any, size and idle time alone decide.
fn eviction_order(mut candidates: Vec<(&BuildDir, u64)>, now: SystemTime) -> Vec<(&BuildDir, u64)> {
    let mut rates: Vec<f64> = candidates
        .iter()
        .filter(|(d, bytes)| d.compile_ms > 0 && *bytes > 0)
        .map(|(d, bytes)| d.compile_ms as f64 / *bytes as f64)
        .collect();
    rates.sort_by(f64::total_cmp);
    let median_rate = match rates.len() {
        0 => None,
        n if n % 2 == 1 => Some(rates[n / 2]),
        n => Some((rates[n / 2 - 1] + rates[n / 2]) / 2.0),
    };
    let score = |dir: &BuildDir, bytes: u64| {
        let idle = now
            .duration_since(dir.last_used)
            .unwrap_or_default()
            .as_secs_f64();
        let compile_ms = if dir.compile_ms > 0 {
            dir.compile_ms as f64
        } else {
            median_rate.map_or(0.0, |rate| rate * bytes as f64)
        };
        idle * bytes as f64 / (compile_ms / 1000.0 + 1.0)
    };
    candidates.sort_by(|(a, a_bytes), (b, b_bytes)| {
        score(b, *b_bytes)
            .total_cmp(&score(a, *a_bytes))
            .then_with(|| a.last_used.cmp(&b.last_used))
            .then_with(|| a.root.cmp(&b.root))
    });
    candidates
}

fn report(cleanup: &Cleanup, freed: &[(PathBuf, i128)], options: Options) {
    let verb = if options.apply {
        "Removed"
    } else {
        "Would remove"
    };
    let stamp = humantime::format_rfc3339_seconds(SystemTime::now());
    let prefix = if options.auto {
        format!("{stamp} ")
    } else {
        String::new()
    };
    let actions = &cleanup.actions;
    let mut totals: BTreeMap<Kind, (usize, u64)> = BTreeMap::new();
    for action in actions {
        let total = totals.entry(action.kind).or_default();
        total.0 += 1;
        total.1 += action.bytes;
        if options.verbose || options.auto || action.kind >= Kind::Orphaned {
            let files = if action.files > 0 {
                format!("{} files, ", action.files)
            } else {
                String::new()
            };
            println!(
                "{prefix}{verb:>12} {:>10}  {}  ({files}{}) {}",
                human(action.bytes),
                action.kind.describe(),
                action.note,
                action.path.display()
            );
        }
    }
    // Always shown: they explain why something due for removal is still here.
    for skip in &cleanup.skipped {
        println!(
            "{prefix}{:>12} {:>10}  {}  ({}) {}",
            "Kept",
            "",
            skip.kind.describe(),
            skip.reason,
            skip.path.display()
        );
    }
    if options.auto {
        for (probe, delta) in freed {
            println!(
                "{prefix}{:>12} {:>10}  on the disk holding {}",
                "Freed",
                signed(*delta),
                probe.display()
            );
        }
        return;
    }
    if actions.is_empty() {
        println!("Nothing to clean up.");
        return;
    }
    println!();
    let mut sum = 0;
    for (kind, (count, bytes)) in &totals {
        sum += bytes;
        println!(
            "{verb:>12} {:>10}  {} ({count})",
            human(*bytes),
            kind.describe()
        );
    }
    println!("{:>12} {:>10}", "Total", human(sum));
    for (probe, delta) in freed {
        println!(
            "{:>12} {:>10}  Freed on disk: the change in free space on the disk holding {}",
            "",
            signed(*delta),
            probe.display()
        );
    }
    if options.apply {
        println!(
            "\nSizes count blocks shared with APFS or btrfs clones in full. \"Freed on disk\" is what\nthe disk's free space actually gained, which other writes during cleanup also move."
        );
    } else {
        println!(
            "\nSizes count blocks shared with APFS or btrfs clones in full; the disk's free space\nis what actually changes."
        );
        println!(
            "Run `cargo steward {} --apply` to remove these.",
            options.command
        );
    }
}

/// A size that may be negative: `-1.5 GiB`.
fn signed(bytes: i128) -> String {
    let magnitude = u64::try_from(bytes.unsigned_abs()).unwrap_or(u64::MAX);
    if bytes < 0 {
        format!("-{}", human(magnitude))
    } else {
        human(magnitude)
    }
}

/// Starts `cargo-steward gc --auto` detached from the build: its own session,
/// output to the log, so cargo never waits on it.
pub fn spawn_background(paths: &Paths) {
    touch(&paths.stamp());
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let log = paths.log();
    if fs::metadata(&log).is_ok_and(|m| m.len() > MAX_LOG) {
        let _ = fs::remove_file(&log);
    }
    let mut command = Command::new(exe);
    command.args(["gc", "--auto"]).stdin(Stdio::null());
    match OpenOptions::new().create(true).append(true).open(&log) {
        Ok(file) => {
            let err = file.try_clone().map_or(Stdio::null(), Stdio::from);
            command.stdout(file).stderr(err);
        }
        Err(_) => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    // Cargo's jobserver belongs to the build, not to the cleanup.
    for var in ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"] {
        command.env_remove(var);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no Rust state.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let _ = command.spawn();
}

/// Lowers this process to background priority, and closes descriptors
/// inherited from the build (such as cargo's jobserver pipe).
pub fn become_background() {
    #[cfg(unix)]
    {
        for fd in 3..256 {
            // SAFETY: called first thing in an automatic cleanup, before this
            // process has opened anything, so no Rust object owns these.
            unsafe {
                libc::close(fd);
            }
        }
        #[cfg(target_os = "macos")]
        // SAFETY: plain syscall on this process; lowers CPU and I/O priority.
        unsafe {
            libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG);
        }
        #[cfg(not(target_os = "macos"))]
        // SAFETY: plain syscall on this process.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        }
    }
}

fn touch(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
    {
        let _ = writeln!(file, "{}", ledger::now_secs());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};

    const DAY: Duration = Duration::from_secs(86_400);

    /// The default settings, except that the disk never counts as low on
    /// space: what that removes depends on the machine's free space, so the
    /// tests of it set their own thresholds.
    fn policy() -> Policy {
        let mut policy = config::Config::default().policy().unwrap();
        policy.min_free = 0;
        policy.target_free = 0;
        policy
    }

    /// Cleans `dirs` with the default settings and no running programs.
    fn run_clean(dirs: &[BuildDir], apply: bool) -> Vec<Action> {
        let policy = policy();
        let running = Running::default();
        clean(
            dirs,
            Sweep {
                policy: &policy,
                running: &running,
                now: SystemTime::now(),
                apply,
            },
        )
        .actions
    }

    fn make(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![7u8; 8192]).unwrap();
    }

    /// Backdates everything under `path`.
    fn age(path: &Path, by: Duration) {
        let when = SystemTime::now() - by;
        let times = FileTimes::new().set_accessed(when).set_modified(when);
        let mut stack = vec![path.to_path_buf()];
        let mut all = Vec::new();
        while let Some(p) = stack.pop() {
            if p.is_dir() {
                stack.extend(fsutil::entries(&p).map(|(_, c)| c));
            }
            all.push(p);
        }
        // Files first: setting a directory's time doesn't change its files'.
        for p in all.iter().rev().chain(all.iter()) {
            if let Ok(file) = File::open(p) {
                let _ = file.set_times(times);
            }
        }
    }

    fn build_dir(parent: &Path, name: &str) -> PathBuf {
        let root = parent.join(name);
        make(&root.join("CACHEDIR.TAG"));
        fs::write(
            root.join("CACHEDIR.TAG"),
            "Signature: x\n# created by cargo.\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn removes_idle_units_and_caches_but_keeps_recent_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        make(&debug.join("build/old/0123456789abcdef/fingerprint/lib-old"));
        make(&debug.join("build/old/0123456789abcdef/out/libold.rlib"));
        make(&debug.join("build/new/fedcba9876543210/fingerprint/lib-new"));
        make(&debug.join("incremental/old-1a2b/s-abc/dep-graph.bin"));
        make(&debug.join("incremental/new-3c4d/s-def/dep-graph.bin"));
        age(&debug.join("build/old"), 30 * DAY);
        age(&debug.join("incremental/old-1a2b"), 30 * DAY);

        let dirs = vec![BuildDir::inspect(&root, None)];
        let actions = run_clean(&dirs, true);
        let kinds: Vec<Kind> = actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, [Kind::IdleUnit, Kind::IdleIncremental]);
        assert!(!debug.join("build/old/0123456789abcdef").exists());
        assert!(debug.join("build/new/fedcba9876543210").exists());
        assert!(!debug.join("incremental/old-1a2b").exists());
        assert!(debug.join("incremental/new-3c4d").exists());
    }

    #[test]
    fn removes_idle_legacy_units_while_keeping_live_deps_and_running_exes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");

        // Old unused legacy unit: should be removed (fingerprint, build dir, deps files).
        let stale_fp = debug.join(".fingerprint/stale-0123456789abcdef");
        make(&stale_fp.join("lib-stale"));
        fs::write(stale_fp.join("lib-stale"), "1111111111111111").unwrap();
        fs::write(stale_fp.join("lib-stale.json"), r#"{"deps":[]}"#).unwrap();
        make(&debug.join("build/stale-0123456789abcdef/out/gen.rs"));
        make(&debug.join("deps/libstale-0123456789abcdef.rlib"));
        make(&debug.join("deps/stale-0123456789abcdef.0a.1b.rcgu.o"));
        age(&stale_fp, 30 * DAY);

        // Old dependency still referenced by a recent unit: must stay.
        let dep_fp = debug.join(".fingerprint/dep-1111111111111111");
        make(&dep_fp.join("lib-dep"));
        let dep_hash: u64 = 0x1122_3344_5566_7788;
        let dep_hex: String = dep_hash
            .to_le_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        fs::write(dep_fp.join("lib-dep"), &dep_hex).unwrap();
        fs::write(dep_fp.join("lib-dep.json"), r#"{"deps":[]}"#).unwrap();
        make(&debug.join("deps/libdep-1111111111111111.rlib"));
        age(&dep_fp, 30 * DAY);

        // Recent unit depending on `dep`.
        let app_fp = debug.join(".fingerprint/app-2222222222222222");
        make(&app_fp.join("bin-app"));
        fs::write(app_fp.join("bin-app"), "2222222222222222").unwrap();
        fs::write(
            app_fp.join("bin-app.json"),
            format!(r#"{{"deps":[[0,"dep",false,{dep_hash}]]}}"#),
        )
        .unwrap();
        make(&debug.join("deps/app-2222222222222222"));

        // Old unit whose binary is still running: must be guarded and skipped.
        let srv_fp = debug.join(".fingerprint/srv-3333333333333333");
        make(&srv_fp.join("bin-srv"));
        fs::write(srv_fp.join("bin-srv"), "3333333333333333").unwrap();
        fs::write(srv_fp.join("bin-srv.json"), r#"{"deps":[]}"#).unwrap();
        let srv_exe = debug.join("deps/srv-3333333333333333");
        make(&srv_exe);
        age(&srv_fp, 30 * DAY);

        let dirs = vec![BuildDir::inspect(&root, None)];
        let policy = policy();
        let running = Running::of(vec![guard::Process {
            pid: 99,
            exe: srv_exe.clone(),
        }]);
        let cleanup = clean(&dirs, sweep(&policy, &running, true));

        assert!(!stale_fp.exists(), "stale fingerprint should be removed");
        assert!(
            !debug.join("build/stale-0123456789abcdef").exists(),
            "stale build dir should be removed"
        );
        assert!(
            !debug.join("deps/libstale-0123456789abcdef.rlib").exists(),
            "stale rlib should be removed"
        );
        assert!(
            !debug
                .join("deps/stale-0123456789abcdef.0a.1b.rcgu.o")
                .exists(),
            "stale rcgu.o should be removed"
        );
        assert!(dep_fp.exists(), "live dependency fingerprint must stay");
        assert!(
            debug.join("deps/libdep-1111111111111111.rlib").exists(),
            "live dependency rlib must stay"
        );
        assert!(app_fp.exists(), "recent unit must stay");
        assert!(srv_fp.exists(), "running unit fingerprint must stay");
        assert!(srv_exe.exists(), "running unit exe must stay");
        assert!(
            cleanup
                .actions
                .iter()
                .any(|a| a.kind == Kind::IdleUnit && a.path == stale_fp),
            "expected IdleUnit action for stale unit: {:?}",
            cleanup.actions
        );
        assert!(
            cleanup
                .skipped
                .iter()
                .any(|s| s.kind == Kind::IdleUnit && s.path == srv_fp),
            "expected guarded skip for running unit: {:?}",
            cleanup.skipped
        );
    }

    #[test]
    fn keeps_what_a_build_used_after_inspection() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        let unit = debug.join("build/old/0123456789abcdef");
        make(&unit.join("fingerprint/lib-old"));
        make(&debug.join("build/gone/fedcba9876543210/fingerprint/lib-gone"));
        make(&debug.join("incremental/old-1a2b/s-abc/dep-graph.bin"));
        make(&debug.join(".fingerprint/old-0123456789abcdef/lib-old"));
        age(&root, 15 * DAY);
        let dir = BuildDir::inspect(&root, None);
        assert_eq!(run_clean(std::slice::from_ref(&dir), false).len(), 4);

        // Builds since: one unit and the cache are used again, the
        // old-layout files too, and the other unit is gone.
        make(&unit.join("fingerprint/lib-old"));
        make(&debug.join("incremental/old-1a2b/s-abc/dep-graph.bin"));
        make(&debug.join(".fingerprint/old-0123456789abcdef/lib-old"));
        fs::remove_dir_all(debug.join("build/gone")).unwrap();
        let actions = run_clean(&[dir], true);
        assert!(actions.is_empty(), "{actions:?}");
        assert!(unit.exists() && debug.join("incremental/old-1a2b").exists());
        assert!(debug.join(".fingerprint").exists());
    }

    #[test]
    fn cleans_a_build_dir_inspected_without_scans() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        make(&root.join("debug/incremental/old-1a2b/s-abc/dep-graph.bin"));
        make(&root.join("debug/build/new/fedcba9876543210/fingerprint/lib-new"));
        age(&root.join("debug/incremental"), 30 * DAY);
        let mut dir = BuildDir::inspect(&root, None);
        dir.scans.clear();
        let actions = run_clean(&[dir], true);
        assert_eq!(
            actions.iter().map(|a| a.kind).collect::<Vec<_>>(),
            [Kind::IdleIncremental]
        );
    }

    #[test]
    fn goes_by_the_access_times_a_ci_job_saved_until_they_are_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        let unit = debug.join("build/old/0123456789abcdef");
        make(&unit.join("fingerprint/lib-old"));
        make(&unit.join("out/libold.rlib"));
        make(&debug.join(".fingerprint/old-fedcba9876543210/lib-old"));
        make(&debug.join("build/new/fedcba9876543210/fingerprint/lib-new"));
        age(&root, 30 * DAY);
        // Built a month ago, read yesterday, then `ci start` reset the
        // access times and the job failed before `ci trim`.
        let yesterday = ledger::now_secs() - 86_400;
        fs::write(
            root.join(".cargo-steward-ci-atimes"),
            format!(
                "{yesterday}\tdebug/build/old/0123456789abcdef/fingerprint\n\
                 {yesterday}\tdebug/.fingerprint/old-fedcba9876543210\n"
            ),
        )
        .unwrap();
        for file in [
            unit.join("fingerprint/lib-old"),
            debug.join(".fingerprint/old-fedcba9876543210/lib-old"),
        ] {
            File::open(&file)
                .unwrap()
                .set_times(FileTimes::new().set_accessed(UNIX_EPOCH))
                .unwrap();
        }

        let dir = BuildDir::inspect(&root, None);
        assert!(dir.idle_for(SystemTime::now()) < 2 * DAY, "{dir:?}");
        let actions = run_clean(&[dir], true);
        // Only the unit no build used for a month.
        assert_eq!(
            actions.iter().map(|a| a.kind).collect::<Vec<_>>(),
            [Kind::IdleUnit],
            "{actions:?}"
        );
        assert!(unit.exists());
        assert!(debug.join(".fingerprint/old-fedcba9876543210").exists());
        assert!(!debug.join("build/new/fedcba9876543210").exists());
    }

    #[test]
    fn removes_old_layout_files_once_the_new_layout_takes_over() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        make(&debug.join(".fingerprint/app-0123456789abcdef/bin-app"));
        make(&debug.join("deps/app-0123456789abcdef"));
        make(&debug.join("build/serde-0123456789abcdef/build-script-build"));
        age(&debug.join(".fingerprint"), 5 * DAY);
        make(&debug.join("build/app/fedcba9876543210/fingerprint/bin-app"));
        make(&debug.join("app"));

        let dirs = vec![BuildDir::inspect(&root, None)];
        let actions = run_clean(&dirs, true);
        assert!(
            actions.iter().all(|a| a.kind == Kind::LegacyLayout),
            "{actions:?}"
        );
        assert_eq!(actions.len(), 3);
        assert!(!debug.join("deps").exists());
        assert!(!debug.join(".fingerprint").exists());
        assert!(!debug.join("build/serde-0123456789abcdef").exists());
        assert!(debug.join("build/app/fedcba9876543210").exists());
        assert!(debug.join("app").exists());
    }

    #[test]
    fn keeps_old_layout_files_an_older_toolchain_still_uses() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        make(&debug.join(".fingerprint/app-0123456789abcdef/bin-app"));
        make(&debug.join("deps/app-0123456789abcdef"));
        make(&debug.join("build/app/fedcba9876543210/fingerprint/bin-app"));
        let dirs = vec![BuildDir::inspect(&root, None)];
        assert!(run_clean(&dirs, true).is_empty());
        assert!(debug.join("deps").exists());
    }

    #[test]
    fn removes_orphaned_and_idle_build_dirs_but_not_pinned_or_busy_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let orphan = build_dir(tmp.path(), "orphan");
        make(&orphan.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        let idle = build_dir(tmp.path(), "idle");
        make(&idle.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        let pinned = build_dir(tmp.path(), "pinned");
        make(&pinned.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        make(&pinned.join(PIN_FILE));
        let busy = build_dir(tmp.path(), "busy");
        make(&busy.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        age(&orphan, 3 * DAY);
        age(&idle, 40 * DAY);
        age(&pinned, 40 * DAY);
        age(&busy, 40 * DAY);
        let held = fsutil::lock_profile(&busy.join("debug"));
        assert!(matches!(held, Lock::Held(_)));

        let info = RootInfo {
            last_used: ledger::now_secs() - 3 * 86_400,
            workspaces: BTreeSet::from([tmp.path().join("deleted-worktree")]),
            compile_ms: 0,
            linked: BTreeMap::new(),
        };
        let dirs = vec![
            BuildDir::inspect(&orphan, Some(&info)),
            BuildDir::inspect(&idle, None),
            BuildDir::inspect(&pinned, None),
            BuildDir::inspect(&busy, None),
        ];
        let actions = run_clean(&dirs, true);
        let kinds: Vec<(Kind, PathBuf)> =
            actions.iter().map(|a| (a.kind, a.path.clone())).collect();
        assert_eq!(
            kinds,
            [(Kind::Orphaned, orphan.clone()), (Kind::Idle, idle.clone())]
        );
        assert!(!orphan.exists() && !idle.exists());
        assert!(pinned.exists() && busy.exists());
        assert_eq!(
            fsutil::entries(tmp.path())
                .filter(|(n, _)| n.starts_with(fsutil::TRASH_PREFIX))
                .count(),
            0
        );
    }

    #[test]
    fn removes_at_once_a_build_dir_whose_worktrees_git_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let common = base.join("repo/.git");
        for dir in ["objects", "refs", "worktrees/listed"] {
            fs::create_dir_all(common.join(dir)).unwrap();
        }
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        // Deleted, and git still lists it: prunable, not certain.
        fs::write(
            common.join("worktrees/listed/gitdir"),
            format!("{}\n", base.join("wts/listed/.git").display()),
        )
        .unwrap();
        let linked = |name: &str| Linked {
            admin: common.join("worktrees").join(name),
            worktree: base.join("wts").join(name),
        };
        let info = |names: &[&str], unknown: bool| {
            let mut info = RootInfo {
                last_used: ledger::now_secs(),
                ..RootInfo::default()
            };
            for name in names {
                let workspace = base.join("wts").join(name).join("crate");
                info.workspaces.insert(workspace.clone());
                info.linked.insert(workspace, linked(name));
            }
            if unknown {
                info.workspaces.insert(base.join("loose"));
            }
            info
        };
        let mut dirs = Vec::new();
        for (name, info) in [
            ("removed", info(&["a", "b"], false)),
            ("mixed", info(&["c"], true)),
            ("listed", info(&["listed"], false)),
        ] {
            let root = build_dir(&base, name);
            make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
            dirs.push(BuildDir::inspect(&root, Some(&info)));
        }
        assert!(dirs[0].dropped_by_git());
        assert!(!dirs[1].dropped_by_git() && dirs[1].orphaned());
        assert!(!dirs[2].dropped_by_git() && dirs[2].orphaned());
        let actions = run_clean(&dirs, true);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0].kind, Kind::Orphaned);
        assert!(actions[0].note.starts_with("worktrees removed from git"));
        assert!(!base.join("removed").exists());
        assert!(base.join("mixed").exists() && base.join("listed").exists());
    }

    #[test]
    fn removes_superseded_incremental_sessions_and_keeps_the_live_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let cache = root.join("debug/incremental/app-1a2b");
        make(&root.join("debug/.fingerprint/app-0123456789abcdef/bin-app"));
        make(&cache.join("s-h1aaaa-xyz1-3abc/dep-graph.bin"));
        make(&cache.join("s-h1aaaa-xyz1.lock"));
        make(&cache.join("s-h2bbbb-xyz2-4def/dep-graph.bin"));
        make(&cache.join("s-h2bbbb-xyz2.lock"));
        age(&cache.join("s-h1aaaa-xyz1-3abc"), Duration::from_secs(3600));

        let dirs = vec![BuildDir::inspect(&root, None)];
        let actions = run_clean(&dirs, true);
        let kinds: Vec<Kind> = actions.iter().map(|a| a.kind).collect();
        assert_eq!(kinds, [Kind::OldSessions]);
        assert!(!cache.join("s-h1aaaa-xyz1-3abc").exists());
        assert!(!cache.join("s-h1aaaa-xyz1.lock").exists());
        assert!(cache.join("s-h2bbbb-xyz2-4def/dep-graph.bin").exists());
        assert!(cache.join("s-h2bbbb-xyz2.lock").exists());
    }

    #[test]
    fn a_dry_run_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let idle = build_dir(tmp.path(), "idle");
        make(&idle.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        age(&idle, 40 * DAY);
        let dirs = vec![BuildDir::inspect(&idle, None)];
        let actions = run_clean(&dirs, false);
        assert_eq!(actions.len(), 1);
        assert!(idle.exists());
    }

    fn sweep<'a>(policy: &'a Policy, running: &'a Running, apply: bool) -> Sweep<'a> {
        Sweep {
            policy,
            running,
            now: SystemTime::now(),
            apply,
        }
    }

    fn set_modified(path: &Path, age: Duration) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
    }

    #[test]
    fn keeps_stale_objects_within_the_object_grace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let out = root.join("debug/build/app/0123456789abcdef/out");
        make(&root.join("debug/build/app/0123456789abcdef/fingerprint/bin-app"));
        let minute = Duration::from_secs(60);
        for (invocation, age) in [
            ("0hour", 60 * minute),
            ("0five", 5 * minute),
            ("0now", minute / 60),
        ] {
            let path = out.join(format!("app.x.{invocation}.rcgu.o"));
            make(&path);
            set_modified(&path, age);
        }
        let dirs = vec![BuildDir::inspect(&root, None)];
        let actions = run_clean(&dirs, true);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0].files, 1);
        assert!(!out.join("app.x.0hour.rcgu.o").exists());
        assert!(out.join("app.x.0five.rcgu.o").exists());

        // With no grace, only the newest compile's objects stay.
        let mut policy = policy();
        policy.object_grace = Duration::ZERO;
        let running = Running::default();
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        assert_eq!(cleanup.actions.len(), 1);
        assert!(!out.join("app.x.0five.rcgu.o").exists());
        assert!(out.join("app.x.0now.rcgu.o").exists());
    }

    #[test]
    fn keeps_stale_objects_within_the_grace_only_for_running_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let unit = root.join("debug/build/app/0123456789abcdef");
        let out = unit.join("out");
        make(&unit.join("fingerprint/bin-app"));
        make(&out.join("app"));
        let minute = Duration::from_secs(60);
        let replaced = |invocation: &str, age: Duration| {
            let path = out.join(format!("app.x.{invocation}.rcgu.o"));
            make(&path);
            set_modified(&path, age);
        };
        replaced("0five", 5 * minute);
        replaced("0now", minute / 60);
        let dirs = vec![BuildDir::inspect(&root, None)];
        let policy = policy();

        // The binary runs: its objects stay for the grace.
        let running = Running::of(vec![guard::Process {
            pid: 7,
            exe: out.join("app"),
        }]);
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        assert!(cleanup.actions.is_empty(), "{:?}", cleanup.actions);
        assert!(out.join("app.x.0five.rcgu.o").exists());

        // Nothing runs from it: only the newest compile's objects stay.
        let running = Running::of(vec![guard::Process {
            pid: 7,
            exe: root.join("debug/other"),
        }]);
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        assert_eq!(cleanup.actions.len(), 1, "{:?}", cleanup.actions);
        assert!(!out.join("app.x.0five.rcgu.o").exists());
        assert!(out.join("app.x.0now.rcgu.o").exists());
    }

    #[test]
    fn keeps_units_caches_and_old_layout_files_programs_run_from() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        make(&debug.join(".fingerprint/app-0123456789abcdef/bin-app"));
        make(&debug.join("deps/app-0123456789abcdef"));
        age(&debug.join(".fingerprint"), 5 * DAY);
        make(&debug.join("build/old/0123456789abcdef/fingerprint/lib-old"));
        make(&debug.join("build/old/0123456789abcdef/out/old-tool"));
        make(&debug.join("build/gone/fedcba9876543210/fingerprint/lib-gone"));
        age(&debug.join("build/old"), 30 * DAY);
        age(&debug.join("build/gone"), 30 * DAY);
        make(&debug.join("incremental/old-1a2b/s-abc/dep-graph.bin"));
        age(&debug.join("incremental"), 30 * DAY);

        let running = Running::of(vec![
            guard::Process {
                pid: 7,
                exe: debug.join("deps/app-0123456789abcdef"),
            },
            guard::Process {
                pid: 8,
                exe: debug.join("build/old/0123456789abcdef/out/old-tool"),
            },
        ]);
        let dirs = vec![BuildDir::inspect(&root, None)];
        let policy = policy();
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        let mut kept: Vec<(Kind, PathBuf)> = cleanup
            .skipped
            .iter()
            .map(|s| (s.kind, s.path.clone()))
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                (Kind::LegacyLayout, debug.join("deps")),
                (Kind::IdleUnit, debug.join("build/old/0123456789abcdef")),
            ]
        );
        assert!(debug.join("deps").exists());
        assert!(debug.join("build/old/0123456789abcdef").exists());
        // What no program runs from goes as before.
        assert!(!debug.join(".fingerprint").exists());
        assert!(!debug.join("build/gone/fedcba9876543210").exists());
        assert!(!debug.join("incremental/old-1a2b").exists());
    }

    fn dated(root: &str, idle_days: u32, compile_ms: u64) -> BuildDir {
        BuildDir {
            root: PathBuf::from(root),
            profiles: Vec::new(),
            last_used: SystemTime::now() - idle_days * DAY,
            workspaces: BTreeSet::new(),
            pinned: false,
            device: None,
            compile_ms,
            linked: Default::default(),
            scans: Vec::new(),
        }
    }

    fn order(candidates: &[(BuildDir, u64)]) -> Vec<&str> {
        let refs = candidates.iter().map(|(d, b)| (d, *b)).collect();
        eviction_order(refs, SystemTime::now())
            .into_iter()
            .map(|(d, _)| d.root.to_str().unwrap())
            .collect()
    }

    #[test]
    fn evicts_the_cheapest_bytes_to_rebuild_first() {
        const GIB: u64 = 1 << 30;
        let minute = 60_000;
        // Alike but for idle time: least recently used first.
        assert_eq!(
            order(&[
                (dated("/recent", 2, 10 * minute), 10 * GIB),
                (dated("/old", 9, 10 * minute), 10 * GIB),
            ]),
            ["/old", "/recent"]
        );
        // Alike but for size: the bigger one frees more per rebuild.
        assert_eq!(
            order(&[
                (dated("/small", 5, 10 * minute), GIB),
                (dated("/big", 5, 10 * minute), 40 * GIB),
            ]),
            ["/big", "/small"]
        );
        // An hour of compiling outweighs being a little older.
        assert_eq!(
            order(&[
                (dated("/costly", 6, 60 * minute), 10 * GIB),
                (dated("/cheap", 4, minute), 10 * GIB),
            ]),
            ["/cheap", "/costly"]
        );
        // Without any compile times, idle time × size decides.
        assert_eq!(
            order(&[
                (dated("/a", 3, 0), 10 * GIB),
                (dated("/b", 10, 0), 2 * GIB),
                (dated("/c", 4, 0), 10 * GIB),
            ]),
            ["/c", "/a", "/b"]
        );
    }

    #[test]
    fn a_dir_without_compile_times_costs_what_others_do_per_byte() {
        const GIB: u64 = 1 << 30;
        let minute = 60_000;
        // Without the estimate the unknown one would score as free to
        // rebuild and go first; at the others' rate it sits between them.
        assert_eq!(
            order(&[
                (dated("/known-cheap", 5, minute), 10 * GIB),
                (dated("/unknown", 5, 0), 10 * GIB),
                (dated("/known-costly", 5, 30 * minute), 10 * GIB),
            ]),
            ["/known-cheap", "/unknown", "/known-costly"]
        );
    }

    #[test]
    fn low_space_eviction_keeps_pins_recent_dirs_and_running_programs() {
        let tmp = tempfile::tempdir().unwrap();
        let mut dirs = Vec::new();
        let mut info = BTreeMap::new();
        for (name, idle_days, compile_ms) in [
            ("costly", 5, 3_600_000),
            ("cheap", 3, 1_000),
            ("running", 6, 1_000),
            ("recent", 0, 1_000),
            ("pinned", 8, 1_000),
        ] {
            let root = build_dir(tmp.path(), name);
            make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
            make(&root.join("debug/deps/liba-0123456789abcdef.rlib"));
            if name == "pinned" {
                make(&root.join(PIN_FILE));
            }
            if idle_days > 0 {
                age(&root, idle_days * DAY);
            }
            info.insert(
                name,
                RootInfo {
                    last_used: ledger::now_secs() - u64::from(idle_days) * 86_400,
                    workspaces: BTreeSet::new(),
                    compile_ms,
                    linked: BTreeMap::new(),
                },
            );
            dirs.push(BuildDir::inspect(&root, info.get(name)));
        }
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        policy.target_free = u64::MAX / 2;
        let running = Running::of(vec![guard::Process {
            pid: 9,
            exe: tmp.path().join("running/debug/app"),
        }]);
        let cleanup = clean(&dirs, sweep(&policy, &running, false));
        let removed: Vec<(Kind, PathBuf)> = cleanup
            .actions
            .iter()
            .map(|a| (a.kind, a.path.clone()))
            .collect();
        assert_eq!(
            removed,
            [
                (Kind::LowSpace, tmp.path().join("cheap")),
                (Kind::LowSpace, tmp.path().join("costly")),
            ]
        );
        let kept: Vec<(Kind, PathBuf)> = cleanup
            .skipped
            .iter()
            .map(|s| (s.kind, s.path.clone()))
            .collect();
        assert_eq!(kept, [(Kind::LowSpace, tmp.path().join("running"))]);
    }

    #[test]
    fn every_kind_has_its_own_description() {
        let kinds = [
            Kind::StaleObjects,
            Kind::OldSessions,
            Kind::LegacyLayout,
            Kind::IdleIncremental,
            Kind::IdleUnit,
            Kind::Orphaned,
            Kind::Idle,
            Kind::LowSpace,
            Kind::Requested,
            Kind::RoutedTmp,
            Kind::LeftoverTmp,
        ];
        let described: BTreeSet<&str> = kinds.iter().map(|k| k.describe()).collect();
        assert_eq!(described.len(), kinds.len());
    }

    #[test]
    fn removes_routed_tmp_dirs_left_without_their_build_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let config = config::Config {
            target_root: Some(base.join("{label}/cargo")),
            tmp_root: Some(base.join("{label}/tmp")),
            ..config::Config::default()
        };
        let repo = "proj-0123456789";
        let tmp_of = |key: &str| base.join("proj/tmp").join(repo).join(key);
        fs::create_dir_all(base.join("proj/cargo").join(repo).join("live")).unwrap();
        for key in ["live", "old", "recent", "built", "busy"] {
            make(&tmp_of(key).join("t/file"));
        }
        // Tests' cargo build directories inside two of them, one of which a
        // build holds.
        for key in ["built", "busy"] {
            let inner = tmp_of(key).join("case/target");
            make(&inner.join(".rustc_info.json"));
            make(&inner.join("debug/.cargo-lock"));
        }
        let held = fsutil::lock_profile(&tmp_of("busy").join("case/target/debug"));
        assert!(matches!(held, Lock::Held(_)));
        for key in ["live", "old", "built", "busy"] {
            age(&tmp_of(key), 3 * DAY);
        }
        let policy = policy();
        let running = Running::default();
        let listed = |cleanup: &Cleanup| {
            let mut paths: Vec<PathBuf> = cleanup.actions.iter().map(|a| a.path.clone()).collect();
            paths.sort();
            paths
        };

        let preview = remove_leftover_tmp_dirs(&config, sweep(&policy, &running, false));
        assert_eq!(
            listed(&preview),
            [tmp_of("built"), tmp_of("busy"), tmp_of("old")]
        );
        assert!(preview.actions[0].note.contains(" is gone"));
        assert!(tmp_of("old").exists());

        let applied = remove_leftover_tmp_dirs(&config, sweep(&policy, &running, true));
        assert_eq!(listed(&applied), [tmp_of("built"), tmp_of("old")]);
        assert!(!tmp_of("old").exists() && !tmp_of("built").exists());
        // Its build dir exists, it changed lately, or a build holds what's
        // inside it: kept.
        assert!(tmp_of("live").exists() && tmp_of("recent").exists());
        assert!(tmp_of("busy").exists());
        drop(held);
    }

    #[test]
    fn backs_off_while_low_space_cleanups_free_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: tmp.path().to_path_buf(),
        };
        let policy = policy();
        let minute = Duration::from_secs(60);
        assert_eq!(low_space_recheck(&paths, &policy), 5 * minute);
        let mut waits = Vec::new();
        for _ in 0..5 {
            note_low_space(&paths, &policy, true, false);
            waits.push(low_space_recheck(&paths, &policy));
        }
        // Doubling, up to `gc-interval`.
        assert_eq!(
            waits,
            [
                10 * minute,
                20 * minute,
                40 * minute,
                60 * minute,
                60 * minute
            ]
        );
        // A cleanup that freed space, or found none low, starts over.
        note_low_space(&paths, &policy, true, true);
        assert_eq!(low_space_recheck(&paths, &policy), 5 * minute);
        note_low_space(&paths, &policy, true, false);
        note_low_space(&paths, &policy, false, false);
        assert!(!paths.gc_backoff().exists());
        // What can't be read, or is out of range, is taken in range.
        fs::write(paths.gc_backoff(), "later\n").unwrap();
        assert_eq!(low_space_recheck(&paths, &policy), 5 * minute);
        fs::write(paths.gc_backoff(), "999999\n").unwrap();
        assert_eq!(low_space_recheck(&paths, &policy), policy.gc_interval);
        fs::write(paths.gc_backoff(), "1\n").unwrap();
        assert_eq!(low_space_recheck(&paths, &policy), 5 * minute);
    }

    #[test]
    fn signed_sizes_keep_their_sign() {
        assert_eq!(signed(-2048), format!("-{}", human(2048)));
        assert_eq!(signed(2048), human(2048));
        assert_eq!(signed(i128::MAX), human(u64::MAX));
    }

    #[test]
    fn a_build_dir_with_nothing_built_is_dated_by_its_own_time() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        age(&root, 3 * DAY);
        let dir = BuildDir::inspect(&root, None);
        let idle = dir.idle_for(SystemTime::now());
        assert!(idle > 2 * DAY && idle < 4 * DAY, "{idle:?}");
    }

    #[test]
    fn inventory_merges_entries_recorded_against_a_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = build_dir(&base, "target");
        make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        let paths = Paths {
            home: base.join("home"),
        };
        let mut recorded = Registry::default();
        recorded.roots.insert(
            root.join("debug"),
            RootInfo {
                last_used: 5,
                workspaces: [base.join("gone")].into(),
                compile_ms: 7,
                linked: BTreeMap::new(),
            },
        );
        recorded.roots.insert(
            root.clone(),
            RootInfo {
                last_used: 9,
                workspaces: Default::default(),
                compile_ms: 1,
                linked: BTreeMap::new(),
            },
        );
        // An entry whose directory is gone is dropped.
        recorded
            .roots
            .insert(base.join("missing"), RootInfo::default());
        ledger::save(&paths, &recorded).unwrap();

        let (registry, dirs) = inventory(&paths, &[], true).unwrap();
        assert_eq!(registry.roots.len(), 1);
        let info = &registry.roots[&root];
        assert_eq!(info.last_used, 9);
        assert_eq!(info.compile_ms, 8);
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].orphaned());
        // The merged registry was saved.
        assert_eq!(ledger::load(&paths), registry);
    }

    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn stale_objects_of_several_units_are_counted_together() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let out = root.join("debug/build/app/0123456789abcdef/out");
        make(&root.join("debug/build/app/0123456789abcdef/fingerprint/bin-app"));
        for unit in ["app-aaaa", "lib-bbbb"] {
            for (invocation, age) in [("0old", 3600), ("0new", 0)] {
                let path = out.join(format!("{unit}.x.{invocation}.rcgu.o"));
                make(&path);
                set_modified(&path, Duration::from_secs(age));
            }
        }
        let dirs = vec![BuildDir::inspect(&root, None)];
        let actions = run_clean(&dirs, false);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(actions[0].kind, Kind::StaleObjects);
        assert_eq!(actions[0].files, 2);
        assert_eq!(actions[0].note, "2 units");
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_cannot_be_removed_is_not_reported_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let cache = root.join("debug/incremental/app-1a2b");
        make(&root.join("debug/.fingerprint/app-0123456789abcdef/bin-app"));
        make(&cache.join("s-h1aaaa-xyz1-3abc/dep-graph.bin"));
        make(&cache.join("s-h2bbbb-xyz2-4def/dep-graph.bin"));
        age(&cache.join("s-h1aaaa-xyz1-3abc"), Duration::from_secs(3600));
        let dirs = vec![BuildDir::inspect(&root, None)];
        // Nothing in the cache can be renamed or unlinked.
        set_mode(&cache, 0o555);
        let policy = policy();
        let running = Running::default();
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        set_mode(&cache, 0o755);
        assert!(cleanup.actions.iter().all(|a| a.kind != Kind::OldSessions));
        assert_eq!(cleanup.skipped.len(), 1);
        assert_eq!(cleanup.skipped[0].kind, Kind::OldSessions);
        assert_eq!(cleanup.skipped[0].path, cache.join("s-h1aaaa-xyz1-3abc"));
        assert!(cleanup.skipped[0].reason.contains("failed to remove"));
        assert!(cache.join("s-h1aaaa-xyz1-3abc").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn superseded_session_totals_count_only_successful_removals() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        make(&root.join("debug/.fingerprint/app-0123456789abcdef/bin-app"));
        let locked = root.join("debug/incremental/locked-1a2b");
        let writable = root.join("debug/incremental/writable-3c4d");
        for cache in [&locked, &writable] {
            make(&cache.join("s-h1aaaa-xyz1-3abc/dep-graph.bin"));
            make(&cache.join("s-h2bbbb-xyz2-4def/dep-graph.bin"));
            age(&cache.join("s-h1aaaa-xyz1-3abc"), Duration::from_secs(3600));
        }
        let bytes = fsutil::tree_size(&writable.join("s-h1aaaa-xyz1-3abc"));
        let dirs = vec![BuildDir::inspect(&root, None)];
        set_mode(&locked, 0o555);
        let preview = run_clean(&dirs, false);
        let policy = policy();
        let running = Running::default();
        let cleanup = clean(&dirs, sweep(&policy, &running, true));
        set_mode(&locked, 0o755);

        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].note, "2 sessions");
        assert_eq!(preview[0].bytes, 2 * bytes);
        assert_eq!(cleanup.actions.len(), 1);
        assert_eq!(cleanup.actions[0].kind, Kind::OldSessions);
        assert_eq!(cleanup.actions[0].note, "1 sessions");
        assert_eq!(cleanup.actions[0].bytes, bytes);
        assert_eq!(cleanup.skipped.len(), 1);
        assert!(locked.join("s-h1aaaa-xyz1-3abc").is_dir());
        assert!(!writable.join("s-h1aaaa-xyz1-3abc").exists());
        assert!(writable.join("s-h2bbbb-xyz2-4def/dep-graph.bin").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_build_dir_that_cannot_be_removed_is_not_reported_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("locked");
        let root = build_dir(&parent, "target");
        make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        age(&root, 400 * DAY);
        let dirs = vec![BuildDir::inspect(&root, None)];
        set_mode(&parent, 0o555);
        let actions = run_clean(&dirs, true);
        set_mode(&parent, 0o755);
        assert!(actions.iter().all(|a| a.path != root), "{actions:?}");
        assert!(root.exists());
    }

    #[test]
    fn volumes_skip_paths_without_a_device() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        assert!(Volume::measure_paths([missing.as_path()]).is_empty());
    }

    #[test]
    fn low_space_skips_a_volume_it_cannot_measure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        age(&root, 3 * DAY);
        let dir = BuildDir::inspect(&root, None);
        assert!(dir.device.is_some());
        fs::remove_dir_all(tmp.path()).unwrap();
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        policy.target_free = u64::MAX / 2;
        let running = Running::default();
        let cleanup = free_space(
            &[dir],
            &BTreeSet::new(),
            &[],
            sweep(&policy, &running, false),
            &fsutil::free_space,
        );
        assert!(cleanup.actions.is_empty());
    }

    /// Low-space dirs: `n` build dirs idle for a few days.
    fn low_space_dirs(parent: &Path, n: usize) -> Vec<BuildDir> {
        (0..n)
            .map(|i| {
                let root = build_dir(parent, &format!("t{i}"));
                make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
                age(&root, (3 + i as u32) * DAY);
                BuildDir::inspect(&root, None)
            })
            .collect()
    }

    #[test]
    fn low_space_stops_once_the_target_is_met() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = low_space_dirs(tmp.path(), 2);
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        // Already above the target: nothing is evicted.
        policy.target_free = 0;
        let running = Running::default();
        let cleanup = free_space(
            &dirs,
            &BTreeSet::new(),
            &[],
            sweep(&policy, &running, true),
            &fsutil::free_space,
        );
        assert!(cleanup.actions.is_empty(), "{:?}", cleanup.actions);
        assert!(dirs.iter().all(|d| d.root.exists()));
    }

    #[test]
    fn low_space_rereads_free_space_after_each_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = low_space_dirs(tmp.path(), 2);
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        policy.target_free = u64::MAX / 2;
        let running = Running::default();
        let cleanup = free_space(
            &dirs,
            &BTreeSet::new(),
            &[],
            sweep(&policy, &running, true),
            &fsutil::free_space,
        );
        // The disk never gets that free, so both go.
        assert_eq!(cleanup.actions.len(), 2, "{:?}", cleanup.actions);
        assert!(cleanup.actions.iter().all(|a| a.kind == Kind::LowSpace));
        assert!(dirs.iter().all(|d| !d.root.exists()));
    }

    /// A new-layout unit `build/<pkg>/<hash>/` whose fingerprint records its
    /// own hash and its dependencies', as cargo writes them.
    fn unit(profile: &Path, pkg: &str, hash: u64, deps: &[u64], json: Option<&str>) -> PathBuf {
        let dir = profile.join(format!("build/{pkg}/{hash:016x}"));
        let fingerprint = dir.join("fingerprint");
        fs::create_dir_all(&fingerprint).unwrap();
        let hex: String = hash
            .to_le_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        fs::write(fingerprint.join(format!("lib-{pkg}")), hex).unwrap();
        let deps: Vec<String> = deps
            .iter()
            .map(|d| format!("[7,\"{pkg}\",false,{d}]"))
            .collect();
        let record = json.map_or_else(
            || format!("{{\"deps\":[{}]}}", deps.join(",")),
            str::to_owned,
        );
        fs::write(fingerprint.join(format!("lib-{pkg}.json")), record).unwrap();
        make(&fingerprint.join("invoked.timestamp"));
        make(&dir.join(format!("out/lib{pkg}.rlib")));
        dir
    }

    #[test]
    fn keeps_old_units_that_a_recent_one_was_built_from() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        // With `--target`, build scripts and their dependencies are the
        // host's: another profile.
        let target = root.join("aarch64-apple-darwin/debug");
        let host = root.join("debug");
        let app = unit(&target, "app", 1, &[2], None);
        let serde = unit(&target, "serde", 2, &[3], None);
        let script = unit(&host, "serde", 3, &[4], None);
        let cc = unit(&host, "cc", 4, &[], None);
        let dead = unit(&target, "old", 5, &[2], None);
        for old in [&serde, &script, &cc, &dead] {
            age(old, 30 * DAY);
        }
        let dirs = vec![BuildDir::inspect(&root, None)];
        let removed: Vec<PathBuf> = run_clean(&dirs, true)
            .into_iter()
            .filter(|a| a.kind == Kind::IdleUnit)
            .map(|a| a.path)
            .collect();
        assert_eq!(removed, [dead]);
        for kept in [&app, &serde, &script, &cc] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    #[test]
    fn an_unreadable_fingerprint_in_use_keeps_every_unit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        unit(&debug, "app", 1, &[], Some("{\"deps\": [tru"));
        let dead = unit(&debug, "old", 2, &[], None);
        age(&dead, 30 * DAY);
        let dirs = vec![BuildDir::inspect(&root, None)];
        assert!(run_clean(&dirs, true).is_empty());
        assert!(dead.exists());

        // One nothing uses doesn't matter: what it depended on is unknown,
        // but nothing in use needs it.
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        let debug = root.join("debug");
        unit(&debug, "app", 1, &[], None);
        let dead = unit(&debug, "old", 2, &[], Some("not json"));
        age(&dead, 30 * DAY);
        let dirs = vec![BuildDir::inspect(&root, None)];
        let kinds: Vec<Kind> = run_clean(&dirs, true).iter().map(|a| a.kind).collect();
        assert_eq!(kinds, [Kind::IdleUnit]);
        assert!(!dead.exists());
    }

    #[test]
    fn only_an_applied_cleanup_finishes_interrupted_removals() {
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        // Left by a cleanup that died (pid 0 is never a running cleanup).
        let leftover = root.join(format!("{}deps-0-3", fsutil::TRASH_PREFIX));
        make(&leftover.join("libx.rlib"));
        let dirs = vec![BuildDir::inspect(&root, None)];
        assert!(
            dirs[0]
                .profiles
                .iter()
                .all(|p| !p.path.starts_with(&leftover)),
            "trash isn't a profile"
        );
        run_clean(&dirs, false);
        assert!(leftover.exists(), "a preview changes nothing");
        run_clean(&dirs, true);
        assert!(!leftover.exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupted_removal_leaves_its_trash_where_cleanup_looks() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: plain syscall with no arguments.
        if unsafe { libc::geteuid() } == 0 {
            return; // Permissions don't stop root.
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = build_dir(tmp.path(), "target");
        make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        let cache = root.join("debug/incremental/old-1a2b");
        let stuck = cache.join("s-abc/stuck");
        make(&stuck.join("file"));
        age(&cache, 30 * DAY);
        // Deleting the cache fails partway, as when cleanup is interrupted.
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o555)).unwrap();
        let dirs = vec![BuildDir::inspect(&root, None)];
        run_clean(&dirs, true);
        let trash = |dir: &Path| -> Vec<PathBuf> {
            fsutil::entries(dir)
                .filter(|(n, _)| n.starts_with(fsutil::TRASH_PREFIX))
                .map(|(_, p)| p)
                .collect()
        };
        assert!(trash(&root.join("debug/incremental")).is_empty());
        let left = trash(&root);
        assert_eq!(left.len(), 1, "{left:?}");
        for dir in [&left[0], &left[0].join("s-abc/stuck")] {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
        // Simulate the next process after the interrupted owner has exited.
        fs::rename(&left[0], root.join(".steward-trash-old-0-0")).unwrap();
        // The next cleanup finishes it.
        run_clean(&[BuildDir::inspect(&root, None)], true);
        assert!(trash(&root).is_empty());
    }

    #[test]
    fn a_profile_a_build_started_after_inspection_keeps_the_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let idle = build_dir(tmp.path(), "idle");
        make(&idle.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
        age(&idle, 40 * DAY);
        let dirs = vec![BuildDir::inspect(&idle, None)];
        // `cargo build --release` starts once cleanup has looked.
        fs::create_dir_all(idle.join("release")).unwrap();
        let held = fsutil::lock_profile(&idle.join("release"));
        assert!(matches!(held, Lock::Held(_)));
        assert!(run_clean(&dirs, true).is_empty());
        assert!(idle.join("release").exists());
        drop(held);
    }

    /// Idle build directories holding `bytes` of unshared data each.
    fn sized_dirs(parent: &Path, names: &[&str], bytes: usize) -> Vec<BuildDir> {
        names
            .iter()
            .map(|name| {
                let root = build_dir(parent, name);
                make(&root.join("debug/.fingerprint/a-0123456789abcdef/lib-a"));
                fs::create_dir_all(root.join("debug/deps")).unwrap();
                fs::write(root.join("debug/deps/liba.rlib"), vec![1u8; bytes]).unwrap();
                age(&root, 5 * DAY);
                BuildDir::inspect(&root, None)
            })
            .collect()
    }

    #[test]
    fn low_space_eviction_stops_when_removals_free_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = sized_dirs(tmp.path(), &["a", "b", "c", "d"], 4 << 20);
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        policy.target_free = u64::MAX / 2;
        let running = Running::default();
        // Local snapshots keep what's deleted: free space never moves.
        let stuck = |_: &Path| Some(1 << 30);
        let cleanup = free_space(
            &dirs,
            &BTreeSet::new(),
            &[],
            sweep(&policy, &running, true),
            &stuck,
        );
        assert_eq!(cleanup.actions.len(), 2, "{:?}", cleanup.actions);
        assert_eq!(cleanup.skipped.len(), 1);
        assert!(
            cleanup.skipped[0].reason.contains("isn't freeing space"),
            "{:?}",
            cleanup.skipped
        );
        assert_eq!(dirs.iter().filter(|d| d.root.exists()).count(), 2);

        // When each removal frees what it should, it goes on to the target.
        let tmp = tempfile::tempdir().unwrap();
        let dirs = sized_dirs(tmp.path(), &["a", "b", "c"], 4 << 20);
        let parent = tmp.path().to_path_buf();
        let freeing = move |_: &Path| {
            let left = fsutil::entries(&parent).count() as u64;
            Some((10 - left) << 22)
        };
        policy.target_free = 9 << 22;
        let cleanup = free_space(
            &dirs,
            &BTreeSet::new(),
            &[],
            sweep(&policy, &running, true),
            &freeing,
        );
        assert!(cleanup.skipped.is_empty(), "{:?}", cleanup.skipped);
        assert_eq!(cleanup.actions.len(), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn low_space_eviction_weighs_clones_by_what_removing_them_frees() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = sized_dirs(tmp.path(), &["main", "unique"], 8 << 20);
        let main = tmp.path().join("main");
        let seeded = tmp.path().join("seeded");
        if crate::seed::clone::clone_tree(&main, &seeded).ok()
            != Some(crate::seed::clone::Cloned::Done)
        {
            return; // Not APFS.
        }
        fs::File::open(main.join("debug/deps/liba.rlib"))
            .unwrap()
            .sync_all()
            .unwrap();
        let mut dirs = dirs;
        dirs.push(BuildDir::inspect(&seeded, None));
        let mut policy = policy();
        policy.min_free = u64::MAX / 2;
        policy.target_free = u64::MAX / 2;
        let running = Running::default();
        let cleanup = clean(&dirs, sweep(&policy, &running, false));
        let order: Vec<PathBuf> = cleanup
            .actions
            .iter()
            .filter(|a| a.kind == Kind::LowSpace)
            .map(|a| a.path.clone())
            .collect();
        // `du` counts the clones in full; only the unique one frees its size.
        assert_eq!(order.first(), Some(&tmp.path().join("unique")), "{order:?}");
    }

    #[test]
    fn keeps_the_history_of_build_dirs_on_an_unmounted_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let volumes = base.join("Volumes");
        fs::create_dir_all(volumes.join("Mounted/ws")).unwrap();
        let containers = [volumes.to_str().unwrap()];
        let info = RootInfo {
            last_used: 5,
            workspaces: [base.join("ws")].into(),
            compile_ms: 7,
            linked: BTreeMap::new(),
        };
        let mut recorded = Registry::default();
        // Its volume isn't mounted: kept.
        let away = volumes.join("Scratch/cargo/ws/target");
        // Deleted from a mounted volume, or from anywhere else: dropped.
        let deleted = volumes.join("Mounted/ws/target");
        let elsewhere = base.join("home/ws/target");
        for root in [&away, &deleted, &elsewhere] {
            recorded.roots.insert(root.clone(), info.clone());
        }
        let resolved = resolve_registry(&recorded, &containers);
        assert_eq!(resolved.roots.keys().collect::<Vec<_>>(), [&away]);
        assert_eq!(resolved.roots[&away], info);
        assert!(!on_missing_volume(&elsewhere, &containers));
    }

    #[test]
    fn strips_cargo_download_caches_from_recorded_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let cargo_home = base.join("cargo-home");
        let cached_crate = cargo_home.join("registry/src/index.crates.io-abc/tool-0.1.0");
        fs::create_dir_all(&cached_crate).unwrap();
        let root = build_dir(&base, "target");
        let deleted_ws = base.join("deleted-ws");
        let mut recorded = Registry::default();
        recorded.roots.insert(
            root.clone(),
            RootInfo {
                last_used: 5,
                workspaces: [deleted_ws.clone(), cached_crate].into(),
                compile_ms: 10,
                linked: BTreeMap::new(),
            },
        );
        let resolved = resolve_registry_with(&recorded, &[], Some(&cargo_home));
        let dir = BuildDir::inspect(&root, resolved.roots.get(&root));
        assert_eq!(dir.workspaces, [deleted_ws].into());
        assert!(dir.orphaned());
    }

    #[test]
    fn profile_scan_skips_inactive_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("debug");
        make(&profile.join(".fingerprint/a-0123456789abcdef/lib-a"));
        make(&profile.join("build/b/0123456789abcdef/fingerprint/lib-b"));

        let legacy_only = Profile {
            path: profile.clone(),
            legacy: true,
            v2: false,
        };
        let scan = ProfileScan::read(&legacy_only);
        assert!(scan.legacy_last_used.is_some());
        assert!(scan.units.is_empty());

        let v2_only = Profile {
            path: profile,
            legacy: false,
            v2: true,
        };
        let scan = ProfileScan::read(&v2_only);
        assert!(scan.legacy_last_used.is_none());
        assert_eq!(scan.units.len(), 1);
    }
}
