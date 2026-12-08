//! `hyperpanes worker` — headless work-queue drain loop (worker runner MVP, issue #10).
//!
//! Usage:
//! ```text
//! hyperpanes worker --queue <name> [--worker <id>] [--count N] [--worktree --base <committish>] \
//!   [--worktree-root <dir>] [--min-free <size>] [--max-cache-slots <n>] \
//!   [--allow-empty-result] [--retry-window <secs>] [--nack-delay <ms>] \
//!   [--stream] [--log-dir <dir>] [--linger <secs>] -- <cmd> [args...]
//! ```
//!
//! Discovers the running app's control API from `control.json` (or `HYPERPANES_CONTROL_FILE`),
//! then loops: **claim** one task → run `<cmd>` as a child with the task injected via env
//! (`HP_TASK_ID`, `HP_TASK_PAYLOAD`, `HP_FENCING_TOKEN`, `HP_QUEUE`, `HP_TASK_TITLE`) → **ack**
//! on child exit 0 / **nack** on non-zero → repeat until a claim comes back empty, then exit 0
//! (so a hyperpanes pane running the worker auto-closes on drain).
//!
//! Flags: `--count N` runs N competing workers in this process (#11); `--worktree` runs each
//! task in a throwaway git worktree that auto-removes (#14), forked from `--base <committish>`
//! (any branch, tag, or sha) — `--base` is REQUIRED with `--worktree`: the old implicit fork
//! point was the runner cwd's HEAD, i.e. whatever a shared checkout happened to have checked
//! out, and `--base HEAD` stays expressible for anyone who really means that;
//! Worktree storage is disk-backed, never `/tmp` (RAM-backed tmpfs with a per-user quota on many
//! hosts; cold Rust builds there exhaust it): task worktrees live under
//! `<root>/<repo-key>/wt/` where `<root>` is `--worktree-root`, else `HYPERPANES_WORKTREE_ROOT`,
//! else `<cache_dir>/worktrees`. Each worktree holds an flock owner lock; at startup the runner
//! sweeps orphans (worktrees whose lock is free = owner dead) of that repo. Each task also gets
//! an exclusive warm build-cache slot, exported as `HP_WORKTREE_CACHE_DIR` (languages stay the
//! persona's business: e.g. `CARGO_TARGET_DIR=$HP_WORKTREE_CACHE_DIR/cargo-target`). Before each
//! worktree the runner requires `--min-free <size>` (env `HYPERPANES_WORKTREE_MIN_FREE`, default
//! 10GiB, 0 disables) free on the root's filesystem, else it nacks the task and stops.
//! A `--worktree` task's result is its commits (#86): exit 0 with NO commit on the task branch
//! beyond the exact base sha it forked from is not done — the task is failed (nack,
//! requeue=false) with `no commit on <branch> beyond base <sha>`. Before the worktree is removed,
//! any uncommitted work (tracked + untracked, non-ignored) is saved as a patch under
//! `<root>/<repo-key>/evidence/` (kept 14 days) and named in the reason, on every exit path.
//! `--allow-empty-result` (env `HYPERPANES_WORKER_ALLOW_EMPTY_RESULT=1`) acks an empty exit 0
//! for queues whose tasks legitimately produce no commit (read-only checks, reports).
//! `--retry-window <secs>` keeps
//! polling after the queue empties so backoff retries get reclaimed, and `--nack-delay <ms>`
//! overrides the retry backoff (#13). A lease heartbeat renews the lease from the claim to the
//! ack/nack, worktree setup and teardown included, so neither a long task nor a slow
//! `git worktree add` gets it reclaimed mid-flight (#12).
//!
//! Visibility flags (a headless `claude -p` child prints nothing until it exits, and the pane
//! auto-closes the moment the queue drains, so a run could finish leaving no trace):
//! `--stream` renders the child's Claude `--output-format stream-json` events as readable
//! progress lines (non-JSON output passes through); `--log-dir <dir>` tees every child's raw
//! output to `<dir>/<queue>-<taskId>.log`, which outlives the pane; `--linger <secs>` holds the
//! process open after the drain so the pane stays readable. All three default off = the original
//! inherit-stdio, exit-on-drain behaviour.
//!
//! The child reads its task from the environment, so
//! shell expansion like `$HP_TASK_PAYLOAD` needs an explicit inner shell:
//! `-- sh -c 'claude -p "$HP_TASK_PAYLOAD"'`.
//!
//! Relaunch resilience: with the session daemon on, a worker pane outlives a GUI relaunch, but
//! the relaunched control server binds a fresh port and mints a fresh token (rewriting
//! `control.json`). Every control call therefore goes through [`Control`], which on a transport
//! error or HTTP 401 re-reads the control file it resolved at startup (never a different one)
//! and retries. claim/ack/nack keep retrying (~1s
//! apart) until a reconnect window (default 5 min; override with `HP_WORKER_RECONNECT_SECS`,
//! read once at startup) has elapsed since the first failure; the lease heartbeat never gives
//! up on transient failures (only 409/404 stop it). The claim carries `holderPid` so the server
//! can keep a live holder's claim (and fencing token) across its own boot recovery.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hyperpanes_core::worktree_store::{self, acquire_slot_capped, fmt_bytes, parse_size, TaskLock};
use serde::Deserialize;

/// Parsed `hyperpanes worker` invocation.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkerArgs {
    pub queue: String,
    pub worker: String,
    /// Number of concurrent competing workers to run in this process (#11).
    pub count: usize,
    /// Keep polling this many seconds after the queue empties, to reclaim backoff retries
    /// within one run (#13); 0 = exit on the first empty claim.
    pub retry_window_secs: u64,
    /// Override the nack backoff (ms) on failure; None = the queue's default (#13).
    pub nack_delay_ms: Option<i64>,
    /// Run each task in a throwaway git worktree, auto-removed on exit (#14).
    pub worktree: bool,
    /// Fork point for `--worktree` task worktrees: any committish (branch, tag, sha). Required
    /// with `--worktree` (parse rejects the combination without it): the old implicit fallback —
    /// the runner cwd's HEAD, whatever a shared checkout happened to have checked out — is the
    /// footgun `--base` exists to remove. `None` only when `--worktree` is off.
    pub base: Option<String>,
    /// `--worktree-root <dir>`: where task worktrees live (overrides `HYPERPANES_WORKTREE_ROOT`).
    pub worktree_root: Option<PathBuf>,
    /// `--min-free <size>` in bytes (overrides `HYPERPANES_WORKTREE_MIN_FREE`); `None` = unset.
    pub min_free: Option<u64>,
    /// `--max-cache-slots <n>` (overrides `HYPERPANES_WORKTREE_MAX_SLOTS`); `Some(0)` = no cap.
    pub max_cache_slots: Option<usize>,
    /// `--slot-max-size <size>` (overrides `HYPERPANES_WORKTREE_SLOT_MAX`); `Some(0)` = off.
    pub slot_max_size: Option<u64>,
    /// `--cache-max-size <size>` (overrides `HYPERPANES_WORKTREE_CACHE_MAX`); `Some(0)` = off.
    pub cache_max_size: Option<u64>,
    /// `--soft-free <size>` (overrides `HYPERPANES_WORKTREE_SOFT_FREE`); `Some(0)` = off.
    pub soft_free: Option<u64>,
    /// `--allow-empty-result`: with `--worktree`, ack an exit-0 task even when its branch has no
    /// commit beyond the base (read-only checks, reports). Off = such a task fails (#86). The
    /// env `HYPERPANES_WORKER_ALLOW_EMPTY_RESULT` turns it on too (resolved in `WtStore::init`).
    pub allow_empty_result: bool,
    /// `--prune-cache`: one-shot cache prune of the worktree root; needs no queue or control plane.
    pub prune_cache: bool,
    /// `--dry-run` (with `--prune-cache`): print the plan, delete nothing.
    pub dry_run: bool,
    /// Render the child's Claude `--output-format stream-json` lines as readable progress
    /// instead of raw JSON, so a worker pane shows what the agent is doing while it runs.
    pub stream: bool,
    /// Tee every child's raw output to `<dir>/<queue>-<taskId>.log`, so the transcript survives
    /// the pane closing when the queue drains. `None` = no logs (frozen behaviour).
    pub log_dir: Option<PathBuf>,
    /// Stay alive this many seconds after the queue drains, so the pane (which auto-closes when
    /// this process exits) stays readable. 0 = exit immediately, as before.
    pub linger_secs: u64,
    /// Everything after `--`: program + args, executed directly (no shell).
    pub child: Vec<String>,
}

/// The bits of `control.json` the worker needs to reach the control API.
#[derive(Deserialize)]
struct Discovery {
    port: u16,
    token: String,
    /// Written only when the app binds a SPECIFIC address (mobile-client remote access);
    /// omitted for the default loopback bind. When present it is the only address the
    /// server listens on, so the worker must dial it rather than loopback.
    #[serde(rename = "bindAddress", default)]
    bind_address: Option<String>,
}

/// Only the task fields the worker uses (control API serializes camelCase).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    payload: String,
    fencing_token: u64,
    /// ms-epoch lease deadline from the claim; drives the heartbeat interval (#12).
    #[serde(default)]
    visibility_deadline: Option<i64>,
    /// retry accounting from the queue, for logging the nack outcome (#13).
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    max_attempts: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimOut {
    tasks: Vec<Task>,
}

/// True if argv requests worker mode: `hyperpanes worker ...` (subcommand in argv[1]).
pub fn wants_worker(argv: &[String]) -> bool {
    argv.get(1).map(|a| a == "worker").unwrap_or(false)
}

/// Parse `worker --queue <q> [--worker <id>] -- <cmd...>`.
/// `argv[0]` is the program, `argv[1]` is `worker`; parsing starts at index 2.
#[cfg(test)]
pub fn parse_args(argv: &[String]) -> Result<WorkerArgs, String> {
    parse_args_with(argv, &|| None)
}

/// [`parse_args`] with a fallback queue for when `--queue` is omitted (the registered
/// project that owns the cwd, see `project_queue::default_queue_for`).
pub fn parse_args_with(
    argv: &[String],
    default_queue: &dyn Fn() -> Option<String>,
) -> Result<WorkerArgs, String> {
    let mut queue: Option<String> = None;
    let mut worker: Option<String> = None;
    let mut count_arg: Option<String> = None;
    let mut retry_window_arg: Option<String> = None;
    let mut nack_delay_arg: Option<String> = None;
    let mut linger_arg: Option<String> = None;
    let mut log_dir: Option<PathBuf> = None;
    let mut stream = false;
    let mut worktree = false;
    let mut base: Option<String> = None;
    let mut worktree_root: Option<PathBuf> = None;
    let mut min_free_arg: Option<String> = None;
    let mut max_slots_arg: Option<String> = None;
    let mut slot_max_arg: Option<String> = None;
    let mut cache_max_arg: Option<String> = None;
    let mut soft_free_arg: Option<String> = None;
    let mut prune_cache = false;
    let mut dry_run = false;
    let mut allow_empty_result = false;
    let mut child: Vec<String> = Vec::new();
    let mut i = 2;
    while i < argv.len() {
        let a = argv[i].as_str();
        match a {
            "--queue" | "-q" => {
                queue = Some(argv.get(i + 1).ok_or("--queue needs a value")?.clone());
                i += 2;
            }
            "--worker" | "-w" => {
                worker = Some(argv.get(i + 1).ok_or("--worker needs a value")?.clone());
                i += 2;
            }
            "--count" | "-n" => {
                count_arg = Some(argv.get(i + 1).ok_or("--count needs a value")?.clone());
                i += 2;
            }
            "--retry-window" => {
                retry_window_arg = Some(
                    argv.get(i + 1)
                        .ok_or("--retry-window needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--nack-delay" => {
                nack_delay_arg = Some(argv.get(i + 1).ok_or("--nack-delay needs a value")?.clone());
                i += 2;
            }
            "--worktree" => {
                worktree = true;
                i += 1;
            }
            "--base" => {
                base = Some(argv.get(i + 1).ok_or("--base needs a value")?.clone());
                i += 2;
            }
            "--worktree-root" => {
                worktree_root = Some(PathBuf::from(
                    argv.get(i + 1).ok_or("--worktree-root needs a value")?,
                ));
                i += 2;
            }
            "--min-free" => {
                min_free_arg = Some(argv.get(i + 1).ok_or("--min-free needs a value")?.clone());
                i += 2;
            }
            "--max-cache-slots" => {
                max_slots_arg = Some(
                    argv.get(i + 1)
                        .ok_or("--max-cache-slots needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--slot-max-size" => {
                slot_max_arg = Some(
                    argv.get(i + 1)
                        .ok_or("--slot-max-size needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--cache-max-size" => {
                cache_max_arg = Some(
                    argv.get(i + 1)
                        .ok_or("--cache-max-size needs a value")?
                        .clone(),
                );
                i += 2;
            }
            "--soft-free" => {
                soft_free_arg = Some(argv.get(i + 1).ok_or("--soft-free needs a value")?.clone());
                i += 2;
            }
            "--prune-cache" => {
                prune_cache = true;
                i += 1;
            }
            "--allow-empty-result" => {
                allow_empty_result = true;
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--stream" => {
                stream = true;
                i += 1;
            }
            "--log-dir" => {
                log_dir = Some(PathBuf::from(
                    argv.get(i + 1).ok_or("--log-dir needs a value")?,
                ));
                i += 2;
            }
            "--linger" => {
                linger_arg = Some(argv.get(i + 1).ok_or("--linger needs a value")?.clone());
                i += 2;
            }
            "--" => {
                child = argv[i + 1..].to_vec();
                break;
            }
            other => {
                if let Some(v) = other.strip_prefix("--queue=") {
                    queue = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--worker=") {
                    worker = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--count=") {
                    count_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--retry-window=") {
                    retry_window_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--nack-delay=") {
                    nack_delay_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--base=") {
                    base = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--worktree-root=") {
                    worktree_root = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--min-free=") {
                    min_free_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--max-cache-slots=") {
                    max_slots_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--slot-max-size=") {
                    slot_max_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--cache-max-size=") {
                    cache_max_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--soft-free=") {
                    soft_free_arg = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--log-dir=") {
                    log_dir = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--linger=") {
                    linger_arg = Some(v.to_string());
                } else {
                    return Err(format!("unexpected argument: {other}"));
                }
                i += 1;
            }
        }
    }
    if dry_run && !prune_cache {
        return Err("--dry-run only applies to --prune-cache".to_string());
    }
    let queue = if prune_cache {
        // A one-shot maintenance command: no queue, no child, no control plane.
        queue.unwrap_or_default()
    } else {
        queue.or_else(default_queue).ok_or(
            "missing --queue <name> (and the current directory is not inside a registered project)",
        )?
    };
    if worktree && base.is_none() {
        return Err(
            "--worktree now requires --base <committish>: the fork point for task worktrees must \
             be explicit, not whatever the shared checkout's HEAD happens to be. Use `--base main` \
             for independent work, or `--base <your-integration-branch>` for a dependent wave \
             (`--base HEAD` keeps the old behaviour if you really mean it)."
                .to_string(),
        );
    }
    if child.is_empty() && !prune_cache {
        return Err("missing child command after `--`".to_string());
    }
    let worker = worker.unwrap_or_else(default_worker_name);
    let count = match count_arg {
        Some(c) => {
            let n: usize = c
                .parse()
                .map_err(|_| format!("--count must be a positive integer, got '{c}'"))?;
            if n == 0 {
                return Err("--count must be >= 1".to_string());
            }
            n
        }
        None => 1,
    };
    let retry_window_secs = match retry_window_arg {
        Some(s) => s
            .parse()
            .map_err(|_| format!("--retry-window must be a non-negative integer, got '{s}'"))?,
        None => 0,
    };
    let nack_delay_ms = match nack_delay_arg {
        Some(s) => Some(
            s.parse()
                .map_err(|_| format!("--nack-delay must be an integer (ms), got '{s}'"))?,
        ),
        None => None,
    };
    let linger_secs = match linger_arg {
        Some(s) => s
            .parse()
            .map_err(|_| format!("--linger must be a non-negative integer (secs), got '{s}'"))?,
        None => 0,
    };
    let min_free = match min_free_arg {
        Some(s) => Some(parse_size(&s).map_err(|e| format!("--min-free: {e}"))?),
        None => None,
    };
    let max_cache_slots = match max_slots_arg {
        Some(s) => Some(parse_max_slots(&s).map_err(|e| format!("--max-cache-slots: {e}"))?),
        None => None,
    };
    let size_flag = |name: &str, v: Option<String>| -> Result<Option<u64>, String> {
        v.map(|s| parse_size(&s).map_err(|e| format!("{name}: {e}")))
            .transpose()
    };
    let slot_max_size = size_flag("--slot-max-size", slot_max_arg)?;
    let cache_max_size = size_flag("--cache-max-size", cache_max_arg)?;
    let soft_free = size_flag("--soft-free", soft_free_arg)?;
    Ok(WorkerArgs {
        queue,
        worker,
        count,
        retry_window_secs,
        nack_delay_ms,
        worktree,
        base,
        worktree_root,
        min_free,
        max_cache_slots,
        slot_max_size,
        cache_max_size,
        soft_free,
        allow_empty_result,
        prune_cache,
        dry_run,
        stream,
        log_dir,
        linger_secs,
        child,
    })
}

/// `--max-cache-slots` / `HYPERPANES_WORKTREE_MAX_SLOTS`: a non-negative integer, `0` = no cap.
fn parse_max_slots(s: &str) -> Result<usize, String> {
    s.trim()
        .parse()
        .map_err(|_| format!("must be a non-negative integer (0 = no cap), got '{s}'"))
}

/// pid-suffixed default so two bare `hyperpanes worker` invocations don't share an id.
fn default_worker_name() -> String {
    format!("worker-{}", std::process::id())
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Which `control.json` this runner talks to: env override `HYPERPANES_CONTROL_FILE`, else the
/// state-dir default. Panes may inherit `HYPERPANES_CONTROL_FILE` set-but-empty from the app;
/// treat empty as unset. Resolved ONCE at startup: every later rediscovery re-reads this same
/// file, so a runner can never hop onto a different (e.g. dev) instance mid-run.
fn control_file_path() -> PathBuf {
    std::env::var_os("HYPERPANES_CONTROL_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(hyperpanes_core::persistence::paths::control_json)
}

/// Read and parse the control file at `path`.
fn load_discovery_from(path: &Path) -> Result<Discovery, Box<dyn Error>> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        format!(
            "cannot read control.json at {} ({e}); is the app running with the control API enabled?",
            path.display()
        )
    })?;
    Ok(serde_json::from_str(&raw)?)
}

/// Base URL the worker dials for the control API.
///
/// Honours a specific `bindAddress`: that is a single-socket bind, so loopback is NOT
/// listening and every claim fails with ConnectionRefused — the worker then exits before
/// claiming, which from the outside looks like an empty queue rather than a config fault.
/// An unspecified (`0.0.0.0`/`::`) or absent bind does listen on loopback, so prefer it.
fn control_base(disco: &Discovery) -> String {
    crate::control_cli::base_url(disco.port, disco.bind_address.as_deref())
}

/// `hyperpanes worker --prune-cache [--dry-run]`: resolve the root like the worker does, then
/// prune every idle slot against the caps. Touches no queue and no control plane.
fn run_prune_cache(args: &WorkerArgs) -> Result<(), Box<dyn Error>> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot resolve cwd: {e}"))?;
    let root = worktree_store::root_from_env(args.worktree_root.as_deref(), &cwd);
    let policy = worktree_store::CachePolicy::resolve(
        args.slot_max_size,
        args.cache_max_size,
        args.soft_free,
        &root,
    )?;
    println!(
        "prune-cache{}: root {} (slot cap {}, budget {}, soft floor {})",
        if args.dry_run { " (dry run)" } else { "" },
        root.display(),
        size_or_off(policy.slot_max),
        size_or_off(policy.cache_max),
        size_or_off(policy.soft_free)
    );
    worktree_store::prune_cache(
        &root,
        policy,
        &|| worktree_store::available_bytes(&root).ok(),
        args.dry_run,
        &|l| println!("{l}"),
    );
    sweep_shared_targets(args.dry_run, &|l| println!("{l}"));
    Ok(())
}

/// Age out the host's shared cargo targets (`hyperpanes_core::shared_targets`): stale incremental
/// sessions and targets idle past their age, never one cargo is building in. Logs one line per
/// removal and a total; silent when there is nothing to do.
fn sweep_shared_targets(dry_run: bool, log: &dyn Fn(String)) {
    use hyperpanes_core::shared_targets;
    let root = shared_targets::root_from_env();
    let home = shared_targets::home_dir();
    let ages = shared_targets::SweepAges::from_env().unwrap_or_else(|e| {
        log(format!("shared-targets: {e}; using the defaults"));
        shared_targets::SweepAges::default()
    });
    let rep = shared_targets::sweep(
        &root,
        home.as_deref(),
        std::time::SystemTime::now(),
        ages,
        dry_run,
    );
    if let Some(why) = rep.refused.as_deref() {
        log(format!(
            "shared-targets: refused to sweep {}: {why} (set {} to a dir of cargo targets)",
            root.display(),
            shared_targets::ROOT_ENV
        ));
        return;
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    for (p, n) in rep.idle_targets.iter() {
        log(format!(
            "shared-targets: {verb} idle target {} ({})",
            p.display(),
            fmt_bytes(*n)
        ));
    }
    for (p, n) in rep.incremental.iter() {
        log(format!(
            "shared-targets: {verb} stale incremental {} ({})",
            p.display(),
            fmt_bytes(*n)
        ));
    }
    for p in rep.pruned.iter() {
        let name = p.target.file_name().map_or_else(
            || p.target.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let secs = p.min_idle.as_secs();
        let idle = match secs {
            s if s > 0 && s % 86400 == 0 => format!("{}d", s / 86400),
            s if s > 0 && s % 3600 == 0 => format!("{}h", s / 3600),
            s => format!("{s}s"),
        };
        if p.units > 0 {
            log(format!(
                "shared-targets: {name}: {} {} in {} units unused >{idle} ({} > cap {}), now {}",
                if dry_run { "would prune" } else { "pruned" },
                fmt_bytes(p.freed),
                p.units,
                fmt_bytes(p.before),
                fmt_bytes(p.cap),
                fmt_bytes(p.after)
            ));
        }
        if p.still_over {
            log(format!(
                "shared-targets: {name}: still over cap {} at {}: the rest was used within {idle}",
                fmt_bytes(p.cap),
                fmt_bytes(p.after)
            ));
        }
    }
    let name_of = |t: &std::path::Path| {
        t.file_name().map_or_else(
            || t.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    };
    let days = |d: std::time::Duration| match d.as_secs() {
        s if s > 0 && s % 86400 == 0 => format!("{}d", s / 86400),
        s if s > 0 && s % 3600 == 0 => format!("{}h", s / 3600),
        s => format!("{s}s"),
    };
    for u in rep.idle_units.iter() {
        log(format!(
            "shared-targets: {}: {} {} in {} units unused >{}",
            name_of(&u.target),
            if dry_run { "would prune" } else { "pruned" },
            fmt_bytes(u.freed),
            u.units,
            days(u.idle)
        ));
    }
    if let Some(b) = rep.budget.as_ref() {
        for (t, n, bytes) in b.per_target.iter() {
            log(format!(
                "shared-targets: {}: {} {} in {n} units, least recently used across the targets (all {} > budget {})",
                name_of(t),
                if dry_run { "would prune" } else { "pruned" },
                fmt_bytes(*bytes),
                fmt_bytes(b.before),
                fmt_bytes(b.budget)
            ));
        }
        if b.still_over {
            log(format!(
                "shared-targets: all targets still over budget {} at {}: the rest was used within {} or is being built",
                fmt_bytes(b.budget),
                fmt_bytes(b.after),
                days(b.min_idle)
            ));
        }
    }
    if rep.sizes.iter().any(|s| s.after != s.before) {
        for s in rep.sizes.iter() {
            log(format!(
                "shared-targets: {}: {} -> {}",
                name_of(&s.target),
                fmt_bytes(s.before),
                fmt_bytes(s.after)
            ));
        }
    }
    for p in rep.not_targets.iter() {
        log(format!(
            "shared-targets: left {} alone (no cargo target: CACHEDIR.TAG and a debug/ or release/ dir)",
            p.display()
        ));
    }
    for p in rep.busy.iter() {
        log(format!(
            "shared-targets: kept {} (cargo is building in it)",
            p.display()
        ));
    }
    if rep.freed() > 0 {
        log(format!(
            "shared-targets: {verb} {} under {}",
            fmt_bytes(rep.freed()),
            root.display()
        ));
    }
}

fn size_or_off(n: u64) -> String {
    if n == 0 {
        "off".to_string()
    } else {
        fmt_bytes(n)
    }
}

/// Entry point from `main`. Drains `--queue` until empty, then returns `Ok(())`.
pub fn run(argv: &[String]) -> Result<(), Box<dyn Error>> {
    let from_project = std::cell::Cell::new(false);
    let args = match parse_args_with(argv, &|| {
        let cwd = std::env::current_dir().ok()?;
        let root = crate::sidebar::git_root_of(&cwd.to_string_lossy())?;
        let q = crate::project_queue::default_queue_for(
            Some(&root.to_string_lossy()),
            &crate::sidebar::list(),
        )?;
        from_project.set(true);
        Some(q)
    }) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("hyperpanes worker: {e}");
            eprintln!("usage: hyperpanes worker --queue <name> [--worker <id>] [--worktree --base <ref> [--worktree-root <dir>] [--min-free <size>] [--max-cache-slots <n>] [--slot-max-size <size>] [--cache-max-size <size>] [--soft-free <size>] [--allow-empty-result]] -- <cmd> [args...]");
            eprintln!("       hyperpanes worker --prune-cache [--dry-run] [--worktree-root <dir>] [--slot-max-size <size>] [--cache-max-size <size>] [--soft-free <size>]");
            return Err(e.into());
        }
    };

    if args.prune_cache {
        return run_prune_cache(&args);
    }
    if from_project.get() {
        eprintln!(
            "hyperpanes worker: no --queue given; using project queue '{}'",
            args.queue
        );
    }
    let control_file = control_file_path();
    let disco = load_discovery_from(&control_file)?;
    let base = control_base(&disco);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let ctl = Arc::new(Control::new(
        client,
        control_file,
        base.clone(),
        disco.token.clone(),
    ));

    let retry_window = Duration::from_secs(args.retry_window_secs);
    let nack_delay = args.nack_delay_ms;
    // Fork point for per-task worktrees — parse guarantees `--base` whenever `--worktree` is on
    // (the "HEAD" fallback only feeds the non-worktree path, where it is never used). Resolve it
    // up front so a typo'd committish fails loudly here, before any task is claimed.
    let fork_base = args.base.clone().unwrap_or_else(|| "HEAD".to_string());
    if args.worktree {
        validate_base(&fork_base)?;
    }
    let store: Option<WtStore> = if args.worktree {
        Some(WtStore::init(&args)?)
    } else {
        None
    };
    // Output policy shared by every worker thread: render Claude's stream-json readably and/or
    // tee raw child output to a per-task log that outlives the pane.
    let out = Arc::new(ChildOutput {
        stream: args.stream,
        log_dir: args.log_dir.clone(),
    });
    if let Some(dir) = &out.log_dir {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("worker: cannot create --log-dir {}: {e}", dir.display());
        } else {
            eprintln!("worker: per-task logs in {}", dir.display());
        }
    }

    // One worker drains in this thread; `--count N` spawns N competing workers (#11), each
    // with its own id, and the process exits once they have all seen the queue empty.
    if args.count <= 1 {
        let done = drain(
            &ctl,
            &args.queue,
            &args.worker,
            &args.child,
            retry_window,
            nack_delay,
            store.as_ref(),
            &fork_base,
            &out,
        )?;
        eprintln!(
            "[{}] queue drained — {done} task(s) acked, exiting",
            args.worker
        );
        linger(args.linger_secs);
        return Ok(());
    }

    eprintln!(
        "spawning {} workers on '{}' via {base}",
        args.count, args.queue
    );
    let mut handles = Vec::with_capacity(args.count);
    for i in 1..=args.count {
        let ctl = Arc::clone(&ctl);
        let queue = args.queue.clone();
        let child = args.child.clone();
        let worker = format!("{}-{i}", args.worker);
        let out = Arc::clone(&out);
        let fork_base = fork_base.clone();
        let store = store.clone();
        handles.push(std::thread::spawn(move || {
            match drain(
                &ctl,
                &queue,
                &worker,
                &child,
                retry_window,
                nack_delay,
                store.as_ref(),
                &fork_base,
                &out,
            ) {
                Ok(n) => {
                    eprintln!("[{worker}] drained {n} task(s)");
                    n
                }
                Err(e) => {
                    eprintln!("[{worker}] error: {e}");
                    0
                }
            }
        }));
    }
    let total: u64 = handles.into_iter().filter_map(|h| h.join().ok()).sum();
    eprintln!("all {} workers exited — {total} task(s) total", args.count);
    linger(args.linger_secs);
    Ok(())
}

/// Hold the process (and therefore its pane, which auto-closes on exit) open after the drain, so
/// the run stays readable. No-op at 0.
fn linger(secs: u64) {
    if secs == 0 {
        return;
    }
    eprintln!("worker: holding this pane open for {secs}s (--linger)");
    std::thread::sleep(Duration::from_secs(secs));
}

/// One worker's claim → run → ack/nack loop. Returns the number of tasks acked; stops when a
/// claim comes back empty. Shared by the single-worker and `--count` paths.
#[allow(clippy::too_many_arguments)]
fn drain(
    ctl: &Arc<Control>,
    queue: &str,
    worker: &str,
    child: &[String],
    retry_window: Duration,
    nack_delay_ms: Option<i64>,
    store: Option<&WtStore>,
    fork_base: &str,
    out: &ChildOutput,
) -> Result<u64, Box<dyn Error>> {
    eprintln!("[{worker}] online — draining '{queue}'");
    let mut done: u64 = 0;
    let mut empty_since: Option<Instant> = None;
    loop {
        let task = match claim_one(ctl, queue, worker)? {
            Some(t) => {
                empty_since = None;
                t
            }
            None => {
                // Queue empty. With a retry window, keep polling so backoff retries (#13) get
                // reclaimed within this run; otherwise exit on the first empty claim.
                if retry_window.is_zero() {
                    return Ok(done);
                }
                let since = *empty_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= retry_window {
                    return Ok(done);
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        eprintln!(
            "[{worker}] >> claimed {} (fence {}) :: {}",
            short(&task.id),
            task.fencing_token,
            task.title
        );
        // Renew the lease from the claim to the ack/nack: the disk guard, the worktree setup and
        // teardown and the result check all run under it, not only the child.
        let heartbeat = Heartbeat::start(ctl, &task);

        // Disk guard: a worktree (and its build cache) needs real free space. Short on it, first
        // evict idle cache slots (least recently used first, any repo under the root) so slots
        // left over from a concurrency peak don't pin the disk; only if that still isn't enough,
        // treat it as the machine-wide condition it is: create nothing, nack once with a long
        // backoff and STOP this worker rather than churning through the queue burning attempts.
        if let Some(st) = store {
            enforce_cache_limits(&st.root, st.policy, worker);
            if st.min_free > 0 {
                let low_disk =
                    |r: &Path| worktree_store::available_bytes(r).is_ok_and(|a| a < st.min_free);
                if low_disk(&st.root) {
                    for p in worktree_store::evict_idle_slots(&st.root, || !low_disk(&st.root)) {
                        eprintln!(
                            "[{worker}] disk guard: evicted idle cache slot {}",
                            p.display()
                        );
                    }
                }
                if let Ok(avail) = worktree_store::available_bytes(&st.root) {
                    if avail < st.min_free {
                        let reason = format!(
                            "insufficient disk space for a worktree on {}: {} free < {} required (set HYPERPANES_WORKTREE_MIN_FREE / --min-free; 0 disables)",
                            st.root.display(),
                            fmt_bytes(avail),
                            fmt_bytes(st.min_free)
                        );
                        eprintln!("[{worker}] !! {reason}");
                        eprintln!("[{worker}] !! child NOT run — stopping this worker");
                        heartbeat.stop();
                        let state = nack(
                            ctl,
                            &task.id,
                            task.fencing_token,
                            &reason,
                            Some(nack_delay_ms.unwrap_or(60_000)),
                            true,
                        )?;
                        eprintln!(
                            "[{worker}] !! nacked {} (attempt {}/{}) → {state}",
                            short(&task.id),
                            task.attempts,
                            task.max_attempts
                        );
                        return Ok(done);
                    }
                }
            }
        }

        // Optional per-task throwaway worktree (#14): create it, run the child there, remove it
        // after (the commit, if any, stays on its branch). If the worktree can't be created,
        // the task must NOT fall through to the runner's own cwd — that silently strips the
        // isolation the caller asked for and puts the child in the shared checkout (the
        // 2026-07-30 incident class). Nack instead: worktree failures are usually environmental
        // (stale branch, git lock, disk), so the standard retry path applies, bounded by the
        // queue's max_attempts.
        let wt = if let Some(st) = store {
            match Worktree::create(&st.key_dir, queue, &task.id, fork_base) {
                Ok(w) => Some(w),
                Err(e) => {
                    let reason = format!("worktree create failed (base {fork_base}): {e}");
                    eprintln!("[{worker}] !! {reason}");
                    eprintln!("[{worker}] !! child NOT run — refusing to execute without the requested isolation");
                    heartbeat.stop();
                    let state = nack(
                        ctl,
                        &task.id,
                        task.fencing_token,
                        &reason,
                        nack_delay_ms,
                        true,
                    )?;
                    eprintln!(
                        "[{worker}] !! nacked {} (attempt {}/{}) → {state}",
                        short(&task.id),
                        task.attempts,
                        task.max_attempts
                    );
                    continue;
                }
            }
        } else {
            None
        };
        // Warm build-cache slot: exclusive while this task runs, reused by later tasks. With
        // every slot under `--max-cache-slots` busy, the task gets an uncached per-task dir
        // (`wt/<name>.cache`, a cold build, deleted with the worktree) rather than blocking or
        // sharing a slot. Failure to get either never fails the task — it just runs without
        // HP_WORKTREE_CACHE_DIR.
        let mut slot = None;
        let mut uncached: Option<PathBuf> = None;
        if let (Some(st), Some(w)) = (store, wt.as_ref()) {
            match acquire_slot_capped(&st.key_dir, st.max_slots) {
                Ok(Some(s)) => {
                    s.enforce_on_acquire(st.policy.slot_max, &|l| {
                        eprintln!("[{worker}] cache: {l}")
                    });
                    slot = Some(s);
                }
                Ok(None) => {
                    let dir = worktree_store::uncached_dir(&w.lock);
                    match std::fs::create_dir_all(&dir) {
                        Ok(()) => {
                            eprintln!(
                                "[{worker}] all {} cache slot(s) busy — uncached build dir {}",
                                st.max_slots,
                                dir.display()
                            );
                            uncached = Some(dir);
                        }
                        Err(e) => eprintln!("[{worker}] warn: cannot create {}: {e}; running without HP_WORKTREE_CACHE_DIR", dir.display()),
                    }
                }
                Err(e) => {
                    eprintln!("[{worker}] warn: no cache slot ({e}); running without HP_WORKTREE_CACHE_DIR");
                }
            }
        }
        let cache_dir = slot
            .as_ref()
            .map(|s| s.path.clone())
            .or_else(|| uncached.clone());
        let outcome = run_child(
            child,
            &task,
            queue,
            wt.as_ref(),
            cache_dir.as_deref(),
            worker,
            out,
        )
        .map_err(|e| e.to_string());
        // Inspect the task's result BEFORE the worktree goes (#86): count its commits against the
        // pinned fork sha and save any uncommitted work as an evidence patch.
        let settled = wt.as_ref().map(Worktree::settle);
        // Measure + enforce the per-slot cap while still holding the slot's flock, then stamp
        // last-used and write the size sidecar before unlocking.
        if let (Some(s), Some(st)) = (slot, store) {
            s.release_enforcing(st.policy.slot_max, &|l| eprintln!("[{worker}] cache: {l}"));
        }
        if let Some(dir) = uncached {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(w) = wt {
            if settled.as_ref().is_some_and(|s| s.patch.is_err()) {
                // Couldn't save the uncommitted work: keep the dir for the next startup sweep
                // (which retries the save) rather than delete the only copy.
                eprintln!(
                    "[{worker}] !! kept worktree {} (evidence save failed)",
                    w.path.display()
                );
                w.release_keep();
            } else {
                w.remove();
            }
        }

        let allow_empty = store.is_some_and(|st| st.allow_empty_result);
        // Stop renewing before the ack/nack, so a finished task is never extended.
        heartbeat.stop();
        match verdict(&outcome, settled.as_ref(), allow_empty) {
            Verdict::Ack { warn } => {
                if let Some(w) = warn {
                    eprintln!("[{worker}] warn: {w}");
                }
                ack(ctl, &task.id, task.fencing_token)?;
                done += 1;
                eprintln!("[{worker}] << acked  {}", short(&task.id));
            }
            Verdict::Nack { requeue, reason } => {
                let state = nack(
                    ctl,
                    &task.id,
                    task.fencing_token,
                    &reason,
                    nack_delay_ms,
                    requeue,
                )?;
                eprintln!(
                    "[{worker}] !! nacked {} (attempt {}/{}) → {state} ({reason})",
                    short(&task.id),
                    task.attempts,
                    task.max_attempts
                );
            }
        }
    }
}

fn claim_one(ctl: &Control, queue: &str, worker: &str) -> Result<Option<Task>, Box<dyn Error>> {
    let resp = ctl.post_retrying(
        &format!("/queues/{queue}/claim"),
        &serde_json::json!({ "worker": worker, "count": 1, "holderPid": std::process::id() }),
    )?;
    if !resp.status().is_success() {
        return Err(format!("claim failed: HTTP {}", resp.status().as_u16()).into());
    }
    let out: ClaimOut = resp.json()?;
    Ok(out.tasks.into_iter().next())
}

/// How a child's output reaches the operator. Default (`stream: false`, `log_dir: None`) inherits
/// the worker's stdio — byte-for-byte the original behaviour. Either option switches to piped
/// stdio so the runner can render and/or persist what the child says.
#[derive(Debug, Default)]
pub struct ChildOutput {
    pub stream: bool,
    pub log_dir: Option<PathBuf>,
}

impl ChildOutput {
    fn piped(&self) -> bool {
        self.stream || self.log_dir.is_some()
    }
    /// Where this task's raw transcript is kept (so it outlives the pane).
    fn log_path(&self, queue: &str, task_id: &str) -> Option<PathBuf> {
        self.log_dir
            .as_ref()
            .map(|d| d.join(format!("{queue}-{}.log", short(task_id))))
    }
}

/// The lease heartbeat of one claimed task (#12): renews the lease from the claim until
/// [`stop`](Self::stop), which the drain loop calls right before the task's ack/nack. So every
/// step in between runs under it: the disk guard, the worktree setup (a `git worktree add` on a
/// big checkout under load can outlast the default 30 s lease by itself), the child, the result
/// check and the worktree teardown. A lease nobody renews in one of those steps lapses, the
/// reaper requeues the task, another runner claims it under a new fence, and this runner's ack is
/// refused after it ran the child anyway. Dropping the guard stops it too, so an early return
/// never leaves a thread renewing a task this runner has let go.
struct Heartbeat {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Heartbeat {
    /// Start renewing `task`'s lease. One extend attempt per beat (never a blocking retry loop:
    /// [`stop`](Self::stop) joins the thread, so it must stay responsive); transient failures
    /// retry in ~1 s and the thread only gives up when the lease is lost (409) or the task is gone
    /// (404). A task with no lease deadline gets an idle guard.
    fn start(ctl: &Arc<Control>, task: &Task) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = task.visibility_deadline.map(|deadline| {
            let plan = HeartbeatPlan::for_lease((deadline - now_ms()).max(2_000));
            let stop = Arc::clone(&stop);
            let ctl = Arc::clone(ctl);
            let id = task.id.clone();
            let fence = task.fencing_token;
            std::thread::spawn(move || {
                // Fenced out / task gone ends the loop; the ack then tells.
                heartbeat_loop(
                    plan,
                    deadline,
                    &now_ms,
                    &|ms| sleep_interruptible(&stop, ms),
                    &mut |extra| ctl.extend_once(&id, fence, extra, plan.call_timeout()),
                );
            })
        });
        Heartbeat { stop, thread }
    }

    /// Stop renewing and wait for the thread to end, before the task's ack/nack.
    fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Run the child command with the task in its environment. Returns Ok(true) on exit 0. The lease
/// is renewed around it, from the claim to the ack/nack (see [`Heartbeat`]).
fn run_child(
    child: &[String],
    task: &Task,
    queue: &str,
    wt: Option<&Worktree>,
    cache: Option<&Path>,
    worker: &str,
    out: &ChildOutput,
) -> Result<bool, Box<dyn Error>> {
    let mut cmd = Command::new(&child[0]);
    cmd.args(&child[1..])
        .env("HP_TASK_ID", &task.id)
        .env("HP_TASK_PAYLOAD", &task.payload)
        .env("HP_TASK_TITLE", &task.title)
        .env("HP_FENCING_TOKEN", task.fencing_token.to_string())
        .env("HP_QUEUE", queue);
    if let Some(w) = wt {
        cmd.current_dir(&w.path).env("HP_WORKTREE", &w.path);
        #[cfg(unix)]
        {
            // Make ONLY this task's owner-lock fd survive exec (every fd Rust opens is
            // CLOEXEC), so the flock stays held while ANY process of the task tree lives: a
            // runner that dies with a live child must not get its still-running tree swept
            // as an orphan. Slot locks stay CLOEXEC. `fcntl` is async-signal-safe, as
            // required between fork and exec.
            use std::os::unix::process::CommandExt;
            let fd = w.lock.raw_fd();
            // SAFETY: only calls the async-signal-safe fcntl(2) on an fd valid in the child.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }
    if let Some(dir) = cache {
        cmd.env("HP_WORKTREE_CACHE_DIR", dir);
    }
    let result = if out.piped() {
        run_child_piped(cmd, task, queue, worker, out)
    } else {
        cmd.status()
            .map(|s| s.success())
            .map_err(|e| format!("failed to spawn '{}': {e}", child[0]))
    };
    Ok(result?)
}

/// Piped variant of the child run: stdout+stderr are captured line-by-line so each line can be
/// (a) appended raw to this task's log — the transcript that survives the pane closing — and
/// (b) rendered into the pane. With `--stream`, Claude `--output-format stream-json` lines become
/// readable progress; anything else passes through unchanged, so a plain shell task still looks
/// the same. Every line is prefixed with the worker + task so `--count N` interleaving is legible.
fn run_child_piped(
    mut cmd: Command,
    task: &Task,
    queue: &str,
    worker: &str,
    out: &ChildOutput,
) -> Result<bool, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let log = out.log_path(queue, &task.id).and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| eprintln!("[{worker}] cannot open log {}: {e}", p.display()))
            .ok()
            .map(|f| (p, Arc::new(std::sync::Mutex::new(f))))
    });
    if let Some((p, _)) = &log {
        eprintln!("[{worker}] log: {}", p.display());
    }

    let mut c = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn child: {e}"))?;

    let tag = format!("[{worker}/{}]", short(&task.id));
    let stream = out.stream;
    let mut pumps = Vec::new();
    for (reader, is_stderr) in [
        (
            c.stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            false,
        ),
        (
            c.stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
            true,
        ),
    ] {
        let Some(reader) = reader else { continue };
        let tag = tag.clone();
        let log = log.as_ref().map(|(_, f)| Arc::clone(f));
        pumps.push(std::thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                if let Some((_, f)) = log.as_ref().map(|f| ((), f)) {
                    if let Ok(mut f) = f.lock() {
                        let _ = writeln!(f, "{line}");
                    }
                }
                // stderr is already human text; only stdout carries the JSON stream.
                match if stream && !is_stderr {
                    render_stream_line(&line)
                } else {
                    Some(line)
                } {
                    Some(text) if !text.is_empty() => eprintln!("{tag} {text}"),
                    _ => {}
                }
            }
        }));
    }
    let status = c.wait().map_err(|e| format!("child wait failed: {e}"))?;
    for p in pumps {
        let _ = p.join();
    }
    Ok(status.success())
}

/// Render one line of Claude's `--output-format stream-json` into a short human line, or `None`
/// to drop it. A line that isn't such an event (plain program output) is returned unchanged, so
/// this is safe to run over any child's stdout.
fn render_stream_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Some(line.to_string());
    }
    let v: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Some(line.to_string()),
    };
    match v.get("type").and_then(serde_json::Value::as_str) {
        Some("system") => {
            let model = v.get("model").and_then(serde_json::Value::as_str)?;
            Some(format!("▶ started ({model})"))
        }
        Some("assistant") => {
            let content = v.get("message")?.get("content")?.as_array()?;
            let mut parts: Vec<String> = Vec::new();
            for block in content {
                match block.get("type").and_then(serde_json::Value::as_str) {
                    Some("text") => {
                        let t = block.get("text").and_then(serde_json::Value::as_str)?;
                        let t = t.trim();
                        if !t.is_empty() {
                            parts.push(one_line(t, 300));
                        }
                    }
                    Some("tool_use") => {
                        let name = block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool");
                        parts.push(format!("⚙ {name}"));
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            }
        }
        Some("result") => {
            let ok = v
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                .map(|e| !e)
                .unwrap_or(true);
            let text = v
                .get("result")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            Some(format!(
                "{} {}",
                if ok { "✓ done:" } else { "✗ failed:" },
                one_line(text, 300)
            ))
        }
        // user turns are tool results — noise in a progress view.
        _ => None,
    }
}

/// Collapse whitespace and clip to `max` chars, so one rendered event stays one readable line.
fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let clipped: String = flat.chars().take(max).collect();
    format!("{clipped}…")
}

/// Sleep up to `ms`, waking early and returning `true` if `stop` gets set; `false` on timeout.
/// How the lease heartbeat runs (#12, T1866). The claim's lease is the server default (30 s) unless the task set its own;
/// under host load a renewal at half of it, through a client whose timeout (30 s) outlasted the lease, let one slow
/// request lapse the lease of a task that was still running. Now:
/// - the first renewal comes at a third of the lease, and every renewal at most every `interval_ms`;
/// - each extend call gives up after `call_timeout_ms` (a few seconds), so a stalled request leaves room for retries
///   (every [`RETRY_MS`]) before the deadline;
/// - each renewal asks for `target_ms` ahead: at least [`HEARTBEAT_CUSHION_MS`], so a running task keeps minutes of
///   slack once one renewal lands. A dead runner's claim is still freed at once by the worker-exit requeue, else by
///   the sweep once that cushion passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeartbeatPlan {
    target_ms: i64,
    interval_ms: u64,
    call_timeout_ms: u64,
}

/// The least lease a heartbeat keeps ahead of now while its task runs.
const HEARTBEAT_CUSHION_MS: i64 = 120_000;
/// The longest one extend call may take before the heartbeat retries it.
const EXTEND_CALL_TIMEOUT_MS: u64 = 5_000;

impl HeartbeatPlan {
    fn for_lease(lease_ms: i64) -> Self {
        let lease_ms = lease_ms.max(2_000);
        let interval_ms = (lease_ms / 3).max(1_000) as u64;
        HeartbeatPlan {
            target_ms: lease_ms.max(HEARTBEAT_CUSHION_MS),
            interval_ms,
            call_timeout_ms: EXTEND_CALL_TIMEOUT_MS.min((interval_ms / 2).max(500)),
        }
    }

    fn call_timeout(&self) -> Duration {
        Duration::from_millis(self.call_timeout_ms)
    }
}

/// The heartbeat's loop over injected time (`now`; `sleep` returns true once told to stop) and one extend attempt per
/// beat: keeps the lease about `plan.target_ms` ahead, retries a transient failure in [`RETRY_MS`], and ends when
/// stopped or the lease is lost (409/404). Returns the last deadline it knows of.
fn heartbeat_loop(
    plan: HeartbeatPlan,
    deadline: i64,
    now: &dyn Fn() -> i64,
    sleep: &dyn Fn(u64) -> bool,
    extend: &mut dyn FnMut(i64) -> ExtendResult,
) -> i64 {
    let mut known = deadline;
    let mut wait = plan.interval_ms;
    while !sleep(wait) {
        wait = plan.interval_ms;
        let extra = extend_extra_ms(known, now(), plan.target_ms);
        if extra <= 0 {
            continue;
        }
        match extend(extra) {
            ExtendResult::Renewed(d) => known = d.unwrap_or(known + extra),
            ExtendResult::Transient => wait = RETRY_MS,
            ExtendResult::Lost => return known,
            ExtendResult::Other => {}
        }
    }
    known
}

fn sleep_interruptible(stop: &AtomicBool, ms: u64) -> bool {
    let step = 200u64;
    let mut waited = 0u64;
    while waited < ms {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let nap = step.min(ms - waited);
        std::thread::sleep(Duration::from_millis(nap));
        waited += nap;
    }
    stop.load(Ordering::Relaxed)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Ack a finished task. Idempotent server-side for the same fence, so retrying an ack whose
/// response was lost across a relaunch is safe.
fn ack(ctl: &Control, id: &str, fence: u64) -> Result<(), Box<dyn Error>> {
    let resp = ctl.post_retrying(
        &format!("/tasks/{id}/ack"),
        &serde_json::json!({ "fencingToken": fence, "result": "ok" }),
    )?;
    if !resp.status().is_success() {
        return Err(format!("ack failed: HTTP {}", resp.status().as_u16()).into());
    }
    Ok(())
}

/// Nack a failed task. Returns the resulting queue state: `queued` (will retry) | `failed` |
/// `dead` (retries exhausted). `delay_ms` overrides the backoff when set (#13); `requeue: false`
/// fails the task outright (no retry), e.g. an empty result that a retry wouldn't fix (#86).
fn nack(
    ctl: &Control,
    id: &str,
    fence: u64,
    error: &str,
    delay_ms: Option<i64>,
    requeue: bool,
) -> Result<String, Box<dyn Error>> {
    let mut body = serde_json::json!({ "fencingToken": fence, "error": error, "requeue": requeue });
    if let Some(d) = delay_ms {
        body["delayMs"] = serde_json::json!(d);
    }
    let resp = ctl.post_retrying(&format!("/tasks/{id}/nack"), &body)?;
    if !resp.status().is_success() {
        return Err(format!("nack failed: HTTP {}", resp.status().as_u16()).into());
    }
    let out: serde_json::Value = resp.json().unwrap_or(serde_json::Value::Null);
    Ok(out
        .get("state")
        .and_then(|s| s.as_str())
        .unwrap_or("?")
        .to_string())
}

/// Delay between retries of a transient control-API failure.
const RETRY_MS: u64 = 1_000;
/// Default reconnect window; `HP_WORKER_RECONNECT_SECS` overrides it (read once).
const DEFAULT_RECONNECT_SECS: u64 = 300;

/// How a control-API outcome is handled. `None` status = transport error (refused/reset/timeout).
#[derive(Debug, PartialEq, Eq)]
enum Class {
    Success,
    /// Server restarting / token rotated: refresh `control.json` and retry.
    Transient,
    /// 409 (fenced out) or 404 (task gone): the lease is lost.
    Lost,
    /// Anything else: surface as today.
    Error,
}

fn classify(status: Option<u16>) -> Class {
    match status {
        None | Some(401) => Class::Transient,
        Some(409) | Some(404) => Class::Lost,
        Some(s) if (200..300).contains(&s) => Class::Success,
        Some(_) => Class::Error,
    }
}

/// Extra ms to request so the lease deadline lands at `now + lease`, given the deadline the
/// server last reported. ≤ 0 means the lease is already that fresh: skip the call. (The server's
/// `extend` ADDS to the current deadline, so asking for a full lease each beat creeps ahead.)
fn extend_extra_ms(known_deadline: i64, now: i64, lease_ms: i64) -> i64 {
    (now + lease_ms) - known_deadline
}

enum Attempt {
    Resp(reqwest::blocking::Response),
    Transient(String),
}

enum ExtendResult {
    /// Renewed; the server's new deadline if it reported one.
    Renewed(Option<i64>),
    Transient,
    Lost,
    Other,
}

/// Control-API connection that survives a server relaunch: the (base, token) pair is re-read from
/// the runner's control file (resolved once, at startup) whenever a call fails transiently.
struct Control {
    client: reqwest::blocking::Client,
    /// The control file resolved at startup; rediscovery only ever re-reads this path.
    control_file: PathBuf,
    disco: Mutex<(String, String)>,
    window: Duration,
}

impl Control {
    fn new(
        client: reqwest::blocking::Client,
        control_file: PathBuf,
        base: String,
        token: String,
    ) -> Self {
        let secs = std::env::var("HP_WORKER_RECONNECT_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_RECONNECT_SECS);
        Self {
            client,
            control_file,
            disco: Mutex::new((base, token)),
            window: Duration::from_secs(secs),
        }
    }

    fn snapshot(&self) -> (String, String) {
        self.disco.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Re-read the startup control file (never re-resolved from env/defaults); a missing or
    /// mid-rewrite file keeps the old pair (the next try re-reads).
    fn refresh(&self) {
        if let Ok(d) = load_discovery_from(&self.control_file) {
            *self.disco.lock().unwrap_or_else(|e| e.into_inner()) = (control_base(&d), d.token);
        }
    }

    /// One POST. Transport errors and 401 refresh the discovery and report `Transient`.
    fn post_once(&self, path: &str, body: &serde_json::Value) -> Attempt {
        self.post_once_within(path, body, None)
    }

    /// One POST that gives up after `timeout` when given (else the client's own), as a transport error.
    fn post_once_within(
        &self,
        path: &str,
        body: &serde_json::Value,
        timeout: Option<Duration>,
    ) -> Attempt {
        let (base, token) = self.snapshot();
        let mut req = self
            .client
            .post(format!("{base}{path}"))
            .header("Authorization", format!("Bearer {token}"))
            .json(body);
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let sent = req.send();
        match sent {
            Err(e) => {
                self.refresh();
                Attempt::Transient(e.to_string())
            }
            Ok(r) if classify(Some(r.status().as_u16())) == Class::Transient => {
                self.refresh();
                Attempt::Transient(format!("HTTP {}", r.status().as_u16()))
            }
            Ok(r) => Attempt::Resp(r),
        }
    }

    /// POST, retrying transient failures every ~1s until the reconnect window has elapsed since
    /// the first failure. Non-transient statuses are returned for the caller to judge.
    fn post_retrying(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::blocking::Response, Box<dyn Error>> {
        let mut first_failure: Option<Instant> = None;
        loop {
            match self.post_once(path, body) {
                Attempt::Resp(r) => {
                    if first_failure.is_some() {
                        eprintln!("[worker] reconnected to {}", self.snapshot().0);
                    }
                    return Ok(r);
                }
                Attempt::Transient(why) => {
                    let since = *first_failure.get_or_insert_with(|| {
                        eprintln!(
                            "[worker] control API unreachable, waiting for the app to come back…"
                        );
                        Instant::now()
                    });
                    if since.elapsed() >= self.window {
                        return Err(format!(
                            "control API unreachable for {}s ({why}); giving up",
                            self.window.as_secs()
                        )
                        .into());
                    }
                    std::thread::sleep(Duration::from_millis(RETRY_MS));
                }
            }
        }
    }

    /// POST /tasks/{id}/extend — a single attempt (heartbeat, #12), given up after `timeout` (T1866).
    fn extend_once(&self, id: &str, fence: u64, extra_ms: i64, timeout: Duration) -> ExtendResult {
        let body = serde_json::json!({ "fencingToken": fence, "extraMs": extra_ms });
        match self.post_once_within(&format!("/tasks/{id}/extend"), &body, Some(timeout)) {
            Attempt::Transient(_) => ExtendResult::Transient,
            Attempt::Resp(r) => match classify(Some(r.status().as_u16())) {
                Class::Success => {
                    let v: serde_json::Value = r.json().unwrap_or(serde_json::Value::Null);
                    ExtendResult::Renewed(v.get("visibilityDeadline").and_then(|d| d.as_i64()))
                }
                Class::Lost => ExtendResult::Lost,
                _ => ExtendResult::Other,
            },
        }
    }
}

/// Early, loud check that the `--worktree` fork point resolves to a commit in the runner's cwd,
/// before any task is claimed. Each task still resolves the ref at claim time (see
/// `Worktree::create_in`), so a branch that advances mid-run — a dependent wave's integration
/// branch — is picked up per task.
fn validate_base(base: &str) -> Result<(), Box<dyn Error>> {
    let ok = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{base}^{{commit}}"))
        .output()
        .is_ok_and(|o| o.status.success());
    if ok {
        return Ok(());
    }
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "the worker's cwd".to_string());
    Err(format!("--base {base}: does not resolve to a commit in {cwd} — pass a branch, tag, or sha that exists there").into())
}

/// What a finished `--worktree` task left behind, read before its worktree is removed (#86).
#[derive(Debug)]
struct Settled {
    branch: String,
    /// The exact sha the worktree was forked from (never the moving `--base` ref).
    fork_sha: String,
    /// `git rev-list --count <fork_sha>..<branch>`.
    commits: Result<u64, String>,
    /// Uncommitted work saved as a patch: `Ok(None)` = clean tree, `Err` = save failed.
    patch: Result<Option<PathBuf>, String>,
}

/// The ack/nack decision for one finished task.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Ack { warn: Option<String> },
    Nack { requeue: bool, reason: String },
}

/// Decide ack vs nack from the child's exit and (with `--worktree`) what it left behind. Pure,
/// so every branch is unit-testable without a control server.
///
/// - exit 0, ≥1 commit beyond the fork sha → ack (warn if uncommitted work was also left).
/// - exit 0, 0 commits → fail outright (`requeue: false`): re-running a task that reported
///   success but committed nothing just repeats it. `allow_empty` keeps the old ack.
/// - exit 0, commit count unknown → retryable nack: never ack what we couldn't verify.
/// - non-zero / runner error → the usual retryable nack.
///
/// Every nack reason names the saved evidence patch, if any.
fn verdict(
    outcome: &Result<bool, String>,
    settled: Option<&Settled>,
    allow_empty: bool,
) -> Verdict {
    let evidence = match settled.map(|s| &s.patch) {
        Some(Ok(Some(p))) => format!("; uncommitted changes saved to {}", p.display()),
        Some(Ok(None)) => String::new(),
        Some(Err(e)) => format!("; saving uncommitted changes failed ({e}), worktree kept"),
        None => String::new(),
    };
    match outcome {
        Ok(true) => {
            let Some(s) = settled else {
                return Verdict::Ack { warn: None };
            };
            let sha12 = &s.fork_sha[..12.min(s.fork_sha.len())];
            match &s.commits {
                Ok(0) if !allow_empty => Verdict::Nack {
                    requeue: false,
                    reason: format!(
                        "no commit on {} beyond base {sha12} (child exited 0){}",
                        s.branch,
                        if evidence.is_empty() {
                            "; worktree was clean, nothing saved".to_string()
                        } else {
                            evidence
                        }
                    ),
                },
                Ok(_) => Verdict::Ack {
                    warn: (!evidence.is_empty())
                        .then(|| format!("task left uncommitted work{evidence}")),
                },
                Err(e) => Verdict::Nack {
                    requeue: true,
                    reason: format!("cannot verify commits on {}: {e}{evidence}", s.branch),
                },
            }
        }
        Ok(false) => Verdict::Nack {
            requeue: true,
            reason: format!("child exited non-zero{evidence}"),
        },
        Err(e) => Verdict::Nack {
            requeue: true,
            reason: format!("{e}{evidence}"),
        },
    }
}

/// `HYPERPANES_WORKER_ALLOW_EMPTY_RESULT`: any of `1`/`true`/`yes`/`on` (case-insensitive).
const ALLOW_EMPTY_ENV: &str = "HYPERPANES_WORKER_ALLOW_EMPTY_RESULT";

fn env_truthy(v: Option<&str>) -> bool {
    v.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Everything the runner needs about where worktrees live, resolved once at startup.
#[derive(Clone, Debug)]
struct WtStore {
    /// The resolved worktree root (the disk guard measures free space here).
    root: PathBuf,
    /// `<root>/<repo-key>`: wt/ and cache/ live under it.
    key_dir: PathBuf,
    min_free: u64,
    /// Cache-slot cap; 0 = unlimited.
    max_slots: usize,
    /// Per-slot size cap, root-wide budget and soft free floor (each 0 = off).
    policy: worktree_store::CachePolicy,
    /// Ack an exit-0 task with no commit (`--allow-empty-result` / its env); off by default.
    allow_empty_result: bool,
}

impl WtStore {
    /// Resolve root + repo key + min-free, record the repo, sweep this repo's orphans, and
    /// announce the layout. Any failure is a startup error (before a task is claimed).
    fn init(args: &WorkerArgs) -> Result<Self, Box<dyn Error>> {
        let cwd =
            std::env::current_dir().map_err(|e| format!("worktree: cannot resolve cwd: {e}"))?;
        let min_free = match (args.min_free, std::env::var(worktree_store::MIN_FREE_ENV)) {
            (Some(v), _) => v,
            (None, Ok(v)) if !v.trim().is_empty() => {
                parse_size(&v).map_err(|e| format!("{}: {e}", worktree_store::MIN_FREE_ENV))?
            }
            _ => worktree_store::DEFAULT_MIN_FREE,
        };
        // Default: no cap. Idle slots are evicted under disk pressure (see the disk guard), and
        // at peak the busy slots hold what per-worktree target/ dirs would have held anyway.
        let max_slots = match (
            args.max_cache_slots,
            std::env::var(worktree_store::MAX_SLOTS_ENV),
        ) {
            (Some(v), _) => v,
            (None, Ok(v)) if !v.trim().is_empty() => parse_max_slots(&v)
                .map_err(|e| format!("{}: {e}", worktree_store::MAX_SLOTS_ENV))?,
            _ => 0,
        };
        let out = Command::new("git")
            .current_dir(&cwd)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .output()
            .map_err(|e| format!("worktree: git rev-parse failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "worktree: not inside a git repo ({}): {}",
                cwd.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }
        let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let root = worktree_store::root_from_env(args.worktree_root.as_deref(), &cwd);
        // The soft floor's default is sized to the root's filesystem (see `default_soft_free`).
        let policy = worktree_store::CachePolicy::resolve(
            args.slot_max_size,
            args.cache_max_size,
            args.soft_free,
            &root,
        )?;
        let key_dir = root.join(worktree_store::repo_key(&common));
        worktree_store::write_repo_file(&key_dir, &common)
            .map_err(|e| format!("worktree: cannot create {}: {e}", key_dir.display()))?;
        let rep = worktree_store::sweep(&cwd, &key_dir);
        sweep_shared_targets(false, &|l| eprintln!("worker: {l}"));
        eprintln!(
            "worker: worktrees under {} (cache slots in {}{}), min free {}",
            key_dir.display(),
            key_dir.join("cache").display(),
            if max_slots == 0 {
                String::new()
            } else {
                format!(", max {max_slots}")
            },
            fmt_bytes(min_free)
        );
        for o in &rep.swept {
            eprintln!(
                "worker: swept orphan worktree {} (branch {}, {} uncommitted path(s){})",
                o.path.display(),
                if o.branch.is_empty() { "?" } else { &o.branch },
                o.dirty_lines,
                match &o.patch {
                    Some(p) => format!(" saved to {}", p.display()),
                    None if o.dirty_lines > 0 => " discarded".to_string(),
                    None => String::new(),
                }
            );
        }
        for p in &rep.gc_evidence {
            eprintln!("worker: deleted expired evidence patch {}", p.display());
        }
        let allow_empty_result =
            args.allow_empty_result || env_truthy(std::env::var(ALLOW_EMPTY_ENV).ok().as_deref());
        if allow_empty_result {
            eprintln!("worker: --allow-empty-result: an exit-0 task with no commit is acked");
        }
        for p in &rep.gc_slots {
            eprintln!("worker: reclaimed unused cache slot {}", p.display());
        }
        eprintln!(
            "worker: cache limits: slot cap {}, root budget {}, soft free floor {}",
            size_or_off(policy.slot_max),
            size_or_off(policy.cache_max),
            size_or_off(policy.soft_free)
        );
        enforce_cache_limits(&root, policy, "worker");
        Ok(Self {
            root,
            key_dir,
            min_free,
            max_slots,
            policy,
            allow_empty_result,
        })
    }
}

/// Root-wide budget + proactive soft floor, run at startup and between claims. Logs one line per
/// action.
fn enforce_cache_limits(root: &Path, policy: worktree_store::CachePolicy, who: &str) {
    worktree_store::enforce_root(
        root,
        policy,
        &|| worktree_store::available_bytes(root).ok(),
        &|l| eprintln!("[{who}] cache: {l}"),
    );
}

/// A throwaway git worktree for one task (#14). Created off an explicit base committish on a
/// fresh branch under `<key_dir>/wt/`; the working dir is removed when the task finishes (a
/// commit, if any, stays on the branch). Created from the worker's cwd, so `--worktree`
/// requires running inside a git repo. Owns the task's flock owner lock for its lifetime.
struct Worktree {
    path: PathBuf,
    /// The repo the worktree was created from — `remove()` must run git there, not in whatever
    /// the process cwd is by then.
    repo: PathBuf,
    /// `<root>/<repo-key>`: evidence patches go under it.
    key_dir: PathBuf,
    /// The task branch, `worker/<queue>/<id8>`.
    branch: String,
    /// The exact commit the worktree was forked from, resolved at creation (#86): the result
    /// check counts commits against THIS, not the `--base` ref, which may advance mid-task.
    fork_sha: String,
    /// Owner lock; dropped (lock file removed) by `remove()`.
    lock: TaskLock,
}

impl Worktree {
    fn create(
        key_dir: &Path,
        queue: &str,
        task_id: &str,
        base: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let repo =
            std::env::current_dir().map_err(|e| format!("worktree: cannot resolve cwd: {e}"))?;
        Self::create_in(&repo, key_dir, queue, task_id, base)
    }

    /// Explicit-repo body so tests can prove the fork point without touching the process cwd.
    /// `base` is resolved by git HERE, at task start — not pinned at runner start — so a ref
    /// that advances between tasks forks from its current tip.
    fn create_in(
        repo: &Path,
        key_dir: &Path,
        queue: &str,
        task_id: &str,
        base: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let id8 = &task_id[..8.min(task_id.len())];
        let safe = queue.replace(['/', ' '], "-");
        let branch = format!("worker/{safe}/{id8}");
        // Owner lock first (it also picks a unique name), THEN the worktree dir: a crash at any
        // point leaves either nothing or a dir whose lock is free, which the next sweep reclaims.
        let lock = TaskLock::create(
            key_dir,
            &format!("{safe}-{id8}-{}", std::process::id()),
            queue,
            task_id,
            &branch,
        )
        .map_err(|e| format!("worktree lock under {}: {e}", key_dir.display()))?;
        let path = lock.worktree_path().to_path_buf();
        // The branch name is deterministic (per task id), so a stale `worker/<q>/<id8>` left by a
        // prior run makes `git worktree add -b` fail. Prune dead worktree admin entries first, then
        // decide by whether the stale branch carries uncollected commits: if it's an ancestor of
        // the base (nothing beyond it) reset it with `-B`; if it's AHEAD of the base (uncollected
        // impl work per the commit-first protocol, or checked out in a live worktree) refuse and
        // surface it rather than clobber committed work.
        let _ = Command::new("git")
            .current_dir(repo)
            .args(["worktree", "prune"])
            .output();
        let branch_exists = Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .output()
            .is_ok_and(|o| o.status.success());
        let add_flag = if branch_exists {
            let safe_to_reset = Command::new("git")
                .current_dir(repo)
                .args(["merge-base", "--is-ancestor", &branch, base])
                .output()
                .is_ok_and(|o| o.status.success());
            if !safe_to_reset {
                return Err(format!(
                    "git worktree add: branch {branch} already exists with commits not in {base} \
                     (uncollected work from a prior run?) — collect or delete it before retrying"
                )
                .into());
            }
            "-B" // stale but empty relative to the base → safe to re-point onto it
        } else {
            "-b"
        };
        let out = Command::new("git")
            .current_dir(repo)
            .args(["worktree", "add", add_flag, &branch])
            .arg(&path)
            .arg(base)
            .output()
            .map_err(|e| format!("git worktree add: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git worktree add failed for {branch} at {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )
            .into());
        }
        // Ignore agent-scratch dirs in THIS worktree so a child `git add -A` can't sweep e.g.
        // Serena's auto-created `.serena/` into the commit (the contamination we hit 2026-06-24).
        if let Ok(o) = Command::new("git")
            .current_dir(&path)
            .args(["rev-parse", "--git-path", "info/exclude"])
            .output()
        {
            if o.status.success() {
                let rel = String::from_utf8_lossy(&o.stdout).trim().to_string();
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path.join(rel))
                {
                    let _ = writeln!(f, ".serena/");
                }
            }
        }
        let fork_sha = Command::new("git")
            .current_dir(&path)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .ok_or_else(|| format!("worktree {}: cannot resolve its HEAD", path.display()))?;
        eprintln!(
            "  [worktree] {} @ {branch} (base {base} = {})",
            path.display(),
            &fork_sha[..12.min(fork_sha.len())]
        );
        Ok(Self {
            path,
            repo: repo.to_path_buf(),
            key_dir: key_dir.to_path_buf(),
            branch,
            fork_sha,
            lock,
        })
    }

    /// Read the task's result before removal (#86): commits beyond the fork sha, and any
    /// uncommitted work saved to `<key_dir>/evidence/<name>.patch`.
    fn settle(&self) -> Settled {
        // Count FIRST: the save below stages into this worktree's index (it never commits).
        let commits = worktree_store::commits_beyond(&self.path, &self.fork_sha, &self.branch);
        let patch = worktree_store::save_uncommitted(
            &self.path,
            &worktree_store::evidence_path(&self.key_dir, self.lock.name()),
        );
        Settled {
            branch: self.branch.clone(),
            fork_sha: self.fork_sha.clone(),
            commits,
            patch,
        }
    }

    /// Release the owner lock but leave the worktree dir: the next startup sweep sees a free
    /// lock, retries saving its uncommitted work, then removes it.
    fn release_keep(self) {
        drop(self.lock);
    }

    /// `git worktree remove --force`, then anything git left behind, then release the owner lock.
    fn remove(self) {
        let _ = Command::new("git")
            .current_dir(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        drop(self.lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// The worker dials loopback, which current servers always serve (#131). The exception is
    /// an OLDER server whose control.json names a specific legacy `bindAddress`: that was a
    /// single-socket bind, so loopback is NOT listening there, and hardcoding 127.0.0.1 made
    /// every claim fail with ConnectionRefused (indistinguishable from an empty queue).
    fn base_from_control_json(json: &str) -> String {
        let d: Discovery = serde_json::from_str(json).expect("control.json parses");
        // Calls the PRODUCTION helper `run()` uses, so reverting that line turns these red.
        control_base(&d)
    }

    #[test]
    fn dials_loopback_for_a_current_server_with_remote_endpoints() {
        assert_eq!(
            base_from_control_json(
                r#"{"port":41419,"token":"t","remoteEndpoints":[{"spec":"wg0","address":"100.64.0.1","bound":true,"error":null}]}"#
            ),
            "http://127.0.0.1:41419"
        );
    }

    #[test]
    fn dials_a_specific_bind_address_not_loopback() {
        assert_eq!(
            base_from_control_json(r#"{"port":41419,"token":"t","bindAddress":"100.64.0.1"}"#),
            "http://100.64.0.1:41419"
        );
    }

    #[test]
    fn brackets_a_specific_ipv6_bind_address() {
        assert_eq!(
            base_from_control_json(r#"{"port":41419,"token":"t","bindAddress":"fd7a::1"}"#),
            "http://[fd7a::1]:41419"
        );
    }

    #[test]
    fn falls_back_to_loopback_when_bind_address_is_absent_or_unspecified() {
        // Legacy control.json (no bindAddress at all) must keep working.
        assert_eq!(
            base_from_control_json(r#"{"port":41419,"token":"t"}"#),
            "http://127.0.0.1:41419"
        );
        // An unspecified bind DOES listen on loopback, so prefer it.
        assert_eq!(
            base_from_control_json(r#"{"port":41419,"token":"t","bindAddress":"0.0.0.0"}"#),
            "http://127.0.0.1:41419"
        );
        assert_eq!(
            base_from_control_json(r#"{"port":41419,"token":"t","bindAddress":"::"}"#),
            "http://127.0.0.1:41419"
        );
    }

    #[test]
    fn rediscovery_rereads_the_startup_control_file_only() {
        let dir = std::env::temp_dir().join(format!("hp-worker-ctlpath-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("control.json");
        std::fs::write(&file, r#"{"port":1111,"token":"first"}"#).unwrap();
        let ctl = Control::new(
            reqwest::blocking::Client::new(),
            file.clone(),
            "http://127.0.0.1:1".into(),
            "stale".into(),
        );
        ctl.refresh();
        let (base, token) = ctl.snapshot();
        assert!(base.ends_with(":1111"), "{base}");
        assert_eq!(token, "first");
        // The app relaunches and rewrites THAT file: the runner follows it.
        std::fs::write(&file, r#"{"port":2222,"token":"second"}"#).unwrap();
        ctl.refresh();
        let (base, token) = ctl.snapshot();
        assert!(base.ends_with(":2222"), "{base}");
        assert_eq!(token, "second");
        // A missing / half-written file keeps the last good pair rather than resolving
        // some other control file.
        std::fs::write(&file, "{").unwrap();
        ctl.refresh();
        assert_eq!(ctl.snapshot().1, "second");
        std::fs::remove_file(&file).unwrap();
        ctl.refresh();
        assert_eq!(ctl.snapshot().1, "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_control_outcomes() {
        assert_eq!(classify(None), Class::Transient);
        assert_eq!(classify(Some(401)), Class::Transient);
        assert_eq!(classify(Some(409)), Class::Lost);
        assert_eq!(classify(Some(404)), Class::Lost);
        assert_eq!(classify(Some(200)), Class::Success);
        assert_eq!(classify(Some(500)), Class::Error);
        assert_eq!(classify(Some(400)), Class::Error);
    }

    #[test]
    fn heartbeat_plan_renews_early_with_short_calls_and_a_cushion() {
        // T1866: the server default 30 s lease.
        let p = HeartbeatPlan::for_lease(30_000);
        assert_eq!(p.interval_ms, 10_000, "a third of the lease, not half");
        assert_eq!(p.call_timeout_ms, 5_000, "one call never eats the lease");
        assert_eq!(p.target_ms, HEARTBEAT_CUSHION_MS);
        // A task that set a longer lease keeps it.
        assert_eq!(HeartbeatPlan::for_lease(900_000).target_ms, 900_000);
        // A short test lease still renews and times out within its interval.
        let short = HeartbeatPlan::for_lease(2_000);
        assert!(short.call_timeout_ms <= short.interval_ms);
    }

    /// Runs the heartbeat in virtual time against a server that stalls from `stall_from` to `stall_to` (each extend
    /// then takes the call timeout and fails), and reports each deadline the server held when the task ended at `end`,
    /// or the first moment the lease lapsed.
    fn simulate(lease: i64, stall_from: i64, stall_to: i64, end: i64) -> Result<i64, i64> {
        use std::cell::Cell;
        let plan = HeartbeatPlan::for_lease(lease);
        let clock = Cell::new(0i64);
        let server_deadline = Cell::new(lease);
        let lapsed = Cell::new(None::<i64>);
        let check = |t: i64| {
            if lapsed.get().is_none() && t > server_deadline.get() {
                lapsed.set(Some(server_deadline.get()));
            }
        };
        let sleep = |ms: u64| {
            let t = clock.get() + ms as i64;
            check(t.min(end));
            clock.set(t);
            t >= end
        };
        let mut extend = |extra: i64| {
            let t = clock.get();
            if t >= stall_from && t < stall_to {
                let t2 = t + plan.call_timeout_ms as i64;
                check(t2);
                clock.set(t2);
                return ExtendResult::Transient;
            }
            if t > server_deadline.get() {
                return ExtendResult::Lost; // the sweep already took it
            }
            server_deadline.set(server_deadline.get() + extra);
            ExtendResult::Renewed(Some(server_deadline.get()))
        };
        heartbeat_loop(plan, lease, &|| clock.get(), &sleep, &mut extend);
        match lapsed.get() {
            Some(at) => Err(at),
            None => Ok(server_deadline.get()),
        }
    }

    #[test]
    fn heartbeat_survives_a_control_api_stall_under_load() {
        // T1866: the control API answers nothing for 18 s right when the first renewal is due (10 s): the retries
        // every RETRY_MS after each 5 s call still land before the 30 s deadline, and the cushion then holds.
        assert!(simulate(30_000, 9_000, 27_000, 600_000).is_ok());
        // Once one renewal landed, a much longer stall (90 s) is covered by the 2 min cushion.
        assert!(simulate(30_000, 20_000, 110_000, 600_000).is_ok());
        // The old plan (renew at half, one call blocking up to the client's 30 s) lapsed on the first stall; the new
        // plan only lapses when the API is gone past the whole lease.
        assert!(simulate(30_000, 0, 40_000, 600_000).is_err());
    }

    #[test]
    fn extend_extra_targets_now_plus_lease_without_creeping() {
        assert_eq!(extend_extra_ms(10_000, 8_000, 4_000), 2_000);
        // Fresh enough already: skip.
        assert!(extend_extra_ms(20_000, 8_000, 4_000) <= 0);
        // Simulate beats every L/2 against a server that adds extra to the deadline.
        let lease = 4_000;
        let mut now = 0;
        let mut deadline = lease;
        for _ in 0..20 {
            now += lease / 2;
            let extra = extend_extra_ms(deadline, now, lease);
            if extra > 0 {
                deadline += extra;
            }
            assert!(
                deadline >= now + lease / 2 && deadline <= now + lease,
                "{now} {deadline}"
            );
        }
    }

    #[test]
    fn detects_worker_mode() {
        assert!(wants_worker(&argv(&[
            "hyperpanes",
            "worker",
            "--queue",
            "q"
        ])));
        assert!(!wants_worker(&argv(&["hyperpanes"])));
        assert!(!wants_worker(&argv(&[
            "hyperpanes",
            "--session-daemon",
            "x"
        ])));
    }

    #[test]
    fn parses_queue_worker_and_child() {
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "hp-issues",
            "--worker",
            "w1",
            "--",
            "claude",
            "-p",
            "hi",
        ]))
        .unwrap();
        assert_eq!(a.queue, "hp-issues");
        assert_eq!(a.worker, "w1");
        assert_eq!(a.child, vec!["claude", "-p", "hi"]);
    }

    #[test]
    fn parses_eq_forms_and_defaults_worker() {
        let a = parse_args(&argv(&["hp", "worker", "--queue=q", "--", "true"])).unwrap();
        assert_eq!(a.queue, "q");
        assert!(a.worker.starts_with("worker-"));
        assert_eq!(a.child, vec!["true"]);
    }

    #[test]
    fn missing_queue_is_error() {
        assert!(parse_args(&argv(&["hp", "worker", "--", "true"])).is_err());
    }

    #[test]
    fn queue_defaults_from_project_resolver() {
        let a = argv(&["hp", "worker", "--", "true"]);
        let got = parse_args_with(&a, &|| Some("proj-1".to_string())).unwrap();
        assert_eq!(got.queue, "proj-1");
        // An explicit --queue wins over the resolver.
        let b = argv(&["hp", "worker", "--queue", "x", "--", "true"]);
        let got = parse_args_with(&b, &|| Some("proj-1".to_string())).unwrap();
        assert_eq!(got.queue, "x");
        // No match: a clear error naming --queue.
        let err = parse_args_with(&a, &|| None).unwrap_err();
        assert!(err.contains("--queue"));
    }

    #[test]
    fn missing_child_is_error() {
        assert!(parse_args(&argv(&["hp", "worker", "--queue", "q"])).is_err());
        assert!(parse_args(&argv(&["hp", "worker", "--queue", "q", "--"])).is_err());
    }

    #[test]
    fn unknown_flag_is_error() {
        assert!(parse_args(&argv(&["hp", "worker", "--bogus", "--", "true"])).is_err());
    }

    #[test]
    fn parses_count_with_default_and_validation() {
        assert_eq!(
            parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"]))
                .unwrap()
                .count,
            1
        );
        assert_eq!(
            parse_args(&argv(&[
                "hp", "worker", "--queue", "q", "--count", "4", "--", "true"
            ]))
            .unwrap()
            .count,
            4
        );
        assert_eq!(
            parse_args(&argv(&[
                "hp",
                "worker",
                "--queue=q",
                "--count=2",
                "--",
                "true"
            ]))
            .unwrap()
            .count,
            2
        );
        assert!(parse_args(&argv(&[
            "hp", "worker", "--queue", "q", "--count", "0", "--", "true"
        ]))
        .is_err());
        assert!(parse_args(&argv(&[
            "hp", "worker", "--queue", "q", "--count", "x", "--", "true"
        ]))
        .is_err());
    }

    #[test]
    fn parses_retry_window_and_nack_delay() {
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--retry-window",
            "5",
            "--nack-delay",
            "250",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(a.retry_window_secs, 5);
        assert_eq!(a.nack_delay_ms, Some(250));

        let d = parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).unwrap();
        assert_eq!(d.retry_window_secs, 0);
        assert_eq!(d.nack_delay_ms, None);

        assert!(parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--retry-window",
            "x",
            "--",
            "true"
        ]))
        .is_err());
    }

    #[test]
    fn parses_visibility_flags_with_frozen_defaults() {
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--stream",
            "--log-dir",
            "/tmp/hp-logs",
            "--linger",
            "30",
            "--",
            "true",
        ]))
        .unwrap();
        assert!(a.stream);
        assert_eq!(a.log_dir.as_deref(), Some(Path::new("/tmp/hp-logs")));
        assert_eq!(a.linger_secs, 30);

        let eq = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue=q",
            "--log-dir=/tmp/l",
            "--linger=5",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(eq.log_dir.as_deref(), Some(Path::new("/tmp/l")));
        assert_eq!(eq.linger_secs, 5);

        // Defaults keep the original inherit-stdio, exit-on-drain behaviour.
        let d = parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).unwrap();
        assert!(!d.stream);
        assert_eq!(d.log_dir, None);
        assert_eq!(d.linger_secs, 0);
        assert!(!ChildOutput::default().piped());
        assert!(parse_args(&argv(&[
            "hp", "worker", "--queue", "q", "--linger", "x", "--", "true"
        ]))
        .is_err());
    }

    #[test]
    fn renders_claude_stream_json_events_and_passes_other_output_through() {
        // Plain program output is untouched — a non-claude task still reads normally.
        assert_eq!(
            render_stream_line("cargo test: 12 passed").as_deref(),
            Some("cargo test: 12 passed")
        );
        // Malformed JSON is output, not an error.
        assert_eq!(
            render_stream_line("{not json").as_deref(),
            Some("{not json")
        );
        // Assistant text + tool calls collapse to one progress line.
        let a = render_stream_line(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Fixing the\n  installer"},{"type":"tool_use","name":"Edit"}]}}"#,
        )
        .unwrap();
        assert_eq!(a, "Fixing the installer ⚙ Edit");
        // Tool results (user turns) are dropped as noise.
        assert_eq!(
            render_stream_line(r#"{"type":"user","message":{"content":[]}}"#),
            None
        );
        // The final result line reports success/failure.
        let ok = render_stream_line(r#"{"type":"result","is_error":false,"result":"branch x"}"#)
            .unwrap();
        assert_eq!(ok, "✓ done: branch x");
        let bad = render_stream_line(r#"{"type":"result","is_error":true,"result":"build broke"}"#)
            .unwrap();
        assert_eq!(bad, "✗ failed: build broke");
    }

    #[test]
    fn per_task_log_path_is_queue_and_task_scoped() {
        let out = ChildOutput {
            stream: false,
            log_dir: Some(PathBuf::from("/tmp/logs")),
        };
        assert!(out.piped());
        assert_eq!(
            out.log_path("g7", "0123456789abcdef"),
            Some(PathBuf::from("/tmp/logs/g7-01234567.log"))
        );
        assert_eq!(ChildOutput::default().log_path("g7", "abc"), None);
    }

    #[test]
    fn parses_worktree_flag() {
        assert!(
            parse_args(&argv(&[
                "hp",
                "worker",
                "--queue",
                "q",
                "--worktree",
                "--base",
                "main",
                "--",
                "true"
            ]))
            .unwrap()
            .worktree
        );
        assert!(
            !parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"]))
                .unwrap()
                .worktree
        );
    }

    #[test]
    fn worktree_without_base_is_refused_with_teaching_error() {
        let err = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--worktree",
            "--",
            "true",
        ]))
        .unwrap_err();
        // The refusal must teach the fix: name the flag, state the new requirement, and show
        // both real forms — independent work off main and a dependent wave off its integration
        // branch.
        assert!(err.contains("--worktree now requires --base"), "{err}");
        assert!(err.contains("--base main"), "{err}");
        assert!(err.contains("--base <your-integration-branch>"), "{err}");
        // Without --worktree, --base stays optional.
        assert!(parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).is_ok());
    }

    #[test]
    fn parses_base_flag() {
        assert_eq!(
            parse_args(&argv(&[
                "hp",
                "worker",
                "--queue",
                "q",
                "--worktree",
                "--base",
                "main",
                "--",
                "true"
            ]))
            .unwrap()
            .base
            .as_deref(),
            Some("main")
        );
        assert_eq!(
            parse_args(&argv(&[
                "hp",
                "worker",
                "--queue=q",
                "--worktree",
                "--base=g5/int",
                "--",
                "true"
            ]))
            .unwrap()
            .base
            .as_deref(),
            Some("g5/int")
        );
        assert_eq!(
            parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"]))
                .unwrap()
                .base,
            None
        );
        assert!(parse_args(&argv(&["hp", "worker", "--queue", "q", "--base"])).is_err());
    }

    /// Run git in `repo` with host config neutralized (a global `commit.gpgsign` etc. must not
    /// leak into the scratch repo), panicking on failure so a broken fixture reads as the test's
    /// own assertion.
    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Scratch repo whose HEAD sits on a diverged branch — the shared-checkout hazard the
    /// `--base` flag exists for. Layout: `main` at commit A; `int` = A + one commit;
    /// `wrong` = A + one commit, checked out (HEAD).
    fn scratch_repo(tag: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("hp-base-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["commit", "--allow-empty", "-m", "A"]);
        git(&repo, &["checkout", "-b", "int"]);
        git(&repo, &["commit", "--allow-empty", "-m", "B"]);
        git(&repo, &["checkout", "-b", "wrong", "main"]);
        git(&repo, &["commit", "--allow-empty", "-m", "C"]);
        repo
    }

    /// The path [`scratch_repo`] uses for `tag`, without (re)creating it.
    fn scratch_repo_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hp-base-test-{tag}-{}", std::process::id()))
    }

    /// Scratch key dir (the disk-backed worktree store) beside the scratch repo.
    fn kd(repo: &Path) -> PathBuf {
        PathBuf::from(format!("{}-kd", repo.display()))
    }

    #[test]
    fn parses_cache_size_flags_and_errors_on_bad_values() {
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--slot-max-size",
            "20G",
            "--cache-max-size=100G",
            "--soft-free",
            "0",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(a.slot_max_size, Some(20 << 30));
        assert_eq!(a.cache_max_size, Some(100 << 30));
        assert_eq!(a.soft_free, Some(0));
        assert!(!a.prune_cache && !a.dry_run);
        let d = parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).unwrap();
        assert_eq!(
            (d.slot_max_size, d.cache_max_size, d.soft_free),
            (None, None, None)
        );
        for flag in ["--slot-max-size", "--cache-max-size", "--soft-free"] {
            let e = parse_args(&argv(&[
                "hp", "worker", "--queue", "q", flag, "lots", "--", "true",
            ]))
            .unwrap_err();
            assert!(e.starts_with(&format!("{flag}:")), "{e}");
            let e = parse_args(&argv(&["hp", "worker", "--queue", "q", flag])).unwrap_err();
            assert!(e.contains("needs a value"), "{e}");
        }
    }

    #[test]
    fn prune_cache_needs_no_queue_or_child_and_dry_run_requires_it() {
        let a = parse_args(&argv(&["hp", "worker", "--prune-cache", "--dry-run"])).unwrap();
        assert!(a.prune_cache && a.dry_run);
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--prune-cache",
            "--worktree-root",
            "/data/wt",
            "--slot-max-size=1K",
        ]))
        .unwrap();
        assert!(a.prune_cache && !a.dry_run);
        assert_eq!(a.slot_max_size, Some(1024));
        let e = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--dry-run",
            "--",
            "true",
        ]))
        .unwrap_err();
        assert!(e.contains("--prune-cache"), "{e}");
        // Without --prune-cache the queue and child stay required.
        assert!(parse_args(&argv(&["hp", "worker", "--", "true"])).is_err());
    }

    #[test]
    fn parses_worktree_root_and_min_free() {
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--worktree",
            "--base",
            "main",
            "--worktree-root",
            "/data/wt",
            "--min-free",
            "5G",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(a.worktree_root.as_deref(), Some(Path::new("/data/wt")));
        assert_eq!(a.min_free, Some(5 << 30));
        let e = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue=q",
            "--worktree-root=rel",
            "--min-free=0",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(e.worktree_root.as_deref(), Some(Path::new("rel")));
        assert_eq!(e.min_free, Some(0));
        let d = parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).unwrap();
        assert_eq!((d.worktree_root, d.min_free), (None, None));
        assert_eq!(d.max_cache_slots, None);
        let c = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--max-cache-slots",
            "3",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(c.max_cache_slots, Some(3));
        let c = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue=q",
            "--max-cache-slots=0",
            "--",
            "true",
        ]))
        .unwrap();
        assert_eq!(c.max_cache_slots, Some(0));
        assert!(parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--max-cache-slots",
            "-1",
            "--",
            "true"
        ]))
        .is_err());
        assert!(parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--min-free",
            "lots",
            "--",
            "true"
        ]))
        .is_err());
        assert!(parse_args(&argv(&["hp", "worker", "--queue", "q", "--worktree-root"])).is_err());
    }

    #[test]
    fn worktree_forks_from_explicit_base_not_cwd_head() {
        let repo = scratch_repo("fork");
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let main = git(&repo, &["rev-parse", "main"]);
        assert_ne!(
            head, main,
            "fixture must diverge or the test proves nothing"
        );

        // Explicit --base main forks from main even though the checkout's HEAD is elsewhere.
        let wt = Worktree::create_in(&repo, &kd(&repo), "q", "aaaa0000", "main").unwrap();
        assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), main);
        wt.remove();

        // A dependent wave forks its integration branch the same way.
        let int = git(&repo, &["rev-parse", "int"]);
        let wt = Worktree::create_in(&repo, &kd(&repo), "q", "bbbb0000", "int").unwrap();
        assert_eq!(git(&wt.path, &["rev-parse", "HEAD"]), int);
        wt.remove();

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(kd(&repo));
    }

    #[test]
    fn stale_task_branch_guard_compares_against_base_not_head() {
        let repo = scratch_repo("guard");

        // Stale branch AT the base (no uncollected work) → reset with -B and fork the base.
        git(&repo, &["branch", "worker/q/cccc0000", "main"]);
        let wt = Worktree::create_in(&repo, &kd(&repo), "q", "cccc0000", "main").unwrap();
        assert_eq!(
            git(&wt.path, &["rev-parse", "HEAD"]),
            git(&repo, &["rev-parse", "main"])
        );
        wt.remove();

        // Stale branch AHEAD of the base (uncollected commits; here it sits on `wrong`) → refuse
        // even though HEAD == `wrong` would have made the old HEAD-relative check wave it through.
        git(&repo, &["branch", "worker/q/dddd0000", "wrong"]);
        let err = match Worktree::create_in(&repo, &kd(&repo), "q", "dddd0000", "main") {
            Err(e) => e.to_string(),
            Ok(_) => panic!("stale branch ahead of base must be refused"),
        };
        assert!(err.contains("already exists"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(kd(&repo));
    }

    // ── #86: an exit-0 task with no commit is not done; uncommitted work is saved first ──

    /// Fork a task worktree off `main`, let `work` play the child inside it, then settle it the
    /// way `drain` does and decide. Returns the verdict, the settled result, and whether the
    /// worktree dir is gone afterwards.
    fn run_task(
        tag: &str,
        exit_ok: bool,
        allow_empty: bool,
        work: impl FnOnce(&Path),
    ) -> (Verdict, Settled, PathBuf) {
        let repo = scratch_repo(tag);
        let wt = Worktree::create_in(&repo, &kd(&repo), "q", "eeee0000", "main").unwrap();
        assert_eq!(wt.fork_sha, git(&repo, &["rev-parse", "main"]));
        work(&wt.path);
        let settled = wt.settle();
        let path = wt.path.clone();
        wt.remove();
        assert!(!path.exists(), "worktree removed after settle");
        let v = verdict(&Ok(exit_ok), Some(&settled), allow_empty);
        (v, settled, repo)
    }

    fn cleanup(repo: &Path) {
        let _ = std::fs::remove_dir_all(repo);
        let _ = std::fs::remove_dir_all(kd(repo));
    }

    #[test]
    fn committed_result_acks() {
        let (v, s, repo) = run_task("res-commit", true, false, |wt| {
            std::fs::write(wt.join("f.txt"), "done\n").unwrap();
            git(wt, &["add", "-A"]);
            git(wt, &["commit", "-m", "work"]);
        });
        assert_eq!(v, Verdict::Ack { warn: None });
        assert_eq!(s.commits, Ok(1));
        assert_eq!(s.patch, Ok(None));
        // The commit survives on the branch.
        git(&repo, &["rev-parse", "--verify", "worker/q/eeee0000"]);
        cleanup(&repo);
    }

    #[test]
    fn exit0_no_commit_dirty_fails_with_reason_and_saves_patch() {
        let (v, s, repo) = run_task("res-dirty", true, false, |wt| {
            std::fs::write(wt.join("lost.txt"), "precious\n").unwrap();
        });
        let patch = s.patch.clone().unwrap().expect("a patch was saved");
        assert!(
            patch.starts_with(kd(&repo).join("evidence")),
            "{}",
            patch.display()
        );
        let body = std::fs::read_to_string(&patch).unwrap();
        assert!(
            body.contains("lost.txt") && body.contains("+precious"),
            "{body}"
        );
        let sha12 = &git(&repo, &["rev-parse", "main"])[..12];
        assert_eq!(
            v,
            Verdict::Nack {
                requeue: false,
                reason: format!(
                    "no commit on worker/q/eeee0000 beyond base {sha12} (child exited 0); \
                     uncommitted changes saved to {}",
                    patch.display()
                ),
            }
        );
        cleanup(&repo);
    }

    #[test]
    fn exit0_no_commit_clean_fails_without_patch() {
        let (v, s, repo) = run_task("res-clean", true, false, |_| {});
        assert_eq!(s.patch, Ok(None));
        let Verdict::Nack { requeue, reason } = v else {
            panic!("an empty result must not ack: {v:?}");
        };
        assert!(!requeue);
        assert!(
            reason.starts_with("no commit on worker/q/eeee0000 beyond base ")
                && reason.ends_with("(child exited 0); worktree was clean, nothing saved"),
            "{reason}"
        );
        assert!(!kd(&repo).join("evidence").exists());
        cleanup(&repo);
    }

    #[test]
    fn allow_empty_result_acks_an_empty_exit0() {
        let (v, _, repo) = run_task("res-allow", true, true, |_| {});
        assert_eq!(v, Verdict::Ack { warn: None });
        cleanup(&repo);
    }

    #[test]
    fn nonzero_dirty_nacks_for_retry_and_saves_patch() {
        let (v, s, repo) = run_task("res-fail", false, false, |wt| {
            std::fs::write(wt.join("half.txt"), "wip\n").unwrap();
        });
        let patch = s.patch.unwrap().expect("a patch was saved");
        assert!(std::fs::read_to_string(&patch)
            .unwrap()
            .contains("half.txt"));
        assert_eq!(
            v,
            Verdict::Nack {
                requeue: true,
                reason: format!(
                    "child exited non-zero; uncommitted changes saved to {}",
                    patch.display()
                ),
            }
        );
        cleanup(&repo);
    }

    #[test]
    fn commit_check_uses_the_pinned_fork_sha_not_the_moving_base() {
        // `main` advancing mid-task (a dependent wave's base) must not count as task commits.
        let (v, s, repo) = run_task("res-moving", true, false, |_| {
            let repo = scratch_repo_path("res-moving");
            git(&repo, &["checkout", "main"]);
            git(&repo, &["commit", "--allow-empty", "-m", "advance"]);
        });
        assert_eq!(s.commits, Ok(0));
        assert!(matches!(v, Verdict::Nack { requeue: false, .. }), "{v:?}");
        cleanup(&repo);
    }

    #[test]
    fn verdict_edges() {
        let s = |commits, patch| Settled {
            branch: "b".into(),
            fork_sha: "0123456789abcdef".into(),
            commits,
            patch,
        };
        // No worktree → the old exit-code-only behaviour.
        assert_eq!(verdict(&Ok(true), None, false), Verdict::Ack { warn: None });
        // Committed but also left dirty work → ack, with a warning naming the patch.
        let v = verdict(
            &Ok(true),
            Some(&s(Ok(2), Ok(Some("/e/p.patch".into())))),
            false,
        );
        assert_eq!(
            v,
            Verdict::Ack {
                warn: Some(
                    "task left uncommitted work; uncommitted changes saved to /e/p.patch".into()
                )
            }
        );
        // Unverifiable commit count → retryable nack, never an ack.
        let v = verdict(&Ok(true), Some(&s(Err("boom".into()), Ok(None))), true);
        assert_eq!(
            v,
            Verdict::Nack {
                requeue: true,
                reason: "cannot verify commits on b: boom".into()
            }
        );
        // Runner error keeps its text, plus the evidence.
        let v = verdict(
            &Err("lease lost".into()),
            Some(&s(Ok(0), Ok(Some("/p".into())))),
            false,
        );
        assert_eq!(
            v,
            Verdict::Nack {
                requeue: true,
                reason: "lease lost; uncommitted changes saved to /p".into()
            }
        );
    }

    #[test]
    fn parses_allow_empty_result_flag_and_env() {
        let a = parse_args(&argv(&["hp", "worker", "--queue", "q", "--", "true"])).unwrap();
        assert!(!a.allow_empty_result, "default off");
        let a = parse_args(&argv(&[
            "hp",
            "worker",
            "--queue",
            "q",
            "--allow-empty-result",
            "--",
            "true",
        ]))
        .unwrap();
        assert!(a.allow_empty_result);
        for t in ["1", "true", "YES", " on "] {
            assert!(env_truthy(Some(t)), "{t}");
        }
        for f in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!env_truthy(f), "{f:?}");
        }
    }
}
