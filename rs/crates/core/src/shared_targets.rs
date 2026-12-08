//! The host's shared cargo target dirs, one per repo or workspace, and their bounded cleanup.
//!
//! Builds that are not a worker task (a goal spec agent's verify/acceptance build, a packaging
//! script) share one warm target per repo under [`default_root`] (`<cache>/targets/<name>`),
//! instead of an ad-hoc target dir per goal or per task that nothing ever deletes. That is the
//! duplicate-target root cause behind a disk fill: the same crates built into four or more dirs
//! per repo, plus `incremental/` sessions that only grow.
//!
//! [`sweep`] keeps the shared root bounded without a daemon. It runs where the worker runner
//! already cleans up: at runner start and in `hyperpanes worker --prune-cache`.
//!
//! - An `incremental/<crate>-<hash>/` session dir untouched for [`INCREMENTAL_MAX_AGE`] is removed.
//!   Cargo only ever reuses the newest session of a crate it rebuilds; an old one belongs to a
//!   branch, profile or feature set nobody builds any more.
//! - A whole target untouched for [`TARGET_IDLE_MAX_AGE`] is removed: its repo is no longer built.
//! - A target over its size cap ([`TARGET_MAX_BYTES`], `$HYPERPANES_SHARED_TARGET_MAX`, `0` = off)
//!   has whole artifact *units* removed, least recently used first, but only units unused for
//!   [`TARGET_MIN_IDLE`] (`$HYPERPANES_SHARED_TARGET_MIN_IDLE`: `48h`, `2d`, `90m` or plain
//!   seconds). A unit is everything sharing one `<name>-<16 hex>` key in a profile dir:
//!   `deps/<name>-<hash>*` (a `lib` prefix ignored), `build/<name>-<hash>/` and
//!   `.fingerprint/<name>-<hash>/`. Cargo never deletes old variants itself, so a target used
//!   daily would otherwise grow without bound. A unit used within the window is never removed,
//!   even if the target stays over the cap (that is logged).
//! - T13733: a unit unused for [`UNIT_IDLE_MAX_AGE`] (`$HYPERPANES_SHARED_TARGET_UNIT_IDLE`, `0` = off) is
//!   removed whatever the target's size, so a small target does not keep old variants forever.
//! - T13733: all targets together are held to [`TOTAL_MAX_BYTES`] (`$HYPERPANES_SHARED_TARGETS_MAX`, `0` =
//!   off): over it, units are removed least recently used first ACROSS the targets, after each target's own
//!   rules. A target cargo is building in counts toward the total but is not pruned.
//! - Neither ever removes a unit used within [`TARGET_MIN_IDLE`].
//! - A target cargo is building in (a held `<profile>/.cargo-lock` flock) is never touched.
//! - Only a cargo target is touched at all: a dir holding cargo's `CACHEDIR.TAG` signature and a
//!   `debug/` or `release/` profile. Anything else under the root is left alone and reported.
//! - A root that is `/`, the home dir or an ancestor of it is refused: no sweep, one reason. One
//!   wrong `$HYPERPANES_SHARED_TARGETS` must never age out a home's month-old dirs.
//!
//! ```text
//! <root>/<name>/                  one shared CARGO_TARGET_DIR (e.g. targets/app, targets/core)
//!   <profile>/.cargo-lock         cargo's build lock (flock held while it builds)
//!   <profile>/.fingerprint/       touched on every build
//!   <profile>/incremental/<crate>-<hash>/s-…  incremental sessions
//!   <triple>/<profile>/…          the same per cross target
//! ```

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::persistence::paths::cache_dir;
use crate::worktree_store::slot_usage;

/// Env var overriding the shared targets root.
pub const ROOT_ENV: &str = "HYPERPANES_SHARED_TARGETS";

/// An incremental session dir older than this is removed.
pub const INCREMENTAL_MAX_AGE: Duration = Duration::from_secs(3 * 24 * 3600);

/// A whole shared target untouched this long is removed.
pub const TARGET_IDLE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

/// Per-target size cap: over this, least recently used units are pruned.
pub const TARGET_MAX_BYTES: u64 = 40 * (1 << 30);

/// A unit must be unused this long before the size cap may prune it.
pub const TARGET_MIN_IDLE: Duration = Duration::from_secs(2 * 24 * 3600);

/// T13733: a unit unused this long is removed whatever its target's size.
pub const UNIT_IDLE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// T13733: the size budget of all shared targets together.
pub const TOTAL_MAX_BYTES: u64 = 80 * (1 << 30);

/// Env var overriding [`UNIT_IDLE_MAX_AGE`] (`7d`, `168h`, seconds; `0` = off).
pub const UNIT_IDLE_ENV: &str = "HYPERPANES_SHARED_TARGET_UNIT_IDLE";

/// Env var overriding [`TOTAL_MAX_BYTES`] (`80G`; `0` = off).
pub const TOTAL_MAX_ENV: &str = "HYPERPANES_SHARED_TARGETS_MAX";

/// Env var overriding [`TARGET_MAX_BYTES`] (bytes or K/M/G/T binary units; `0` = off).
pub const MAX_ENV: &str = "HYPERPANES_SHARED_TARGET_MAX";

/// Env var overriding [`TARGET_MIN_IDLE`] (`48h`, `2d`, `90m`, `30s` or plain seconds).
pub const MIN_IDLE_ENV: &str = "HYPERPANES_SHARED_TARGET_MIN_IDLE";

/// `<cache>/targets` (`~/.cache/hyperpanes/targets` on Linux).
pub fn default_root() -> PathBuf {
    cache_dir().join("targets")
}

/// `$HYPERPANES_SHARED_TARGETS` when set and non-empty, else [`default_root`].
pub fn root_from_env() -> PathBuf {
    match std::env::var_os(ROOT_ENV) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => default_root(),
    }
}

/// What one [`sweep`] removed (or, dry, would remove), with the on-disk bytes of each.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SharedSweep {
    /// Incremental session dirs past [`INCREMENTAL_MAX_AGE`].
    pub incremental: Vec<(PathBuf, u64)>,
    /// Whole targets past [`TARGET_IDLE_MAX_AGE`].
    pub idle_targets: Vec<(PathBuf, u64)>,
    /// Targets pruned (or, dry, to be pruned) to fit the size cap, or still over it.
    pub pruned: Vec<PrunedTarget>,
    /// T13733: per target, the units unused past the unit idle age (removed whatever the size).
    pub idle_units: Vec<IdleUnits>,
    /// T13733: the pruning of all targets together to the total budget, when they were over it.
    pub budget: Option<BudgetPrune>,
    /// T13733: every swept target's size at the start, and after (estimated in a dry run).
    pub sizes: Vec<TargetSize>,
    /// Targets skipped because cargo is building in them.
    pub busy: Vec<PathBuf>,
    /// Dirs under the root that are no cargo target (no `CACHEDIR.TAG` signature, or no profile):
    /// never touched.
    pub not_targets: Vec<PathBuf>,
    /// Why the whole root was refused (`/`, the home dir, an ancestor of it, a relative path):
    /// nothing was swept.
    pub refused: Option<String>,
}

/// The size-cap pruning of one target.
#[derive(Debug, PartialEq, Eq)]
pub struct PrunedTarget {
    pub target: PathBuf,
    /// Units removed (or, dry, to be removed).
    pub units: usize,
    /// Bytes those units held.
    pub freed: u64,
    /// The target's on-disk size before pruning, and after (estimated in a dry run).
    pub before: u64,
    pub after: u64,
    pub cap: u64,
    pub min_idle: Duration,
    /// Still over the cap: the rest was used within `min_idle`.
    pub still_over: bool,
}

/// T13733: the units of one target unused past the unit idle age.
#[derive(Debug, PartialEq, Eq)]
pub struct IdleUnits {
    pub target: PathBuf,
    /// Units removed (or, dry, to be removed), and their bytes.
    pub units: usize,
    pub freed: u64,
    /// The idle age applied: the larger of the unit idle age and the min idle floor.
    pub idle: Duration,
}

/// T13733: the pruning of all targets together to the total budget.
#[derive(Debug, PartialEq, Eq)]
pub struct BudgetPrune {
    pub budget: u64,
    /// All targets' size before this step (after each target's own rules), and after.
    pub before: u64,
    pub after: u64,
    /// Per target the units removed (or, dry, to be removed) and their bytes; only targets with some.
    pub per_target: Vec<(PathBuf, usize, u64)>,
    pub min_idle: Duration,
    /// Still over the budget: the rest was used within `min_idle`, or sits in a busy target.
    pub still_over: bool,
}

/// T13733: one swept target's size at the start of the sweep, and after it.
#[derive(Debug, PartialEq, Eq)]
pub struct TargetSize {
    pub target: PathBuf,
    pub before: u64,
    pub after: u64,
}

impl SharedSweep {
    /// Bytes removed (or, dry, removable).
    pub fn freed(&self) -> u64 {
        self.incremental
            .iter()
            .chain(self.idle_targets.iter())
            .map(|(_, n)| *n)
            .sum::<u64>()
            + self.pruned.iter().map(|p| p.freed).sum::<u64>()
            + self.idle_units.iter().map(|p| p.freed).sum::<u64>()
            + self
                .budget
                .as_ref()
                .map_or(0, |b| b.per_target.iter().map(|(_, _, n)| *n).sum::<u64>())
    }
}

/// The age limits of a [`sweep`].
#[derive(Debug, Clone, Copy)]
pub struct SweepAges {
    pub incremental: Duration,
    pub idle_target: Duration,
    /// Per-target size cap in bytes; `0` = no size pruning.
    pub max_bytes: u64,
    /// Minimum unused time before the size cap may prune a unit.
    pub min_idle: Duration,
    /// T13733: a unit unused this long goes whatever the size; zero = off.
    pub unit_idle: Duration,
    /// T13733: the budget of all targets together in bytes; `0` = off.
    pub total_bytes: u64,
}

impl Default for SweepAges {
    fn default() -> Self {
        Self {
            incremental: INCREMENTAL_MAX_AGE,
            idle_target: TARGET_IDLE_MAX_AGE,
            max_bytes: TARGET_MAX_BYTES,
            min_idle: TARGET_MIN_IDLE,
            unit_idle: UNIT_IDLE_MAX_AGE,
            total_bytes: TOTAL_MAX_BYTES,
        }
    }
}

/// Parses `48h`, `2d`, `90m`, `30s` or plain seconds (`172800`).
pub fn parse_idle(s: &str) -> Result<Duration, String> {
    let t = s.trim();
    let end = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(end);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("invalid duration '{s}': expected e.g. 48h, 2d or seconds"))?;
    let mult = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        other => return Err(format!("invalid duration '{s}': unknown unit '{other}'")),
    };
    n.checked_mul(mult)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("duration '{s}' overflows"))
}

impl SweepAges {
    /// The defaults with the size cap and min idle read through `get` (an env lookup). An invalid
    /// value is an `Err` naming it; the caller decides (the runner warns and uses the default).
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut a = Self::default();
        if let Some(v) = get(MAX_ENV).filter(|v| !v.trim().is_empty()) {
            a.max_bytes =
                crate::worktree_store::parse_size(&v).map_err(|e| format!("{MAX_ENV}: {e}"))?;
        }
        if let Some(v) = get(MIN_IDLE_ENV).filter(|v| !v.trim().is_empty()) {
            a.min_idle = parse_idle(&v).map_err(|e| format!("{MIN_IDLE_ENV}: {e}"))?;
        }
        if let Some(v) = get(UNIT_IDLE_ENV).filter(|v| !v.trim().is_empty()) {
            a.unit_idle = parse_idle(&v).map_err(|e| format!("{UNIT_IDLE_ENV}: {e}"))?;
        }
        if let Some(v) = get(TOTAL_MAX_ENV).filter(|v| !v.trim().is_empty()) {
            a.total_bytes = crate::worktree_store::parse_size(&v)
                .map_err(|e| format!("{TOTAL_MAX_ENV}: {e}"))?;
        }
        Ok(a)
    }

    /// [`Self::from_lookup`] over the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }
}

fn is_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(p).ok()?.modified().ok()
}

fn subdirs(p: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_dir(p))
        .collect();
    out.sort();
    out
}

/// The profile dirs of a target: `<t>/<profile>` and `<t>/<triple>/<profile>`, i.e. every dir at
/// depth 1 or 2 that holds `.fingerprint` or `incremental` or `.cargo-lock`.
fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    let looks_like_profile = |d: &Path| {
        d.join(".fingerprint").exists()
            || d.join("incremental").exists()
            || d.join(".cargo-lock").exists()
    };
    let mut out = Vec::new();
    for d in subdirs(target) {
        if looks_like_profile(&d) {
            out.push(d.clone());
        }
        for dd in subdirs(&d) {
            if looks_like_profile(&dd) {
                out.push(dd);
            }
        }
    }
    out
}

/// Cargo's build locks a sweep holds; dropping it unlocks them. Closing the files alone would not: a
/// flock belongs to the open file, and a child forked meanwhile holds a copy of the fd until it execs.
struct Held(Vec<File>);

impl Drop for Held {
    fn drop(&mut self) {
        for lock in &self.0 {
            let _ = lock.unlock();
        }
    }
}

/// Takes cargo's build lock (`.cargo-lock`) of every profile of a target and keeps it, so a cargo
/// that starts while the target is swept waits ("Blocking waiting for file lock") instead of
/// building in a dir being removed. `None` when cargo holds one (or one cannot be opened or
/// locked): the target is busy, and a doubt never deletes. Outside a dry run a profile with no lock
/// file yet gets one, as cargo itself would create it; a dry run creates nothing and skips it.
fn lock_target(profiles: &[PathBuf], dry_run: bool) -> Option<Held> {
    let mut held = Held(Vec::new());
    for p in profiles {
        let lock = p.join(".cargo-lock");
        // A symlinked lock would put the open (and its create) outside the target: busy.
        if std::fs::symlink_metadata(&lock).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(!dry_run).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Closes the race with the check above: a link swapped in now fails the open.
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let opened = opts.open(&lock);
        match opened {
            Ok(f) => match f.try_lock() {
                Ok(()) => held.0.push(f),
                Err(_) => return None,
            },
            Err(e) if dry_run && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(held)
}

/// The removal of one dir; a test hook sees each path before it goes.
type Remove<'a> = &'a dyn Fn(&Path) -> bool;

fn remove(path: &Path) -> bool {
    std::fs::remove_dir_all(path).is_ok()
}

/// When a target was last built in: the newest mtime of the target, its profile dirs and their
/// `.fingerprint` dirs (cargo adds entries there on every build that rebuilds a unit; a build
/// that rebuilds nothing moves none of them, so a target only no-op-built for the idle age goes,
/// at the cost of one cold build).
fn last_used(target: &Path, profiles: &[PathBuf]) -> Option<SystemTime> {
    std::iter::once(target.to_path_buf())
        .chain(profiles.iter().cloned())
        .chain(profiles.iter().map(|p| p.join(".fingerprint")))
        .filter_map(|p| mtime(&p))
        .max()
}

/// The first line cargo writes in every target dir's `CACHEDIR.TAG`.
pub const CARGO_TAG_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `dir` is a cargo target: cargo's `CACHEDIR.TAG` signature, and a `debug/` or `release/`
/// profile dir (not symlinks).
fn is_cargo_target(dir: &Path) -> bool {
    let tagged = std::fs::symlink_metadata(dir.join("CACHEDIR.TAG")).is_ok_and(|m| m.is_file())
        && std::fs::read_to_string(dir.join("CACHEDIR.TAG"))
            .is_ok_and(|t| t.starts_with(CARGO_TAG_SIGNATURE));
    tagged && (is_dir(&dir.join("debug")) || is_dir(&dir.join("release")))
}

/// The user's home dir, which [`sweep`] never takes (nor an ancestor of it) as its root.
pub fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf())
}

/// Why `root` must not be swept: not absolute, `/` (or a drive root), `home` itself or an ancestor
/// of `home`. Both are compared resolved when they exist, so a symlinked or `..` path reads as
/// where it points. `None`: the root may be swept.
pub fn root_refusal(root: &Path, home: Option<&Path>) -> Option<String> {
    if !root.is_absolute() {
        return Some(format!("{} is not an absolute path", root.display()));
    }
    let resolved = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    if resolved.parent().is_none() {
        return Some(format!("{} is a filesystem root", root.display()));
    }
    if let Some(home) = home {
        let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if home.starts_with(&resolved) {
            return Some(format!(
                "{} is the home dir or an ancestor of it",
                root.display()
            ));
        }
    }
    None
}

fn older_than(t: Option<SystemTime>, now: SystemTime, max: Duration) -> bool {
    t.and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age > max)
}

/// Sweep every shared target under `root` (see the module docs). `home` is the home dir the root
/// must not be nor contain (`root_refusal`); `now` is injected for tests; `dry_run` only plans. A
/// missing root is an empty sweep. Symlinks are never followed.
pub fn sweep(
    root: &Path,
    home: Option<&Path>,
    now: SystemTime,
    ages: SweepAges,
    dry_run: bool,
) -> SharedSweep {
    sweep_with(root, home, now, ages, dry_run, &remove)
}

fn sweep_with(
    root: &Path,
    home: Option<&Path>,
    now: SystemTime,
    ages: SweepAges,
    dry_run: bool,
    remove: Remove<'_>,
) -> SharedSweep {
    let mut rep = SharedSweep::default();
    if let Some(why) = root_refusal(root, home) {
        rep.refused = Some(why);
        return rep;
    }
    // T13733: each swept target's lock is held to the end, through the budget step across the targets.
    let mut holds: Vec<Held> = Vec::new();
    // The units left after each target's own rules, for the budget step: (index into rep.sizes, unit).
    let mut pool: Vec<(usize, Unit)> = Vec::new();
    // Bytes of the targets the budget step may not prune (cargo is building in them).
    let mut busy_bytes = 0u64;
    for target in subdirs(root) {
        if !is_cargo_target(&target) {
            rep.not_targets.push(target);
            continue;
        }
        let profiles = profile_dirs(&target);
        let Some(held) = lock_target(&profiles, dry_run) else {
            if ages.total_bytes > 0 {
                busy_bytes += measure(std::slice::from_ref(&target), &mut HashSet::new());
            }
            rep.busy.push(target);
            continue;
        };
        if older_than(last_used(&target, &profiles), now, ages.idle_target) {
            let size = slot_usage(&target);
            // Windows cannot delete a file a handle holds open: let go of the locks right before
            // the whole target goes. Elsewhere they are held through the removal.
            #[cfg(windows)]
            drop(held);
            if dry_run || remove(&target) {
                rep.idle_targets.push((target, size));
            }
            continue;
        }
        let start = measure(std::slice::from_ref(&target), &mut HashSet::new());
        let mut gone = 0u64;
        for profile in &profiles {
            // Only a real dir: a symlinked `incremental` would lead the removals out of the target.
            let incremental = profile.join("incremental");
            if !is_dir(&incremental) {
                continue;
            }
            for session in subdirs(&incremental) {
                if older_than(mtime(&session), now, ages.incremental) {
                    let size = slot_usage(&session);
                    if dry_run || remove(&session) {
                        rep.incremental.push((session, size));
                        gone += size;
                    }
                }
            }
        }
        let mut units =
            if ages.unit_idle > Duration::ZERO || ages.max_bytes > 0 || ages.total_bytes > 0 {
                let mut u = collect_units(&profiles, now);
                u.sort_by_key(|u| u.last_use);
                u
            } else {
                Vec::new()
            };
        if ages.unit_idle > Duration::ZERO {
            let idle = ages.unit_idle.max(ages.min_idle);
            let (n, freed) = remove_units(&mut units, dry_run, |u, _| {
                older_than(Some(u.last_use), now, idle)
            });
            if n > 0 {
                gone += freed;
                rep.idle_units.push(IdleUnits {
                    target: target.clone(),
                    units: n,
                    freed,
                    idle,
                });
            }
        }
        // The size the cap sees: measured after real removals, estimated in a dry run.
        let current = if dry_run {
            start.saturating_sub(gone)
        } else {
            measure(std::slice::from_ref(&target), &mut HashSet::new())
        };
        if let Some(p) = prune_to_cap(&target, &mut units, current, now, ages, dry_run) {
            gone += p.freed;
            rep.pruned.push(p);
        }
        let index = rep.sizes.len();
        rep.sizes.push(TargetSize {
            target: target.clone(),
            before: start,
            after: start.saturating_sub(gone),
        });
        pool.extend(units.into_iter().map(|u| (index, u)));
        holds.push(held);
    }
    if ages.total_bytes > 0 {
        prune_to_budget(&mut rep, pool, busy_bytes, now, ages, dry_run);
    }
    if !dry_run {
        for s in rep.sizes.iter_mut() {
            s.after = measure(std::slice::from_ref(&s.target), &mut HashSet::new());
        }
    }
    drop(holds);
    rep
}

/// Removes (or, dry, plans) the units `pick` selects, walking `units` in order (least recently used
/// first) while `pick(unit, removed so far)` holds; the removed ones leave `units`. Returns (count, bytes).
fn remove_units(
    units: &mut Vec<Unit>,
    dry_run: bool,
    mut pick: impl FnMut(&Unit, u64) -> bool,
) -> (usize, u64) {
    let (mut n, mut freed) = (0usize, 0u64);
    let mut kept = Vec::with_capacity(units.len());
    let mut stop = false;
    for u in units.drain(..) {
        if stop || !pick(&u, freed) {
            stop = true;
            kept.push(u);
            continue;
        }
        let mut ok = true;
        if !dry_run {
            for p in &u.paths {
                ok &= remove_entry(p);
            }
        }
        if ok {
            n += 1;
            freed += u.bytes;
        } else {
            kept.push(u);
        }
    }
    *units = kept;
    (n, freed)
}

/// T13733: holds all swept targets together to `ages.total_bytes`, removing units least recently used
/// first across the targets, never one used within `ages.min_idle`. `busy_bytes` (targets cargo is
/// building in) count toward the total but are not pruned.
fn prune_to_budget(
    rep: &mut SharedSweep,
    mut pool: Vec<(usize, Unit)>,
    busy_bytes: u64,
    now: SystemTime,
    ages: SweepAges,
    dry_run: bool,
) {
    let before = rep.sizes.iter().map(|s| s.after).sum::<u64>() + busy_bytes;
    if before <= ages.total_bytes {
        return;
    }
    pool.sort_by_key(|(_, u)| u.last_use);
    let mut total = before;
    let mut per: HashMap<usize, (usize, u64)> = HashMap::new();
    for (i, u) in &pool {
        if total <= ages.total_bytes || !older_than(Some(u.last_use), now, ages.min_idle) {
            break;
        }
        let mut ok = true;
        if !dry_run {
            for p in &u.paths {
                ok &= remove_entry(p);
            }
        }
        if ok {
            let e = per.entry(*i).or_default();
            e.0 += 1;
            e.1 += u.bytes;
            total = total.saturating_sub(u.bytes);
        }
    }
    let mut per_target: Vec<(PathBuf, usize, u64)> = Vec::new();
    let mut indices: Vec<usize> = per.keys().copied().collect();
    indices.sort_unstable();
    for i in indices {
        let (n, b) = per[&i];
        let s = &mut rep.sizes[i];
        s.after = s.after.saturating_sub(b);
        per_target.push((s.target.clone(), n, b));
    }
    rep.budget = Some(BudgetPrune {
        budget: ages.total_bytes,
        before,
        after: total,
        per_target,
        min_idle: ages.min_idle,
        still_over: total > ages.total_bytes,
    });
}

/// Splits `s` into (`name`, `hash`) when it ends in `-<16 hex>` optionally followed by `.ext`.
fn split_key(s: &str) -> Option<(&str, &str)> {
    let stem_end = s.find('.').unwrap_or(s.len());
    let stem = &s[..stem_end];
    let i = stem.len().checked_sub(17)?;
    let (name, rest) = stem.split_at(i);
    let hash = rest.strip_prefix('-')?;
    (!name.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((name, hash))
}

/// Unit key of a `deps/` entry: `-` and `_` unified, and the `lib` prefix stripped from library
/// files only (`.rlib`, `.rmeta`, `.so`, `.dylib`, `.a`). Cargo names a crate's `.d` file and its
/// binaries without that prefix, so a crate whose own name starts with `lib` (e.g. `libc`:
/// `liblibc-<hash>.rlib`, `libc-<hash>.d`) still forms one unit.
fn unit_key(file_name: &str, strip_lib: bool) -> Option<String> {
    let (name, hash) = split_key(file_name)?;
    let lib_file = matches!(
        file_name.rsplit_once('.').map(|(_, ext)| ext),
        Some("rlib" | "rmeta" | "so" | "dylib" | "a")
    );
    let name = if strip_lib && lib_file {
        name.strip_prefix("lib")
            .filter(|n| !n.is_empty())
            .unwrap_or(name)
    } else {
        name
    };
    Some(format!("{}-{hash}", name.replace('-', "_")))
}

/// On-disk bytes of `paths` (never following symlinks), a hardlinked file counted once via `seen`.
fn measure(paths: &[PathBuf], seen: &mut HashSet<(u64, u64)>) -> u64 {
    let mut total = 0u64;
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(p) = stack.pop() {
        let Ok(md) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if md.nlink() > 1 && !md.is_dir() && !seen.insert((md.dev(), md.ino())) {
                continue;
            }
            total = total.saturating_add(md.blocks().saturating_mul(512));
        }
        #[cfg(not(unix))]
        {
            let _ = &seen;
            total = total.saturating_add(md.len());
        }
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
    total
}

/// Last use of a unit: the newest mtime under `paths`, i.e. the last time cargo built it (its
/// `.fingerprint` dep-info and `invoked.timestamp`, its `deps` outputs). Not atime: one bulk read
/// of a whole target (a `grep -r`, a backup) gives every file the same fresh atime, which kept every
/// unit "used" (T13733: all of core, app and a third target read at 2026-12-06 00:08, reader unknown), and
/// relatime moves it at most once a day anyway. A dependency compiled long ago but still linked
/// gets its dependents' use through [`propagate_use`].
fn newest_use(paths: &[PathBuf]) -> Option<SystemTime> {
    let mut best: Option<SystemTime> = None;
    let mut stack: Vec<PathBuf> = paths.to_vec();
    while let Some(p) = stack.pop() {
        let Ok(md) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        best = best.max(md.modified().ok());
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&p) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        }
    }
    best
}

/// Cargo's dependency graph of a profile, from its `.fingerprint` dir, keyed by unit hash: per
/// unit, the (crate name, fingerprint) of each unit it was built against (`deps` of its
/// `<kind>-<name>.json`; an unreadable fingerprint is 0, which no unit holds), and per fingerprint
/// the unit that holds it (its `<kind>-<name>` file: 16 hex digits, the u64's bytes in
/// little-endian order). A unit is in the second map only when one of its jsons parsed with a
/// `deps` list.
type Graph = (HashMap<u64, String>, HashMap<String, Vec<(String, u64)>>);

/// Most bytes read from one fingerprint file; cargo's are a few KiB.
const FINGERPRINT_MAX_BYTES: u64 = 1 << 20;

/// The text of a fingerprint file, read only when the dir entry itself is a regular file (never
/// through a symlink, never a FIFO or device, which could block forever while the sweep holds the
/// targets' cargo locks) and only up to [`FINGERPRINT_MAX_BYTES`]. `None` for anything else.
fn read_small(e: &std::fs::DirEntry) -> Option<String> {
    use std::io::Read;
    if !e.file_type().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    File::open(e.path())
        .ok()?
        .take(FINGERPRINT_MAX_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    String::from_utf8(buf).ok()
}

fn fingerprint_graph(fp_dir: &Path) -> Graph {
    let mut by_fp: HashMap<u64, String> = HashMap::new();
    let mut deps_of: HashMap<String, Vec<(String, u64)>> = HashMap::new();
    for e in std::fs::read_dir(fp_dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(key) = split_key(&name).map(|(_, h)| h.to_owned()) else {
            continue;
        };
        if !is_dir(&e.path()) {
            continue;
        }
        for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
            let fname = f.file_name().to_string_lossy().into_owned();
            if fname.ends_with(".json") {
                let Some(text) = read_small(&f) else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(deps) = v.get("deps").and_then(|d| d.as_array()) else {
                    continue;
                };
                let edges = deps.iter().filter_map(|d| {
                    let d = d.as_array()?;
                    let name = d.get(1)?.as_str()?.replace('-', "_");
                    Some((name, d.get(3).and_then(|f| f.as_u64()).unwrap_or(0)))
                });
                deps_of.entry(key.clone()).or_default().extend(edges);
            } else if !fname.starts_with("dep-") && fname != "invoked.timestamp" {
                let Some(text) = read_small(&f) else {
                    continue;
                };
                let hex = text.trim();
                if hex.len() == 16 {
                    if let Ok(n) = u64::from_str_radix(hex, 16) {
                        by_fp.insert(n.swap_bytes(), key.clone());
                    }
                }
            }
        }
    }
    (by_fp, deps_of)
}

/// A unit is in use as long as anything built against it is: its last use becomes the latest of
/// its own build and every dependent's last use, through cargo's dependency graph. A dependency
/// cargo compiled once weeks ago and links into every build since then never reads as unused.
///
/// Where the graph does not resolve it fails toward keeping: a unit with no fingerprint json that
/// parses (or no fingerprint dir) counts as used `now`, and a dependency whose fingerprint no unit
/// holds passes its dependent's last use to every unit of that crate name. `last` and `names` are
/// keyed by unit hash; `names` holds the names each unit's files carry.
fn propagate_use(
    fp_dir: &Path,
    last: &mut HashMap<String, SystemTime>,
    names: &HashMap<String, HashSet<String>>,
    now: SystemTime,
) {
    let (by_fp, deps_of) = fingerprint_graph(fp_dir);
    for (k, t) in last.iter_mut() {
        if !deps_of.contains_key(k) {
            *t = now;
        }
    }
    let mut by_name: HashMap<&str, Vec<&str>> = HashMap::new();
    for (h, ns) in names {
        for n in ns {
            by_name.entry(n.as_str()).or_default().push(h.as_str());
        }
    }
    // Max-propagation over a DAG settles within its depth; the bound only guards a malformed graph.
    for _ in 0..=deps_of.len() {
        let mut changed = false;
        for (k, deps) in &deps_of {
            let Some(&t) = last.get(k) else {
                continue;
            };
            for (name, fp) in deps {
                let held: Vec<&str> = match by_fp.get(fp) {
                    Some(d) => vec![d.as_str()],
                    None => by_name.get(name.as_str()).cloned().unwrap_or_default(),
                };
                for d in held {
                    if let Some(slot) = last.get_mut(d) {
                        if *slot < t {
                            *slot = t;
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
}

struct Unit {
    paths: Vec<PathBuf>,
    last_use: SystemTime,
    bytes: u64,
}

/// Every unit of a target (see the module docs), across its profile dirs.
fn collect_units(profiles: &[PathBuf], now: SystemTime) -> Vec<Unit> {
    let mut out = Vec::new();
    for profile in profiles {
        // Grouped by cargo's per-build hash, not name-hash: a test or bin target's files carry the
        // target's name (`deps/headless-<h>`) but its fingerprint dir the package's
        // (`.fingerprint/hyperpanes-core-<h>`); the hash ties them into one unit.
        let mut units: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut names: HashMap<String, HashSet<String>> = HashMap::new();
        for (sub, is_deps) in [("deps", true), ("build", false), (".fingerprint", false)] {
            let dir = profile.join(sub);
            if !is_dir(&dir) {
                continue;
            }
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let key = if is_deps {
                    unit_key(&name, true)
                } else if is_dir(&e.path()) {
                    unit_key(&name, false)
                } else {
                    None
                };
                if let Some((n, h)) = key.as_deref().and_then(|k| k.rsplit_once('-')) {
                    units.entry(h.to_owned()).or_default().push(e.path());
                    names.entry(h.to_owned()).or_default().insert(n.to_owned());
                }
            }
        }
        let mut last: HashMap<String, SystemTime> = units
            .iter()
            .filter_map(|(k, paths)| Some((k.clone(), newest_use(paths)?)))
            .collect();
        propagate_use(&profile.join(".fingerprint"), &mut last, &names, now);
        for (k, paths) in units {
            let Some(&last_use) = last.get(&k) else {
                continue;
            };
            let bytes = measure(&paths, &mut HashSet::new());
            out.push(Unit {
                paths,
                last_use,
                bytes,
            });
        }
    }
    out
}

fn remove_entry(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p).is_ok(),
        Ok(_) => std::fs::remove_file(p).is_ok(),
        Err(_) => true,
    }
}

/// Prunes least-recently-used units of a (locked) target until it fits the size cap, never a unit
/// used within `ages.min_idle`. `units` are the target's units, least recently used first; the
/// removed ones leave it. `before` is the target's size now. `None` when pruning is off or the
/// target is within its cap.
fn prune_to_cap(
    target: &Path,
    units: &mut Vec<Unit>,
    before: u64,
    now: SystemTime,
    ages: SweepAges,
    dry_run: bool,
) -> Option<PrunedTarget> {
    if ages.max_bytes == 0 || before <= ages.max_bytes {
        return None;
    }
    let (n, freed) = remove_units(units, dry_run, |u, freed| {
        before.saturating_sub(freed) > ages.max_bytes
            && older_than(Some(u.last_use), now, ages.min_idle)
    });
    let est = before.saturating_sub(freed);
    let after = if dry_run || n == 0 {
        est
    } else {
        measure(&[target.to_path_buf()], &mut HashSet::new())
    };
    Some(PrunedTarget {
        target: target.to_path_buf(),
        units: n,
        freed,
        before,
        after,
        cap: ages.max_bytes,
        min_idle: ages.min_idle,
        still_over: after > ages.max_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::TryLockError;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "hp-shtgt-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Stamps a dir's mtime. Windows opens a dir only with FILE_FLAG_BACKUP_SEMANTICS, and needs
    /// write access to set its times.
    fn touch_dir(p: &Path, t: SystemTime) {
        #[cfg(windows)]
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(p)
                .unwrap()
        };
        #[cfg(not(windows))]
        let f = File::open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    /// A target with a `debug` profile: `.fingerprint`, `.cargo-lock`, and incremental sessions
    /// `fresh` and `stale`, every dir stamped `used`, the stale session `stale_at`.
    fn target(root: &Path, name: &str, used: SystemTime, stale_at: SystemTime) -> PathBuf {
        let t = root.join(name);
        let debug = t.join("debug");
        std::fs::create_dir_all(&t).unwrap();
        std::fs::write(
            t.join("CACHEDIR.TAG"),
            format!("{CARGO_TAG_SIGNATURE}\n# cargo\n"),
        )
        .unwrap();
        for d in [
            "incremental/fresh-1/s-a",
            "incremental/stale-2/s-b",
            ".fingerprint",
        ] {
            std::fs::create_dir_all(debug.join(d)).unwrap();
        }
        std::fs::write(
            debug.join("incremental/stale-2/s-b/dep-graph.bin"),
            vec![0u8; 4096],
        )
        .unwrap();
        File::create(debug.join(".cargo-lock")).unwrap();
        touch_dir(&debug.join("incremental/fresh-1"), used);
        touch_dir(&debug.join("incremental/stale-2"), stale_at);
        for d in [debug.join(".fingerprint"), debug.clone(), t.clone()] {
            touch_dir(&d, used);
        }
        t
    }

    #[test]
    fn removes_only_stale_incremental_sessions_of_a_target_in_use() {
        let root = scratch("inc");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 4 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(rep.incremental.len(), 1, "{rep:?}");
        assert_eq!(rep.incremental[0].0, t.join("debug/incremental/stale-2"));
        assert!(rep.incremental[0].1 >= 4096);
        assert!(rep.idle_targets.is_empty());
        assert!(!t.join("debug/incremental/stale-2").exists());
        assert!(t.join("debug/incremental/fresh-1").exists());
        assert!(
            t.join("debug/.fingerprint").exists(),
            "the warm build stays"
        );
    }

    #[test]
    fn removes_a_whole_target_idle_past_its_age() {
        let root = scratch("idle");
        let now = SystemTime::now();
        let idle = target(&root, "old-goal", now - 31 * DAY, now - 31 * DAY);
        let used = target(&root, "core", now - 2 * DAY, now - 2 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(
            rep.idle_targets
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<Vec<_>>(),
            vec![idle.clone()]
        );
        assert!(!idle.exists());
        assert!(
            used.join("debug/incremental/stale-2").exists(),
            "2 days is under the incremental age"
        );
    }

    #[test]
    fn never_touches_a_target_cargo_is_building_in() {
        let root = scratch("busy");
        let now = SystemTime::now();
        let t = target(&root, "app", now - 40 * DAY, now - 40 * DAY);
        let held = File::open(t.join("debug/.cargo-lock")).unwrap();
        held.lock().unwrap();
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(rep.busy, vec![t.clone()]);
        assert_eq!(rep.freed(), 0);
        assert!(t.join("debug/incremental/stale-2").exists());
        drop(held);
    }

    #[test]
    fn a_dry_run_plans_and_deletes_nothing() {
        let root = scratch("dry");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 5 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), true);
        assert_eq!(rep.incremental.len(), 1);
        assert!(rep.freed() >= 4096);
        assert!(t.join("debug/incremental/stale-2").exists());
    }

    #[test]
    fn a_cross_target_profile_is_swept_too_and_a_missing_root_is_empty() {
        let root = scratch("cross");
        let now = SystemTime::now();
        let t = root.join("app");
        let win = t.join("x86_64-pc-windows-msvc/debug");
        std::fs::create_dir_all(t.join("debug/build")).unwrap();
        std::fs::write(t.join("CACHEDIR.TAG"), CARGO_TAG_SIGNATURE).unwrap();
        std::fs::create_dir_all(win.join("incremental/w-3/s-c")).unwrap();
        std::fs::create_dir_all(win.join(".fingerprint")).unwrap();
        touch_dir(&win.join("incremental/w-3"), now - 10 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(
            rep.incremental
                .iter()
                .map(|(p, _)| p.clone())
                .collect::<Vec<_>>(),
            vec![win.join("incremental/w-3")]
        );
        assert_eq!(
            sweep(&root.join("nope"), None, now, SweepAges::default(), false),
            SharedSweep::default()
        );
    }

    #[test]
    fn leaves_any_dir_that_is_no_cargo_target_alone_however_old() {
        let root = scratch("notarget");
        let now = SystemTime::now();
        // Old dirs a wrong root would hold: plain files, a profile-shaped dir with no tag, a tag
        // with no profile, a tag that is not cargo's.
        let photos = root.join("photos");
        std::fs::create_dir_all(photos.join("2020")).unwrap();
        let untagged = root.join("untagged");
        std::fs::create_dir_all(untagged.join("debug/incremental/x-1/s")).unwrap();
        std::fs::create_dir_all(untagged.join("debug/.fingerprint")).unwrap();
        let tag_only = root.join("tag-only");
        std::fs::create_dir_all(&tag_only).unwrap();
        std::fs::write(tag_only.join("CACHEDIR.TAG"), CARGO_TAG_SIGNATURE).unwrap();
        let other_tag = root.join("other-tag");
        std::fs::create_dir_all(other_tag.join("debug")).unwrap();
        std::fs::write(other_tag.join("CACHEDIR.TAG"), "Signature: not cargo").unwrap();
        for d in [&photos, &untagged, &tag_only, &other_tag] {
            touch_dir(d, now - 400 * DAY);
        }
        touch_dir(&untagged.join("debug/incremental/x-1"), now - 400 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(rep.freed(), 0, "{rep:?}");
        assert_eq!(
            rep.not_targets,
            vec![
                other_tag.clone(),
                photos.clone(),
                tag_only.clone(),
                untagged.clone()
            ]
        );
        for d in [&photos, &untagged, &tag_only, &other_tag] {
            assert!(d.exists(), "{} kept", d.display());
        }
        assert!(untagged.join("debug/incremental/x-1").exists());
    }

    #[test]
    fn refuses_a_filesystem_root_the_home_dir_an_ancestor_of_it_or_a_relative_root() {
        let base = scratch("refuse");
        let home = base.join("home/me");
        std::fs::create_dir_all(home.join(".cache/hyperpanes/targets")).unwrap();
        let now = SystemTime::now();
        // A real target right under home: a sweep of home would see it.
        let t = target(&home, "proj", now - 40 * DAY, now - 40 * DAY);
        for root in [
            PathBuf::from("/"),
            home.clone(),
            base.join("home"),
            base.clone(),
            home.join("..").join("me"),
        ] {
            let rep = sweep(&root, Some(&home), now, SweepAges::default(), false);
            assert!(rep.refused.is_some(), "{} refused", root.display());
            assert_eq!(rep.freed(), 0);
            assert!(rep.not_targets.is_empty() && rep.busy.is_empty());
        }
        assert!(t.exists(), "nothing under home was touched");
        let relative = sweep(
            Path::new("targets"),
            Some(&home),
            now,
            SweepAges::default(),
            false,
        );
        assert!(relative.refused.unwrap().contains("not an absolute path"));
        let ok = home.join(".cache/hyperpanes/targets");
        assert_eq!(
            root_refusal(&ok, Some(&home)),
            None,
            "a root inside home is fine"
        );
        assert_eq!(
            sweep(&ok, Some(&home), now, SweepAges::default(), false).refused,
            None
        );
    }

    #[test]
    fn holds_cargo_s_lock_through_every_removal_so_a_new_cargo_waits() {
        let root = scratch("hold");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 5 * DAY);
        let lock = t.join("debug/.cargo-lock");
        let seen = std::cell::RefCell::new(Vec::new());
        let probe = |p: &Path| {
            // A cargo starting now: its lock attempt must find the sweep's lock held.
            let busy = matches!(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&lock)
                    .unwrap()
                    .try_lock(),
                Err(TryLockError::WouldBlock)
            );
            seen.borrow_mut().push((p.to_path_buf(), busy));
            remove(p)
        };
        let rep = sweep_with(&root, None, now, SweepAges::default(), false, &probe);
        assert_eq!(rep.incremental.len(), 1);
        assert_eq!(
            *seen.borrow(),
            vec![(t.join("debug/incremental/stale-2"), true)]
        );
        assert!(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock)
                .unwrap()
                .try_lock()
                .is_ok(),
            "released after the sweep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_of_the_lock_s_fd_in_a_forked_child_does_not_outlive_the_sweep_s_hold() {
        let root = scratch("copy");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 5 * DAY);
        let held = lock_target(&[t.join("debug")], false).unwrap();
        // A child forked while the sweep holds the lock has a copy of its fd until it execs.
        let copy = held.0[0].try_clone().unwrap();
        drop(held);
        let fresh = OpenOptions::new()
            .read(true)
            .write(true)
            .open(t.join("debug/.cargo-lock"))
            .unwrap();
        assert!(fresh.try_lock().is_ok(), "a new cargo need not wait");
        drop(copy);
    }

    #[test]
    fn creates_a_missing_lock_before_sweeping_but_a_dry_run_creates_nothing() {
        let root = scratch("nolock");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 5 * DAY);
        let lock = t.join("debug/.cargo-lock");
        std::fs::remove_file(&lock).unwrap();
        touch_dir(&t.join("debug"), now - DAY);
        let dry = sweep(&root, None, now, SweepAges::default(), true);
        assert_eq!(dry.incremental.len(), 1);
        assert!(!lock.exists(), "a dry run writes nothing");
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(rep.incremental.len(), 1);
        assert!(lock.exists());
    }

    // ── size-cap pruning ──

    /// Stamps atime and mtime of `p` and everything under it (symlinks left alone).
    fn stamp(p: &Path, t: SystemTime) {
        stamp_times(p, t, t);
    }

    /// Stamps `p` and everything under it with separate access and modification times.
    fn stamp_times(p: &Path, accessed: SystemTime, modified: SystemTime) {
        let md = std::fs::symlink_metadata(p).unwrap();
        if md.file_type().is_symlink() {
            return;
        }
        if md.is_dir() {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                stamp_times(&e.path(), accessed, modified);
            }
        }
        #[cfg(windows)]
        let f = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .write(true)
                .custom_flags(0x0200_0000)
                .open(p)
                .unwrap()
        };
        #[cfg(not(windows))]
        let f = File::open(p).unwrap();
        f.set_times(
            std::fs::FileTimes::new()
                .set_accessed(accessed)
                .set_modified(modified),
        )
        .unwrap();
    }

    const KEY_LEN: usize = 16;

    /// One unit `<name>-<hash>` in `debug`: a lib (100 KiB), its .d, a build dir, a fingerprint dir.
    fn unit(debug: &Path, name: &str, n: u32, used: SystemTime) -> String {
        // The hash is per build in cargo; derive it from the name too, so two names never share one.
        let h = (name.bytes().map(u64::from).sum::<u64>() << 32) | u64::from(n);
        let key = format!("{name}-{h:0>KEY_LEN$x}");
        let paths = [
            debug.join("deps").join(format!("lib{key}.rlib")),
            debug.join("deps").join(format!("{key}.d")),
            debug.join("build").join(&key).join("out.bin"),
            debug.join(".fingerprint").join(&key).join("fp"),
        ];
        for (i, p) in paths.iter().enumerate() {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![1u8; if i == 0 { 100 * 1024 } else { 16 }]).unwrap();
        }
        // Cargo's record of what the unit was built against: none here.
        std::fs::write(
            debug
                .join(".fingerprint")
                .join(&key)
                .join(format!("lib-{name}.json")),
            r#"{"rustc":1,"deps":[]}"#,
        )
        .unwrap();
        for p in [
            debug.join("deps").join(format!("lib{key}.rlib")),
            debug.join("deps").join(format!("{key}.d")),
            debug.join("build").join(&key),
            debug.join(".fingerprint").join(&key),
        ] {
            stamp(&p, used);
        }
        key
    }

    fn present(debug: &Path, key: &str) -> [bool; 4] {
        [
            debug.join("deps").join(format!("lib{key}.rlib")).exists(),
            debug.join("deps").join(format!("{key}.d")).exists(),
            debug.join("build").join(key).exists(),
            debug.join(".fingerprint").join(key).exists(),
        ]
    }

    /// The per-target cap alone: the unit idle age and the total budget (T13733) off.
    fn capped(max_bytes: u64) -> SweepAges {
        SweepAges {
            max_bytes,
            unit_idle: Duration::ZERO,
            total_bytes: 0,
            ..SweepAges::default()
        }
    }

    /// A per-target cap half a unit under the target's measured size, so the sweep frees exactly its
    /// first prunable unit whatever the filesystem's block size (T13890: a small file takes 4 KiB on
    /// ext4 and next to nothing inline on btrfs, so a fixed byte cap passes on one and not the
    /// other). A unit is measured by its smallest rlib; freeing a stale incremental session (a block
    /// or two) does not reach the cap.
    fn cap_one(t: &Path) -> SweepAges {
        let rlibs = std::fs::read_dir(t.join("debug").join("deps")).unwrap();
        let unit = rlibs
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".rlib"))
            .map(|e| measure(&[e.path()], &mut HashSet::new()))
            .min()
            .expect("a unit");
        capped(measure(&[t.to_path_buf()], &mut HashSet::new()) - unit / 2)
    }

    /// The measured on-disk bytes of the unit `key` that `unit()` made.
    fn unit_size(debug: &Path, key: &str) -> u64 {
        let paths = [
            debug.join("deps").join(format!("lib{key}.rlib")),
            debug.join("deps").join(format!("{key}.d")),
            debug.join("build").join(key),
            debug.join(".fingerprint").join(key),
        ];
        measure(&paths, &mut HashSet::new())
    }

    /// `n` units, unit i used `(n - i)` days ago (unit 0 the oldest, `n` days), in a fresh target.
    fn five_units(tag: &str, now: SystemTime) -> (PathBuf, PathBuf, Vec<String>) {
        let root = scratch(tag);
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let keys = (0..5u32)
            .map(|i| unit(&debug, "myapp", i, now - (10 - i) * DAY))
            .collect();
        (root, debug, keys)
    }

    #[test]
    fn under_the_cap_nothing_is_pruned() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-under", now);
        let rep = sweep(&root, None, now, capped(10 << 20), false);
        assert!(rep.pruned.is_empty(), "{rep:?}");
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
    }

    #[test]
    fn over_the_cap_the_oldest_units_go_first_and_pruning_stops_under_the_cap() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-lru", now);
        let rep = sweep(&root, None, now, capped(300 * 1024), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        let p = &rep.pruned[0];
        assert_eq!(p.units, 3, "{p:?}");
        assert!(!p.still_over && p.after <= 300 * 1024 && p.before > 300 * 1024);
        for k in &keys[..3] {
            assert_eq!(present(&debug, k), [false; 4], "{k}");
        }
        for k in &keys[3..] {
            assert_eq!(present(&debug, k), [true; 4], "{k}");
        }
        assert!(rep.freed() >= 3 * 100 * 1024);
    }

    #[test]
    fn units_used_within_the_min_idle_window_are_kept_even_over_the_cap() {
        let now = SystemTime::now();
        let root = scratch("cap-recent");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let keys: Vec<String> = (0..4u32)
            .map(|i| unit(&debug, "myapp", i, now - DAY / 2))
            .collect();
        let rep = sweep(&root, None, now, capped(100 * 1024), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(rep.pruned[0].units, 0);
        assert!(rep.pruned[0].still_over);
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
    }

    #[test]
    fn a_fresh_atime_alone_does_not_keep_a_unit() {
        // T13733: last use is cargo's own record (mtime), not atime. A bulk read of the whole target
        // gave every file a fresh atime; a unit built 10 days ago must still go before one built 5
        // days ago.
        let now = SystemTime::now();
        let root = scratch("cap-atime");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let read = unit(&debug, "myapp", 1, now - 10 * DAY);
        stamp_times(&debug, now - DAY / 4, now - 10 * DAY);
        let newer = unit(&debug, "myapp", 2, now - 5 * DAY);
        let rep = sweep(&root, None, now, cap_one(&t), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(rep.pruned[0].units, 1, "{rep:?}");
        assert_eq!(
            present(&debug, &read),
            [false; 4],
            "the long-unbuilt unit stayed"
        );
        assert_eq!(present(&debug, &newer), [true; 4], "the newer unit went");
    }

    #[test]
    fn a_dependency_of_a_recent_build_is_in_use_although_built_long_ago() {
        // Cargo compiles a dependency once and links it into every later build without touching it:
        // its own mtime is old, but a unit built yesterday was built against it (its fingerprint is
        // in that unit's `deps`), so it is in use. An unrelated unit built 5 days ago goes first.
        let now = SystemTime::now();
        let root = scratch("cap-graph");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let dep = unit(&debug, "dep", 1, now - 10 * DAY);
        let app = unit(&debug, "app", 2, now - DAY);
        let stale = unit(&debug, "old", 3, now - 5 * DAY);
        let fp: u64 = 0xd639_3ed0_cf9e_84f5;
        let dep_fp = debug.join(".fingerprint").join(&dep);
        std::fs::write(dep_fp.join("lib-dep"), format!("{:016x}", fp.swap_bytes())).unwrap();
        stamp(&dep_fp, now - 10 * DAY);
        let app_fp = debug.join(".fingerprint").join(&app);
        std::fs::write(
            app_fp.join("lib-app.json"),
            format!(r#"{{"rustc":1,"deps":[[7,"dep",false,{fp}],[8,"gone",false,99]]}}"#),
        )
        .unwrap();
        stamp(&app_fp, now - DAY);
        let rep = sweep(&root, None, now, cap_one(&t), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(
            present(&debug, &stale),
            [false; 4],
            "the unrelated stale unit stayed"
        );
        assert_eq!(
            present(&debug, &dep),
            [true; 4],
            "the linked dependency went"
        );
        assert_eq!(present(&debug, &app), [true; 4], "the recent unit went");
    }

    /// A 10-day-old unit `odd` whose graph does not resolve as `spoil` leaves it, beside an
    /// ordinary 5-day-old unit; the cap must take the ordinary one and keep `odd`.
    fn unresolved_is_kept(spoil: impl Fn(&Path, &str, &Path)) {
        let now = SystemTime::now();
        let root = scratch("cap-unresolved");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let odd = unit(&debug, "odd", 1, now - 10 * DAY);
        spoil(&debug, &odd, &debug.join(".fingerprint").join(&odd));
        stamp(&debug.join(".fingerprint").join(&odd), now - 10 * DAY);
        let stale = unit(&debug, "old", 2, now - 5 * DAY);
        let rep = sweep(&root, None, now, cap_one(&t), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(
            present(&debug, &stale),
            [false; 4],
            "the ordinary stale unit stayed"
        );
        assert_eq!(present(&debug, &odd), [true; 4], "the unresolved unit went");
    }

    #[test]
    fn a_unit_without_a_fingerprint_json_counts_as_used() {
        unresolved_is_kept(|_, _, fp| std::fs::remove_file(fp.join("lib-odd.json")).unwrap());
    }

    #[test]
    fn a_unit_with_a_garbled_fingerprint_json_counts_as_used() {
        unresolved_is_kept(|_, _, fp| {
            std::fs::write(fp.join("lib-odd.json"), "{\"deps\": [[1,").unwrap()
        });
    }

    #[test]
    fn a_dependency_edge_no_unit_holds_keeps_every_unit_of_that_crate() {
        // A recent unit was built against `odd` at a fingerprint no unit file holds (the 1 in 434):
        // every `odd` unit takes the dependent's last use.
        unresolved_is_kept(|debug, _, _| {
            let app = unit(debug, "app", 3, SystemTime::now() - DAY);
            let fp = debug.join(".fingerprint").join(&app);
            std::fs::write(
                fp.join("lib-app.json"),
                r#"{"rustc":1,"deps":[[7,"odd",false,12345]]}"#,
            )
            .unwrap();
            stamp(&fp, SystemTime::now() - DAY);
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_or_a_link_to_dev_zero_in_a_fingerprint_dir_does_not_hang_the_sweep() {
        // T13827: a FIFO named like a fingerprint json would block an open() forever, and a link to
        // /dev/zero would read without end, both while the sweep holds the targets' cargo locks.
        let now = SystemTime::now();
        let root = scratch("cap-fifo");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let odd = unit(&debug, "odd", 1, now - 10 * DAY);
        let fp = debug.join(".fingerprint").join(&odd);
        let fifo = fp.join("x.json");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        std::os::unix::fs::symlink("/dev/zero", fp.join("lib-zero")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", fp.join("lib-zero.json")).unwrap();
        // No stamp() here: it opens every file under the dir to set its times, and would block on the FIFO.
        let stale = unit(&debug, "old", 2, now - 5 * DAY);
        let (tx, rx) = std::sync::mpsc::channel();
        let r = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(sweep(&r, None, now, cap_one(&t), false));
        });
        let rep = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the sweep hung on a FIFO or /dev/zero");
        // Creating the FIFO and links made `odd` fresh, so the cap takes the other unit.
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(present(&debug, &stale), [false; 4], "the stale unit stayed");
        assert!(fifo.exists(), "the fresh unit with the FIFO went");
    }

    #[test]
    fn a_fingerprint_file_is_read_as_cargo_writes_it_little_endian() {
        // T13890 (reviewer M6): cargo writes a unit's fingerprint u64 as the hex of its little-endian
        // bytes, and the `deps` of a dependent carry the same u64 as a decimal number. Spelled out
        // here, not through swap_bytes, so a reader that drops or doubles the swap fails.
        let root = scratch("fp-order");
        let fp = root.join(".fingerprint");
        let key = "dep-00000000000000aa";
        std::fs::create_dir_all(fp.join(key)).unwrap();
        std::fs::write(fp.join(key).join("lib-dep"), "f5849ecfd03e39d6").unwrap();
        let (by_fp, _) = fingerprint_graph(&fp);
        assert_eq!(
            by_fp.get(&0xd639_3ed0_cf9e_84f5).map(String::as_str),
            Some("00000000000000aa"),
            "{by_fp:?}"
        );
        assert_eq!(by_fp.len(), 1, "{by_fp:?}");
    }

    #[test]
    fn a_test_binary_and_its_package_fingerprint_are_one_unit() {
        // `deps/headless-<h>` carries the test target's name, `.fingerprint/hyperpanes-core-<h>` the
        // package's; the shared hash makes them one unit, built when the fingerprint says.
        let now = SystemTime::now();
        let root = scratch("cap-testbin");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let h = "00000000000000aa";
        let bin = debug.join("deps").join(format!("headless-{h}"));
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, vec![1u8; 100 * 1024]).unwrap();
        stamp(&bin, now - 10 * DAY);
        let fp = debug
            .join(".fingerprint")
            .join(format!("hyperpanes-core-{h}"));
        std::fs::create_dir_all(&fp).unwrap();
        std::fs::write(
            fp.join("test-integration-test-headless.json"),
            r#"{"deps":[]}"#,
        )
        .unwrap();
        stamp(&fp, now - DAY / 2);
        let stale = unit(&debug, "old", 2, now - 5 * DAY);
        let rep = sweep(&root, None, now, cap_one(&t), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert!(bin.exists(), "the test binary built half a day ago went");
        assert_eq!(present(&debug, &stale), [false; 4], "the stale unit stayed");
    }

    #[test]
    fn a_recent_fingerprint_keeps_a_unit_built_long_ago() {
        // Cargo rewrites a unit's fingerprint when it recompiles it: the newest mtime in the unit counts.
        let now = SystemTime::now();
        let root = scratch("cap-fingerprint");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let rebuilt = unit(&debug, "myapp", 1, now - 10 * DAY);
        let fp = debug.join(".fingerprint").join(&rebuilt);
        std::fs::write(fp.join("invoked.timestamp"), b"").unwrap();
        stamp_times(&fp.join("invoked.timestamp"), now - DAY / 4, now - DAY / 4);
        let stale = unit(&debug, "myapp", 2, now - 5 * DAY);
        let rep = sweep(&root, None, now, cap_one(&t), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(
            present(&debug, &rebuilt),
            [true; 4],
            "the rebuilt unit went"
        );
        assert_eq!(present(&debug, &stale), [false; 4], "the stale unit stayed");
    }

    #[test]
    fn unit_keys_group_a_crates_files() {
        let h = "0123456789abcdef";
        let key = |n: &str| unit_key(n, true).unwrap();
        assert_eq!(
            key(&format!("libmy_app-{h}.rlib")),
            key(&format!("my_app-{h}.d"))
        );
        assert_eq!(
            key(&format!("libmy_app-{h}.rmeta")),
            key(&format!("my-app-{h}"))
        );
        // A crate whose own name starts with `lib`: only the library file carries the extra prefix.
        assert_eq!(
            key(&format!("liblibc-{h}.rlib")),
            key(&format!("libc-{h}.d"))
        );
        assert_eq!(
            key(&format!("libc-{h}.d")),
            unit_key(&format!("libc-{h}"), false).unwrap()
        );
        assert_eq!(unit_key("not-a-unit.d", true), None);
    }

    #[test]
    fn a_locked_target_is_not_pruned() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-locked", now);
        let held = File::open(debug.join(".cargo-lock")).unwrap();
        held.lock().unwrap();
        let rep = sweep(&root, None, now, capped(100 * 1024), false);
        assert_eq!(rep.busy.len(), 1);
        assert!(rep.pruned.is_empty());
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
        drop(held);
    }

    #[test]
    fn a_dry_run_reports_the_pruning_and_deletes_nothing() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-dry", now);
        let rep = sweep(&root, None, now, capped(300 * 1024), true);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert_eq!(rep.pruned[0].units, 3);
        assert!(rep.freed() >= 3 * 100 * 1024);
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
    }

    #[test]
    fn a_unit_s_deps_build_and_fingerprint_entries_go_together() {
        let now = SystemTime::now();
        let root = scratch("cap-unit");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let old = unit(&debug, "my_lib", 1, now - 9 * DAY);
        let new = unit(&debug, "my_lib", 2, now - DAY / 2);
        // The cap sits between one unit and two, so exactly the old unit goes.
        let rep = sweep(&root, None, now, capped(180 * 1024), false);
        assert_eq!(rep.pruned[0].units, 1, "{rep:?}");
        assert_eq!(present(&debug, &old), [false; 4]);
        assert_eq!(present(&debug, &new), [true; 4]);
    }

    #[test]
    fn a_cap_of_zero_disables_pruning() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-zero", now);
        let rep = sweep(&root, None, now, capped(0), false);
        assert!(rep.pruned.is_empty());
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
    }

    #[cfg(unix)]
    #[test]
    fn pruning_never_follows_symlinks() {
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("cap-symlink", now);
        let outside = scratch("cap-symlink-out");
        std::fs::write(outside.join("keep.bin"), vec![1u8; 1024]).unwrap();
        // A symlinked build dir and a symlinked deps file, both keyed like a unit.
        let key = format!("myapp-{:0>KEY_LEN$x}", 77);
        std::os::unix::fs::symlink(&outside, debug.join("build").join(&key)).unwrap();
        std::os::unix::fs::symlink(
            outside.join("keep.bin"),
            debug.join("deps").join(format!("lib{key}.rlib")),
        )
        .unwrap();
        let rep = sweep(&root, None, now, capped(1), false);
        assert_eq!(rep.pruned.len(), 1, "{rep:?}");
        assert!(outside.join("keep.bin").exists(), "the link target stays");
        assert!(!keys.iter().any(|k| present(&debug, k).contains(&true)));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_incremental_dir_is_never_followed() {
        let root = scratch("inc-link");
        let now = SystemTime::now();
        let t = target(&root, "app", now - DAY, now - 4 * DAY);
        // Incremental state moved elsewhere (another disk, say) and linked back in.
        let outside = scratch("inc-link-out");
        std::fs::create_dir_all(outside.join("old-3/s-c")).unwrap();
        touch_dir(&outside.join("old-3"), now - 10 * DAY);
        let inc = t.join("debug/incremental");
        std::fs::remove_dir_all(&inc).unwrap();
        std::os::unix::fs::symlink(&outside, &inc).unwrap();
        for dry_run in [true, false] {
            let rep = sweep(&root, None, now, SweepAges::default(), dry_run);
            assert!(rep.incremental.is_empty(), "{rep:?}");
            assert!(outside.join("old-3/s-c").exists(), "the link target stays");
            assert!(inc.is_symlink());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_cargo_lock_reads_as_busy_and_creates_nothing() {
        let root = scratch("lock-link");
        let now = SystemTime::now();
        let t = target(&root, "app", now - 40 * DAY, now - 40 * DAY);
        let outside = scratch("lock-link-out");
        let lock = t.join("debug/.cargo-lock");
        std::fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(outside.join("made-by-sweep"), &lock).unwrap();
        touch_dir(&t.join("debug"), now - 40 * DAY);
        let rep = sweep(&root, None, now, SweepAges::default(), false);
        assert_eq!(rep.busy, vec![t.clone()], "{rep:?}");
        assert!(t.exists(), "a doubt never deletes");
        assert!(
            !outside.join("made-by-sweep").exists(),
            "nothing is created where the link points"
        );
    }

    /// T13733: only the unit idle age (`idle`) and the min idle floor (`min_idle`) apply.
    fn idle_only(idle: Duration, min_idle: Duration) -> SweepAges {
        SweepAges {
            max_bytes: 0,
            total_bytes: 0,
            unit_idle: idle,
            min_idle,
            ..SweepAges::default()
        }
    }

    /// T13733: only the total budget and the min idle floor apply.
    fn budget_only(total_bytes: u64) -> SweepAges {
        SweepAges {
            max_bytes: 0,
            unit_idle: Duration::ZERO,
            total_bytes,
            ..SweepAges::default()
        }
    }

    #[test]
    fn a_unit_unused_past_the_unit_idle_age_goes_whatever_the_size() {
        // Units used 10, 9, 8, 7 and 6 days ago; the target is far under any cap.
        let now = SystemTime::now();
        let (root, debug, keys) = five_units("idle-units", now);
        let rep = sweep(
            &root,
            None,
            now,
            idle_only(7 * DAY + DAY / 2, TARGET_MIN_IDLE),
            false,
        );
        assert_eq!(rep.idle_units.len(), 1, "{rep:?}");
        assert_eq!(rep.idle_units[0].units, 3);
        assert!(rep.pruned.is_empty() && rep.budget.is_none());
        for k in &keys[..3] {
            assert_eq!(present(&debug, k), [false; 4], "{k}");
        }
        for k in &keys[3..] {
            assert_eq!(present(&debug, k), [true; 4], "{k}");
        }
        assert_eq!(rep.sizes.len(), 1);
        assert!(rep.sizes[0].after < rep.sizes[0].before);
    }

    #[test]
    fn the_unit_idle_age_never_goes_below_the_min_idle_floor_and_zero_is_off() {
        let now = SystemTime::now();
        let root = scratch("idle-floor");
        let t = target(&root, "app", now - DAY, now - DAY);
        let debug = t.join("debug");
        let key = unit(&debug, "myapp", 1, now - DAY);
        let rep = sweep(
            &root,
            None,
            now,
            idle_only(Duration::from_secs(3600), 2 * DAY),
            false,
        );
        assert!(rep.idle_units.is_empty(), "{rep:?}");
        assert_eq!(present(&debug, &key), [true; 4]);
        let (root, debug, keys) = five_units("idle-off", now);
        let rep = sweep(
            &root,
            None,
            now,
            idle_only(Duration::ZERO, TARGET_MIN_IDLE),
            false,
        );
        assert!(rep.idle_units.is_empty(), "{rep:?}");
        assert!(keys.iter().all(|k| present(&debug, k) == [true; 4]));
    }

    /// Two targets `a` and `b` whose units interleave in age: a 9 and 5 days, b 8 and 4 days.
    fn two_targets(tag: &str, now: SystemTime) -> (PathBuf, [PathBuf; 2], [String; 4]) {
        let root = scratch(tag);
        let a = target(&root, "a", now - DAY, now - DAY).join("debug");
        let b = target(&root, "b", now - DAY, now - DAY).join("debug");
        let keys = [
            unit(&a, "alib", 1, now - 9 * DAY),
            unit(&a, "alib", 2, now - 5 * DAY),
            unit(&b, "blib", 3, now - 8 * DAY),
            unit(&b, "blib", 4, now - 4 * DAY),
        ];
        (root, [a, b], keys)
    }

    #[test]
    fn over_the_budget_units_go_least_recently_used_across_the_targets() {
        let now = SystemTime::now();
        let (root, [a, b], [a9, a5, b8, b4]) = two_targets("budget-lru", now);
        let total = measure(&[root.join("a"), root.join("b")], &mut HashSet::new());
        // Two units must go: the oldest of each target, not both of the older target. The budget is
        // set from the measured unit size, not a byte count that holds on one filesystem only.
        let u = unit_size(&a, &a9);
        let limit = total - u - u / 2;
        let rep = sweep(&root, None, now, budget_only(limit), false);
        let budget = rep.budget.as_ref().expect("over budget");
        assert!(!budget.still_over, "{budget:?}");
        assert_eq!(budget.per_target.len(), 2, "{budget:?}");
        assert!(budget.per_target.iter().all(|(_, n, _)| *n == 1));
        assert_eq!(present(&a, &a9), [false; 4]);
        assert_eq!(present(&b, &b8), [false; 4]);
        assert_eq!(present(&a, &a5), [true; 4]);
        assert_eq!(present(&b, &b4), [true; 4]);
        let after: u64 = rep.sizes.iter().map(|s| s.after).sum();
        assert!(after <= limit, "{rep:?}");
    }

    #[test]
    fn under_the_budget_or_with_it_off_nothing_goes() {
        let now = SystemTime::now();
        let (root, [a, b], keys) = two_targets("budget-under", now);
        let rep = sweep(&root, None, now, budget_only(1 << 30), false);
        assert!(rep.budget.is_none(), "{rep:?}");
        let rep = sweep(&root, None, now, budget_only(0), false);
        assert!(rep.budget.is_none(), "{rep:?}");
        assert_eq!(present(&a, &keys[0]), [true; 4]);
        assert_eq!(present(&b, &keys[2]), [true; 4]);
    }

    #[test]
    fn the_budget_never_takes_a_unit_used_within_the_min_idle_window() {
        let now = SystemTime::now();
        let root = scratch("budget-recent");
        let a = target(&root, "a", now - DAY, now - DAY).join("debug");
        let keys: Vec<String> = (0..3u32).map(|i| unit(&a, "alib", i, now - DAY)).collect();
        let rep = sweep(&root, None, now, budget_only(1024), false);
        let budget = rep.budget.as_ref().expect("over budget");
        assert!(
            budget.still_over && budget.per_target.is_empty(),
            "{budget:?}"
        );
        assert!(keys.iter().all(|k| present(&a, k) == [true; 4]));
    }

    #[test]
    fn a_busy_target_counts_toward_the_budget_but_is_never_pruned() {
        let now = SystemTime::now();
        let (root, [a, b], [a9, a5, b8, b4]) = two_targets("budget-busy", now);
        let total = measure(&[root.join("a"), root.join("b")], &mut HashSet::new());
        let held = File::open(b.join(".cargo-lock")).unwrap();
        held.lock().unwrap();
        let u = unit_size(&a, &a9);
        let rep = sweep(&root, None, now, budget_only(total - u - u / 2), false);
        assert_eq!(rep.busy.len(), 1, "{rep:?}");
        // b's bytes count, so both of a's units go, and b's stay.
        assert_eq!(present(&a, &a9), [false; 4]);
        assert_eq!(present(&a, &a5), [false; 4]);
        assert_eq!(present(&b, &b8), [true; 4]);
        assert_eq!(present(&b, &b4), [true; 4]);
        drop(held);
    }

    #[test]
    fn a_dry_run_plans_the_idle_units_and_the_budget_and_deletes_nothing() {
        let now = SystemTime::now();
        let (root, [a, b], keys) = two_targets("budget-dry", now);
        let total = measure(&[root.join("a"), root.join("b")], &mut HashSet::new());
        let ages = SweepAges {
            max_bytes: 0,
            unit_idle: 7 * DAY,
            total_bytes: total - 250 * 1024,
            ..SweepAges::default()
        };
        let rep = sweep(&root, None, now, ages, true);
        // a's 9-day and b's 8-day units go to the idle age; the budget then takes a's 5-day unit.
        assert_eq!(
            rep.idle_units.iter().map(|u| u.units).sum::<usize>(),
            2,
            "{rep:?}"
        );
        let budget = rep.budget.as_ref().expect("over budget");
        assert_eq!(budget.per_target.len(), 1, "{budget:?}");
        assert!(budget.per_target[0].0.ends_with("a"));
        assert!(rep.freed() >= 3 * 100 * 1024);
        let after: u64 = rep.sizes.iter().map(|s| s.after).sum();
        assert_eq!(after, total - rep.freed(), "{rep:?}");
        assert_eq!(present(&a, &keys[0]), [true; 4]);
        assert_eq!(present(&b, &keys[2]), [true; 4]);
    }

    #[test]
    fn parses_the_idle_window_and_reads_the_knobs() {
        assert_eq!(parse_idle("48h").unwrap(), 2 * DAY);
        assert_eq!(parse_idle("2d").unwrap(), 2 * DAY);
        assert_eq!(parse_idle("90").unwrap(), Duration::from_secs(90));
        assert!(parse_idle("soon").is_err());
        let a = SweepAges::from_lookup(&|k| match k {
            MAX_ENV => Some("10G".into()),
            MIN_IDLE_ENV => Some("12h".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(a.max_bytes, 10 << 30);
        assert_eq!(a.min_idle, Duration::from_secs(12 * 3600));
        assert_eq!(a.unit_idle, UNIT_IDLE_MAX_AGE);
        assert_eq!(a.total_bytes, TOTAL_MAX_BYTES);
        assert!(SweepAges::from_lookup(&|_| Some("x".into())).is_err());
        // T13733: the unit idle age and the total budget, and 0 for off.
        let b = SweepAges::from_lookup(&|k| match k {
            UNIT_IDLE_ENV => Some("3d".into()),
            TOTAL_MAX_ENV => Some("100G".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!((b.unit_idle, b.total_bytes), (3 * DAY, 100 << 30));
        let off = SweepAges::from_lookup(&|k| match k {
            UNIT_IDLE_ENV | TOTAL_MAX_ENV => Some("0".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!((off.unit_idle, off.total_bytes), (Duration::ZERO, 0));
        assert_eq!(SweepAges::default().unit_idle, 7 * DAY);
        assert_eq!(SweepAges::default().total_bytes, 80 << 30);
    }
}
