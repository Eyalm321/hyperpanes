//! `hyperpanes` — the native Slint GUI (Phase 4, Wave 1: **multi-window**).
//!
//! This file is now a thin **bootstrap**: it owns the Tokio runtime + the one shared
//! [`session_manager::SessionManager`], creates the app-level [`app::App`] window
//! registry, spawns the first window, and starts the single 8 ms pump timer that drives
//! every window. All the interesting logic lives in the modules:
//!
//!   * [`app`]      — the **window registry** + central event drain + per-window wiring;
//!   * [`state`]    — one window's workspace state (tabs/panes/layout/zoom) and its
//!                    mutate-then-resync API (**Seam #1**);
//!   * [`command`]  — the `Command` enum + `dispatch` (**Seam #2**);
//!   * [`paneview`] — resync (State → Slint models) + the per-window render pump;
//!   * [`theme`]    — palette, layout metadata, font loading;
//!   * [`window`]   — Win32 frameless / fullscreen glue (per window).
//!
//! The `.slint` views carry an empty overlay slot (**Seam #3**) for Wave-2 panels.
//! See `ARCHITECTURE.md`. PTYs are owned centrally; a window only references pane uids,
//! so a pane can be re-hosted in any window (replay-primed, no PTY restart).

#![cfg_attr(windows, windows_subsystem = "windows")]

mod ai;
mod app;
mod ask_alert;
mod command;
mod contextmenu;
mod control_cli;
mod control_host;
mod crash;
mod dbus;
mod devices;
mod drag;
#[cfg(all(test, unix))]
mod fake_daemon;
#[cfg(test)]
mod focus_reentrancy_tests;
mod glow;
mod history_scan;
mod image_paste;
mod keybindings;
mod pair;
mod palette;
mod pane;
mod paneview;
mod prefs;
mod project_queue;
mod remote;
mod remote_hosts;
mod sidebar;
mod state;
#[cfg(test)]
mod tab_cursor_tests;
mod tabdock;
mod task_list;
mod tetris;
mod theme;
mod update;
mod window;
mod worker;

use std::sync::Arc;
use std::time::Duration;

use hyperpanes_core::session_manager::{SessionEvent, SessionManager};

use slint::platform::Key;
use slint::SharedString;
use tokio::sync::mpsc::unbounded_channel;

use app::{App, PendingSeed};
use command::{dispatch, Command};
use state::State;

slint::include_modules!();

/// Append a line to the debug log when `HYPERPANES_DEBUG` is set. The path is
/// printed once at startup. Used to trace the divider/command paths.
pub fn dbg_log(msg: &str) {
    use std::io::Write;
    if std::env::var_os("HYPERPANES_DEBUG").is_none() {
        return;
    }
    let path = std::env::temp_dir().join("hyperpanes-debug.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// Parse the `--session-daemon <salt>` mode flag out of `argv`, returning the salt when
/// present. Accepts both `--session-daemon <salt>` and `--session-daemon=<salt>`. Returns
/// `None` for a normal GUI launch. Kept here (not in core) so `main` stays the entry and
/// core owns the daemon logic.
fn session_daemon_salt(argv: &[String]) -> Option<String> {
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        if let Some(rest) = arg.strip_prefix("--session-daemon") {
            if let Some(inline) = rest.strip_prefix('=') {
                return Some(inline.to_string());
            }
            if rest.is_empty() {
                // `--session-daemon <salt>` — the salt is the next argv token.
                return it.next().cloned();
            }
        }
    }
    None
}

/// Whether `argv` carries the `--kill-daemon` flag (the M3 lifecycle entry: connect to the
/// running session daemon, tell it to shut down its sessions + exit, then return). A bare
/// flag — the salt is the user-data dir (the same key the daemon's discovery uses), resolved
/// in `main`. No-op if no daemon is running.
fn wants_kill_daemon(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--kill-daemon")
}

/// Lightweight perf instrumentation for the Wave-2 perf track (Task 17). Enabled by setting
/// `HYPERPANES_PERFLOG` to a file path (or `1` / empty for a default temp path), so the
/// startup-latency (#2) and scroll-region-throughput (#1) work can be measured before/after
/// without an external profiler. Completely inert (one `OnceLock` load) when the env var is
/// unset, so it costs nothing in normal runs. Single UI thread, so the tick aggregates live
/// in a `thread_local`.
pub(crate) mod perf {
    use std::cell::RefCell;
    use std::io::Write;
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    static PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();

    /// Capture t0 + resolve the log path. Call once at the very top of `main`.
    pub fn init() {
        let _ = START.get_or_init(Instant::now);
        let _ = PATH.get_or_init(|| {
            std::env::var_os("HYPERPANES_PERFLOG").map(|v| {
                let s = v.to_string_lossy();
                if s.is_empty() || s == "1" {
                    std::env::temp_dir().join("hyperpanes-perf.log")
                } else {
                    std::path::PathBuf::from(s.as_ref())
                }
            })
        });
    }

    /// Whether perf logging is on (cheap — a resolved `OnceLock` load).
    #[inline]
    pub fn enabled() -> bool {
        matches!(PATH.get(), Some(Some(_)))
    }

    /// Milliseconds since [`init`].
    pub fn elapsed_ms() -> f64 {
        START
            .get()
            .map(|s| s.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    }

    fn write_line(line: &str) {
        if let Some(Some(p)) = PATH.get() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
            {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    /// Record a one-off timestamped milestone (used for the startup path, #2).
    pub fn mark(label: &str) {
        if !enabled() {
            return;
        }
        write_line(&format!("[+{:.1}ms] {label}", elapsed_ms()));
    }

    struct TickStats {
        ticks: u64,
        events: u64,
        bytes: u64,
        renders: u64,
        drain_ns: u128,
        render_ns: u128,
        tick_ns: u128,
        window: Option<Instant>,
    }
    impl TickStats {
        const fn zero() -> Self {
            TickStats {
                ticks: 0,
                events: 0,
                bytes: 0,
                renders: 0,
                drain_ns: 0,
                render_ns: 0,
                tick_ns: 0,
                window: None,
            }
        }
    }
    thread_local! {
        static TICK: RefCell<TickStats> = const { RefCell::new(TickStats::zero()) };
    }

    /// Accumulate one tick's work; flush a `[tick/s]` summary ~once a second while there is
    /// activity. `drain_ns` covers the session-event drain+feed, `render_ns` the per-window
    /// render pump, `tick_ns` the whole tick — so the summary shows the app's busy fraction
    /// (is the app the throughput bottleneck, or is it idle waiting on the pty?).
    pub fn tick(
        events: u64,
        bytes: u64,
        renders: u64,
        drain_ns: u128,
        render_ns: u128,
        tick_ns: u128,
    ) {
        if !enabled() {
            return;
        }
        TICK.with(|t| {
            let mut t = t.borrow_mut();
            if t.window.is_none() {
                t.window = Some(Instant::now());
            }
            t.ticks += 1;
            t.events += events;
            t.bytes += bytes;
            t.renders += renders;
            t.drain_ns += drain_ns;
            t.render_ns += render_ns;
            t.tick_ns += tick_ns;
            let elapsed = t.window.map(|w| w.elapsed()).unwrap_or_default();
            if elapsed.as_millis() >= 1000 && (t.events > 0 || t.renders > 0) {
                let secs = elapsed.as_secs_f64().max(1e-6);
                write_line(&format!(
                    "[tick/s] ticks={} events={} bytes={} ({:.2} MB/s) renders={} drain={:.1}ms/s render={:.1}ms/s busy={:.1}ms/s",
                    t.ticks,
                    t.events,
                    t.bytes,
                    (t.bytes as f64 / 1e6) / secs,
                    t.renders,
                    t.drain_ns as f64 / 1e6 / secs,
                    t.render_ns as f64 / 1e6 / secs,
                    t.tick_ns as f64 / 1e6 / secs,
                ));
                *t = TickStats { window: Some(Instant::now()), ..TickStats::zero() };
            }
        });
    }
}

/// `--help`/`--version` classification, checked before ANY other mode (crash-report,
/// session-daemon, single-instance gate, …) so `hyperpanes --help` always prints to stdout
/// and exits, instead of silently forwarding to a running primary instance or falling through
/// to the GUI launch path.
#[derive(Debug, PartialEq, Eq)]
enum InfoMode {
    Help,
    Version,
}

/// Classifies `argv` as a `--help`/`--version` request, or `None` for anything else (including
/// a bare GUI launch or a subcommand like `worker`/`pair`). Only looks at `argv[1]` — the first
/// CLI arg after the program path — so e.g. `hyperpanes -c "echo --help"` isn't misclassified.
fn cli_info_mode(argv: &[String]) -> Option<InfoMode> {
    match argv.get(1).map(String::as_str) {
        Some("--help") | Some("-h") | Some("help") => Some(InfoMode::Help),
        Some("--version") | Some("-V") => Some(InfoMode::Version),
        _ => None,
    }
}

const USAGE: &str = "\
hyperpanes — tiled terminal workspace with AI-pane orchestration

USAGE:
    hyperpanes                    Launch the GUI (resumes the last session, or a workspace
                                   file / -c command passed on the command line)
    hyperpanes worker --queue <name> [--worker <id>] [--count N] [--worktree --base <committish>]
                       [--allow-empty-result] [--retry-window <secs>] [--nack-delay <ms>]
                       -- <cmd> [args...]
                                   Drain a work queue by running <cmd> per claimed task. With
                                   --worktree, an exit 0 with no commit fails the task (and
                                   uncommitted work is saved as a patch) unless
                                   --allow-empty-result
    hyperpanes inbox-hook          (internal) Claude Code hook: print this pane's new inbox mail as
                                   additionalContext; always exits 0
    hyperpanes pair [--device <label>] [--ttl <30d|12h|90m|<ms>>]
                                   Mint a per-device token and print pairing URLs + a QR code
    hyperpanes devices             List paired mobile devices
    hyperpanes revoke <label>      Revoke a paired device by label
    hyperpanes pane list [--json]  List every pane: tab | label | id | status
    hyperpanes pane read (<paneId>... | --all) [--tail N] [--match <word|word>] [--json]
                                   Print panes' screens, their last N lines (default 20), with
                                   awaitingInput and busy; --match keeps the panes whose screen
                                   holds any of the words. Read-only: nothing is typed

FLAGS:
    --kill-daemon                  Shut down the running session daemon for this install, then exit
    -h, --help                     Print this help and exit
    -V, --version                  Print the version and exit

    --session-daemon <salt>        (internal) run the headless session daemon
    --crash-report <path>          (internal) show the crash-recovery dialog for a log
";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // t0 for the perf log (#2 startup) — must be the very first thing so every mark is
    // relative to process entry. Inert unless `HYPERPANES_PERFLOG` is set.
    perf::init();
    perf::mark("main: enter");

    // `--help`/`--version`: handled before ANY other mode, including the single-instance gate
    // (~line 358 pre-fix), which would otherwise silently forward these to a running primary
    // and exit 0 without printing anything (the original defect).
    {
        let argv: Vec<String> = std::env::args().collect();
        match cli_info_mode(&argv) {
            Some(InfoMode::Help) => {
                print!("{USAGE}");
                return Ok(());
            }
            Some(InfoMode::Version) => {
                println!("hyperpanes {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            None => {}
        }
    }

    // `hyperpanes inbox-hook`: a Claude Code hook (PostToolUse / UserPromptSubmit) that prints
    // the pane's new control-plane mail as additionalContext. Handled right after --help so it
    // starts fast, before the crash hook, daemon, worker and GUI init. Never fails.
    if std::env::args().nth(1).as_deref() == Some("inbox-hook") {
        let default_file = hyperpanes_core::persistence::paths::control_json();
        let cursor_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|v| std::path::PathBuf::from(v).join("hyperpanes"))
            .unwrap_or_else(hyperpanes_core::persistence::paths::state_dir)
            .join("inbox-cursor");
        hyperpanes_core::inbox_hook::main_entry(&default_file, &cursor_dir);
        return Ok(());
    }

    // Crash-reporter mode: a fresh process spawned by the panic hook (or by the next launch when a
    // crash went unacknowledged) to show the recovery dialog. Handle it before ANY app init or the
    // single-instance gate. It needs no Tokio runtime: rfd's dialogs run on zenity and the
    // async-io portal transport (see `crate::dbus`). It never installs the panic hook below (so a
    // panic in the reporter can't recurse).
    {
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--crash-report") {
            let log = args
                .get(i + 1)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(crash::default_log_path);
            let outcome = crash::run_report(&log);
            crash::clear_marker();
            if matches!(outcome, crash::Outcome::Relaunch) {
                crash::relaunch();
            }
            return Ok(());
        }
    }

    // Capture any panic to a crash log (the windowed subsystem has no console), then pop a crash
    // reporter from a fresh process (this one is unwinding) — see `crate::crash`. A panic on a
    // D-Bus client thread (AT-SPI bridge, portal, tray) kills only that thread, and the app keeps
    // running without the feature, so the hook logs it at ERROR instead of raising the reporter
    // over a live app (`crash::route`).
    std::panic::set_hook(crash::panic_hook(
        std::thread::current().id(),
        crash::default_log_path(),
        |path| {
            crate::crash::write_marker(path);
            // Guard against recursion if the reporter itself panics (it sets this env on its child).
            if std::env::var_os("HYPERPANES_CRASH_CHILD").is_none() {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe)
                        .arg("--crash-report")
                        .arg(path)
                        .env("HYPERPANES_CRASH_CHILD", "1")
                        .spawn();
                }
            }
        },
    ));

    // Session-daemon mode (`--session-daemon <salt>`): run the headless PTY-owning daemon
    // and return — no GUI, no fonts, no window. The daemon owns the sessions so they
    // survive a GUI crash (session-daemon-plan M0); the logic lives entirely in core, this
    // is just the entry. It builds its own Tokio runtime and blocks until the daemon exits.
    let argv0: Vec<String> = std::env::args().collect();
    if let Some(salt) = session_daemon_salt(&argv0) {
        dbg_log(&format!("session-daemon: starting for salt {salt:?}"));
        hyperpanes_core::session::daemon::run(&salt)?;
        return Ok(());
    }

    // `--kill-daemon` mode (M3): connect to the running session daemon for THIS user-data dir
    // and ask it to kill its sessions + exit, then return without launching a GUI. A no-op if
    // none is running. The salt is the user-data dir — the same key `new_daemon` and the
    // daemon's discovery use — so we kill the daemon that THIS install/dev build would attach
    // to (an isolated instance has its own).
    if wants_kill_daemon(&argv0) {
        let salt = hyperpanes_core::persistence::paths::user_data_dir()
            .to_string_lossy()
            .into_owned();
        match hyperpanes_core::session::daemon::kill_daemon(&salt) {
            Ok(true) => dbg_log("kill-daemon: shut the running daemon down"),
            Ok(false) => dbg_log("kill-daemon: no daemon was running (no-op)"),
            Err(e) => dbg_log(&format!("kill-daemon: error {e}")),
        }
        return Ok(());
    }

    // Past the daemon / kill-daemon branches this process is the GUI: from here on, every
    // pane kill it requests (and, on the in-process backend, every kill/exit its registry
    // carries out) is recorded with its reason in session-events.log.
    if !worker::wants_worker(&argv0) {
        hyperpanes_core::persistence::session_log::set_role("gui");
    }

    // Headless worker mode (`worker --queue <q> -- <cmd>`): drain a work queue by running a
    // child command per claimed task, acking/nacking on its exit, until the queue empties —
    // then return without launching a GUI. Worker runner MVP (#10); the loop lives in `worker`.
    if worker::wants_worker(&argv0) {
        return worker::run(&argv0);
    }

    // Everything below that is a plain command line — `pair`, `devices`, `revoke` — writes
    // its answer to stdout, and whoever asked is entitled to stop reading it:
    // `hyperpanes devices | head -1` is an ordinary thing to type. Rust starts every process
    // with SIGPIPE ignored so a closed pipe arrives as an `io::Error` rather than a signal, and
    // `println!` has nowhere to put that error but a panic — so the most routine shell idiom
    // there is ends in a backtrace and a crash dialog, for a condition every other Unix tool
    // treats as "the reader has what it wanted". Restore the default disposition, but only for
    // those modes: the GUI, the session daemon and the worker keep the ignore, because there a
    // broken pipe is a thing to handle and dying on one would take live terminals with it.
    if pipeable_cli(&argv0) {
        restore_default_sigpipe();
    }

    // `pair` mode: mint a per-device token, print mobile-app pairing URLs + a terminal QR, then
    // return without launching a GUI (docs/mobile-client-plan.md).
    if pair::wants_pair(&argv0) {
        return pair::run(&argv0).map_err(Into::into);
    }

    // `devices` / `revoke <label>`: list or drop paired mobile clients via the control API.
    if devices::wants_devices(&argv0) {
        return devices::run_list().map_err(Into::into);
    }
    if devices::wants_revoke(&argv0) {
        return devices::run_revoke(&argv0).map_err(Into::into);
    }

    // `pane list` / `pane read`: read-only views of the running app's panes via the control API
    // (an agent or watchdog reads which prompt a pane shows without a helper script).
    if pane::wants_pane(&argv0) {
        return pane::run(&argv0).map_err(Into::into);
    }

    // GUI mode from here on. Refuse a partly isolated instance (control file / state dir
    // diverted while the data dir is still the live default): it would attach the live work
    // queue and requeue other agents' in-flight tasks on boot. `HYPERPANES_ALLOW_SHARED_DATA=1`
    // overrides (see `persistence::isolation`). The CLI modes above never open the data dir's
    // work queue, so they are not gated.
    if let Err(refusal) = hyperpanes_core::persistence::isolation::check(
        &hyperpanes_core::persistence::paths::resolve_control_file(),
    ) {
        let msg = refusal.to_string();
        eprintln!("hyperpanes: {msg}");
        dbg_log(&format!("isolation: {msg}"));
        // A desktop launch has no visible stderr, so say it in a dialog too (best-effort).
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Hyperpanes: partly isolated instance")
            .set_description(msg)
            .show();
        std::process::exit(2);
    }

    // Extract the baked-in OFL fonts (Fira Code / JetBrains Mono) so they always resolve.
    crate::prefs::init_bundled_fonts();

    let rt = tokio::runtime::Runtime::new()?;
    let _guard = rt.enter();

    // Single-instance gate (replaces Electron `requestSingleInstanceLock`). Salted by the
    // userData dir so an isolated instance (temp APPDATA / XDG dirs) or a differently-housed
    // dev build never collides with the installed app, exactly like Electron keyed its lock
    // off the userData path. A second launch forwards `{argv, cwd}` to the primary and exits;
    // the primary drains hand-offs in `App::tick` and routes them (attach / new window).
    let argv: Vec<String> = std::env::args().collect();
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    let salt = hyperpanes_core::persistence::paths::user_data_dir()
        .to_string_lossy()
        .into_owned();
    let mut handoff_primary = None;
    match hyperpanes_core::single_instance::acquire(&salt) {
        Ok(hyperpanes_core::single_instance::Instance::Secondary(sec)) => {
            dbg_log("single-instance: secondary, forwarding argv");
            let msg = hyperpanes_core::single_instance::HandoffMessage { argv, cwd };
            let fwd = rt.block_on(async move { sec.forward(&msg).await });
            dbg_log(&format!("single-instance: forward -> {fwd:?}"));
            // Don't wait for the runtime's worker threads on the way out — the hand-off
            // is flushed; exit like Electron's second instance does.
            drop(_guard);
            rt.shutdown_timeout(Duration::from_secs(2));
            fwd?;
            return Ok(());
        }
        Ok(hyperpanes_core::single_instance::Instance::Primary(primary)) => {
            dbg_log("single-instance: primary, serving hand-offs");
            handoff_primary = Some(primary);
        }
        Err(e) => {
            // Gate unavailable on this platform/setup → run standalone.
            dbg_log(&format!("single-instance: gate unavailable ({e})"));
        }
    }

    // Probe the D-Bus session bus once, off the UI thread: a missing or broken bus prints one
    // warning and switches the D-Bus-backed features off instead of failing later.
    dbus::start_probe();

    let (etx, erx) = unbounded_channel::<SessionEvent>();
    // Backend selection (session-daemon-plan M4 — daemon DEFAULT-ON on unix): sessions run in
    // the PTY-owning daemon so they survive a GUI crash. Opt OUT with HYPERPANES_SESSION_DAEMON=0
    // (forces today's in-process path); opt IN on any platform with =1. On Windows the named-pipe
    // transport is not yet verified (WINDOWS-CI-PENDING), so the default there stays in-process
    // until it lands. Selected ONCE here — the GUI's `Arc<SessionManager>` and every call site are
    // backend-agnostic. The daemon is keyed by the SAME `salt` (the user-data dir) as the
    // single-instance gate above, so a dev/isolated instance gets its own daemon. A connect/spawn
    // failure falls back to in-process rather than blocking launch — the daemon is an enhancement,
    // never a hard dependency.
    let want_daemon = match std::env::var("HYPERPANES_SESSION_DAEMON").ok().as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => cfg!(unix),
    };
    // Every pane this GUI spawns carries HYPERPANES_VERSION = this app's version.
    hyperpanes_core::session_manager::set_running_version(env!("CARGO_PKG_VERSION"));
    let mgr = Arc::new(if want_daemon {
        match SessionManager::new_daemon(etx.clone(), &salt) {
            Ok(m) => {
                dbg_log("session-backend: daemon");
                m
            }
            Err(e) => {
                dbg_log(&format!(
                    "session-backend: daemon unavailable ({e}); falling back to in-process"
                ));
                SessionManager::new(etx)
            }
        }
    } else {
        SessionManager::new(etx)
    });

    // Auto-register the Claude SessionStart/SessionEnd hook (best-effort, idempotent) so the
    // pane→conversation marker is written reliably — backing claude-resume and the goals
    // system's marker-gated delivery without the user hand-editing settings.json. Only touches
    // existing Claude config dirs; a missing bundled hook or any write error is a silent no-op.
    // An isolated instance or a cargo dev build never registers (the entry would outlive its
    // scratch tree, #92); `HYPERPANES_CLAUDE_HOOK=1|0` overrides. See `claude_hook`.
    if let Some(hook) = hyperpanes_core::claude_hook::bundled_hook_path() {
        hyperpanes_core::claude_hook::ensure_registered(&hook);
    }

    // The app owns the window registry + the shared session stream.
    let application = App::new(mgr.clone(), erx);

    // Primary: accept hand-offs on a background task; `App::tick` drains the channel on the
    // UI thread (the handler runs on the tokio runtime and must not touch UI state).
    if let Some(primary) = handoff_primary {
        let (htx, hrx) = std::sync::mpsc::channel();
        application.set_handoff_rx(hrx);
        rt.spawn(async move {
            let _ = primary
                .run_server(move |msg| {
                    let _ = htx.send(msg);
                })
                .await;
        });
    }

    // Wire the launch seed: `hyperpanes -c "<cmd>" --shell … --cwd … --name …` (or a
    // positional workspace `.hyperpanes`/`.json`) seeds the first window from that spec;
    // a bare launch falls back to the LAST SESSION (`last-workspace.json`, written when
    // the final window closes — see `app::persist_last_session`), so tabs/layout/per-pane
    // zoom survive a plain relaunch (#14). A first-ever launch (no last-session file)
    // stays an empty shell pane.
    let seed = match hyperpanes_core::workspace::launch::resolve_launch_workspace(&argv, &cwd) {
        Some(file) => PendingSeed::Workspace(Box::new(file)),
        None => PendingSeed::EmptyTab,
    };
    // Next-launch crash detection: if a previous run crashed and its instant reporter never ran
    // (or was killed), surface the dialog now from a separate process. Primary only — a secondary
    // already returned above. The instant reporter clears the marker once shown, so this won't
    // double-fire after a normal crash + dismiss.
    if let Some(log) = crash::pending() {
        crash::clear_marker();
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("--crash-report")
                .arg(&log)
                .env("HYPERPANES_CRASH_CHILD", "1")
                .spawn();
        }
    }

    perf::mark("main: spawn_window begin");
    match seed {
        // A multi-window session/workspace file reopens every window.
        PendingSeed::Workspace(file) => application.spawn_restored(*file),
        other => application.spawn_window(other),
    }
    perf::mark("main: spawn_window done");

    // If auto-update is on, do a quiet GitHub-releases check on startup. This runs on a
    // background thread inside `check`, so it never blocks startup; an offline/failed check
    // is silently skipped, and an available update only surfaces a hint in Preferences →
    // General (never auto-downloads/-installs). Reads the persisted setting directly so we
    // don't depend on a window's state being seeded yet.
    if prefs::load().auto_update {
        application.update.check(true);
    }

    // One shared pump timer drives every window (drain → render → reap). The interval is
    // ADAPTIVE (#3): it starts at the fast cadence and `App::tick` slows it to the idle
    // cadence after a stretch with no work, waking back to fast on input/output. The closure
    // holds a `Weak` so storing the `Timer` inside the `App` (so `tick` can re-interval it)
    // doesn't create a strong reference cycle.
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(app::TICK_FAST_MS),
        {
            let weak = std::rc::Rc::downgrade(&application);
            move || {
                if let Some(app) = weak.upgrade() {
                    app.tick();
                }
            }
        },
    );
    application.set_timer(timer); // App owns the timer for the whole loop + adjusts its interval

    slint::run_event_loop()?;

    // Quit-vs-keep-alive (session-daemon-plan M3). Read the persisted preference fresh (it
    // may have been toggled this session) — default ON: "keep terminals running in the
    // background when Hyperpanes closes".
    //
    //  * Daemon backend + keep-alive ON  → LEAVE the daemon (and its sessions) running, so a
    //    relaunch re-attaches the survivors (the whole point of the daemon). We do NOT call
    //    `kill_all` here, which would defeat persistence.
    //  * Daemon backend + keep-alive OFF → ask the daemon to shut down (kill its sessions +
    //    exit), so nothing lingers after an explicit quit.
    //  * In-process backend (either way) → the PTYs are our children and die with us; the
    //    keep-alive preference is INERT, and `kill_all` is the historical clean teardown.
    let keep_alive = prefs::load().keep_alive;
    if mgr.is_daemon() {
        if keep_alive {
            dbg_log("quit: keep-alive ON — leaving the daemon + sessions running");
        } else {
            dbg_log("quit: keep-alive OFF — shutting the daemon down");
            mgr.shutdown_daemon();
        }
    } else {
        // In-process: keep-alive can't apply (no out-of-process daemon); kill our children.
        mgr.kill_all();
    }
    Ok(())
}

/// Seed a richer workspace (2 tabs, several panes, non-default layouts) so a
/// screenshot exercises the Wave-1 surface. Gated by `HYPERPANES_DEMO`.
pub(crate) fn demo_seed(st: &mut State, mgr: &SessionManager) {
    use hyperpanes_core::layout::presets::Layout;
    // tab 0: 3 panes in main-stack (shows the main divider + focus ring)
    dispatch(st, Command::NewPane, mgr);
    dispatch(st, Command::NewPane, mgr);
    dispatch(st, Command::SetLayout(Layout::MainStack), mgr);
    // tab 1: 2 panes in columns (a vertical divider)
    dispatch(st, Command::NewTab, mgr);
    dispatch(st, Command::NewPane, mgr);
    dispatch(st, Command::SetLayout(Layout::Columns), mgr);
    // land on tab 0
    dispatch(st, Command::SwitchTab(0), mgr);
}

/// Whether `text` is the Slint special key `k`.
pub(crate) fn is_key(text: &str, k: Key) -> bool {
    let s: SharedString = k.into();
    text == s.as_str()
}

/// Whether a key event should reach the shell at all. Drops bare modifiers
/// (Slint reports Shift/Ctrl/Alt/Meta as low control codepoints), F-keys, and
/// other special keys Slint delivers as control/private-use codepoints that
/// `encode_key` would otherwise pass through as garbage bytes.
pub(crate) fn forwardable(text: &str) -> bool {
    // Special keys we explicitly translate to terminal sequences (encode_key).
    const ALLOWED: [Key; 14] = [
        Key::UpArrow,
        Key::DownArrow,
        Key::LeftArrow,
        Key::RightArrow,
        Key::Home,
        Key::End,
        Key::PageUp,
        Key::PageDown,
        Key::Delete,
        Key::Return,
        Key::Backspace,
        Key::Tab,
        // Shift+Tab arrives as Backtab (U+0019, a C0 control char) — without this entry
        // the control-char filter below ate it and Shift+Tab never reached the pty.
        Key::Backtab,
        Key::Escape,
    ];
    if ALLOWED.iter().any(|k| {
        let s: SharedString = (*k).into();
        text == s.as_str()
    }) {
        return true;
    }
    // Otherwise only forward normal printable text. Bare modifiers (U+0010..0012)
    // and other control chars, DEL (U+007F), and private-use special keys
    // (U+E000..F8FF: F-keys, Insert, Menu, …) are dropped.
    text.chars().next().is_some_and(|c| {
        let u = c as u32;
        u >= 0x20 && u != 0x7f && !(0xe000..=0xf8ff).contains(&u)
    })
}

/// Translate a key event's text into a [`keybindings::KeyTok`] (the modifier-agnostic key
/// token, the native port of the renderer's normalised `e.key`). Arrows / F11 / Tab / Enter /
/// Escape map to their named tokens; every other printable key becomes a [`KeyTok::Char`]
/// (letters, digits, and symbols like `=`/`-`/`0`) lower-cased so a chord matches regardless
/// of Shift. With Ctrl held Slint reports a control char (Ctrl+A = U+0001 … Ctrl+Z = U+001A),
/// so map that back to its letter. Shared by the router and the keybindings editor's capture.
pub(crate) fn key_tok_from_text(text: &str, control: bool) -> Option<keybindings::KeyTok> {
    use keybindings::KeyTok;
    // Named keys first — these must win before the Ctrl control-char remap (e.g. Ctrl+Tab
    // arrives as U+0009 which would otherwise look like Ctrl+I).
    if is_key(text, Key::LeftArrow) {
        return Some(KeyTok::Left);
    }
    if is_key(text, Key::RightArrow) {
        return Some(KeyTok::Right);
    }
    if is_key(text, Key::UpArrow) {
        return Some(KeyTok::Up);
    }
    if is_key(text, Key::DownArrow) {
        return Some(KeyTok::Down);
    }
    if is_key(text, Key::F11) {
        return Some(KeyTok::F11);
    }
    if is_key(text, Key::Tab) {
        return Some(KeyTok::Tab);
    }
    if is_key(text, Key::Return) {
        return Some(KeyTok::Enter);
    }
    if is_key(text, Key::Escape) {
        return Some(KeyTok::Escape);
    }
    if is_key(text, Key::PageUp) {
        return Some(KeyTok::PageUp);
    }
    if is_key(text, Key::PageDown) {
        return Some(KeyTok::PageDown);
    }
    let c = text.chars().next()?;
    let u = c as u32;
    // Slint's NAMED MODIFIER keys are C0 control codepoints (key_codes.rs): Shift=U+0010,
    // Control=U+0011, Alt=U+0012, AltGr=U+0013, CapsLock=U+0014, ShiftR=U+0015,
    // ControlR=U+0016, Meta=U+0017, MetaR=U+0018. They must NEVER reach the Ctrl
    // control-char remap below: pressing the bare Shift key while Ctrl was already down
    // delivered U+0010 with ctrl+shift modifiers, which remapped to 'p' — a phantom
    // Ctrl+Shift+P that popped the command palette on every Ctrl+Shift press. Real letter
    // keys arrive as their literal character on this backend (live-traced: Ctrl+Shift+C =
    // "C"), so dropping the modifier codepoints loses nothing.
    if (0x10..=0x18).contains(&u) {
        return None;
    }
    // Remap a control codepoint back to a letter only when Ctrl is actually held (Ctrl+A =
    // U+0001 … Ctrl+Z = U+001A). The named-key checks above already consumed Tab/Enter/Esc.
    if control && (1..=26).contains(&u) {
        return Some(KeyTok::Char((b'a' + (u as u8) - 1) as char));
    }
    if c == ' ' {
        return Some(KeyTok::Space);
    }
    // On many keyboard layouts "+" is Shift+"=", so a Ctrl++ chord arrives with the literal
    // "+" text. Normalize it to "=" so it resolves to the zoom-in binding (Ctrl+=) the same as
    // the unshifted key (match_chord is also Shift-tolerant for "=").
    if c == '+' {
        return Some(KeyTok::Char('='));
    }
    let lc = c.to_ascii_lowercase();
    let lu = lc as u32;
    // Any other printable, non-control character is a Char token.
    if lu >= 0x20 && lu != 0x7f && !(0xe000..=0xf8ff).contains(&lu) {
        Some(KeyTok::Char(lc))
    } else {
        None
    }
}

fn key_tok(msg: &KeyMsg) -> Option<keybindings::KeyTok> {
    key_tok_from_text(&msg.text, msg.control)
}

/// Resolve a key event to a bound [`Command`] via the user's keymap (overrides win over
/// defaults — see [`keybindings::Keymap::match_chord`]).
pub(crate) fn route_chord(keymap: &keybindings::Keymap, msg: &KeyMsg) -> Option<Command> {
    route_chord_in(keymap, msg, false)
}

/// [`route_chord`] with the pane-selection guard: Ctrl+G / Esc (group / clear selection) match
/// ONLY while `selection_active` (2+ panes selected). Otherwise this returns `None` so the key
/// reaches the pty unchanged (0x07 / 0x1b).
pub(crate) fn route_chord_in(
    keymap: &keybindings::Keymap,
    msg: &KeyMsg,
    selection_active: bool,
) -> Option<Command> {
    let tok = key_tok(msg)?;
    keymap.match_chord_in(msg.control, msg.alt, msg.shift, tok, selection_active)
}

/// Translate a key event into a palette command while the palette overlay is open
/// (`query` is the current `state.palette_query`; the key router calls this before any
/// pty forwarding). The palette's query is **controller-owned**, not a focused Slint
/// `TextInput`: the old input grabbed focus with a one-shot `init => focus()` on the
/// freshly created overlay, which doesn't reliably land in Slint (the in-pane search box
/// hit the same thing — see widget.slint), so typed keys leaked into the shell underneath
/// and dismissing the palette could leave nothing focused (keyboard dead, Ctrl+Shift+P
/// included, until a click). Routing the keys here keeps the terminal `FocusScope` focused
/// the whole time, so the palette needs no focus hand-off in either direction.
/// `None` = swallow (no key reaches the pty while the palette is open).
pub(crate) fn palette_key(query: &str, msg: &KeyMsg) -> Option<Command> {
    if is_key(&msg.text, Key::UpArrow) {
        return Some(Command::PaletteNav(-1));
    }
    if is_key(&msg.text, Key::DownArrow) {
        return Some(Command::PaletteNav(1));
    }
    if is_key(&msg.text, Key::Return) {
        return Some(Command::PaletteActivate);
    }
    if is_key(&msg.text, Key::Escape) {
        return Some(Command::CloseOverlay);
    }
    if is_key(&msg.text, Key::Backspace) {
        let mut q = query.to_string();
        q.pop();
        return Some(Command::PaletteQuery(q));
    }
    // Modifier chords are not query text (Ctrl+Shift+… is handled before this; the rest
    // are swallowed so e.g. Ctrl+V can't dump a control char into the shell).
    if msg.control || msg.alt {
        return None;
    }
    // Ordinary printable text extends the query (same printable test as `forwardable`).
    let c = msg.text.chars().next()?;
    let u = c as u32;
    if u >= 0x20 && u != 0x7f && !(0xe000..=0xf8ff).contains(&u) {
        return Some(Command::PaletteQuery(format!("{query}{}", msg.text)));
    }
    None
}

/// Translate a FORWARDED key event from the New-goal box into a command. The goal field is a
/// real Slint `TextInput` that owns text editing (typing, Left/Right/Up/Down/Home/End cursor
/// motion, Backspace) natively; it forwards ONLY the navigation/options/submit/dismiss keys here.
/// `field` is the focused field (0 = text, 1..=4 = chips), `menu_open` whether the focused
/// field's option list is showing.
///
/// Layout: Ctrl+O reveals/hides the option chips; Tab / Shift+Tab cycle chip focus (each chip
/// auto-shows its dropdown); Cmd+H opens the goal-history list (or cycles it forward if already
/// open); ↓/↑ move an already-open list (chips apply live) but never open one themselves; Enter
/// picks a history row, else submits; Esc collapses the options/list, then closes the box; Ctrl+V
/// pastes an image attachment (or text). Left/Right/Up/Down on the bare text field never reach
/// here — the TextInput moves its cursor with them.
pub(crate) fn goal_key(field: usize, menu_open: bool, msg: &KeyMsg) -> Option<Command> {
    // Ctrl+O toggles the option chips (Slint may deliver the letter or the control char).
    if msg.control && !msg.alt && (msg.text == "o" || msg.text == "O" || msg.text == "\u{0f}") {
        return Some(Command::GoalToggleOptions);
    }
    // Ctrl+V pastes: an image on the clipboard becomes an attachment, otherwise text.
    if msg.control && !msg.alt && (msg.text == "v" || msg.text == "V" || msg.text == "\u{16}") {
        return Some(Command::GoalPasteClipboard);
    }
    // Cmd+H opens the goal-history list, or cycles it forward if already open.
    if msg.meta && !msg.control && !msg.alt && (msg.text == "h" || msg.text == "H") {
        return Some(if menu_open {
            Command::GoalMenuNav(1)
        } else {
            Command::GoalMenu(true)
        });
    }
    if is_key(&msg.text, Key::Escape) {
        return Some(if menu_open || field != 0 {
            Command::GoalCollapse
        } else {
            Command::CloseOverlay
        });
    }
    if is_key(&msg.text, Key::Tab) {
        return Some(Command::GoalNav(if msg.shift { -1 } else { 1 }));
    }
    // With a chip focused (options open), Left/Right move between the category chips. On the text
    // field they never reach here — the TextInput moves its cursor with them.
    if field != 0 {
        if is_key(&msg.text, Key::LeftArrow) {
            return Some(Command::GoalNav(-1));
        }
        if is_key(&msg.text, Key::RightArrow) {
            return Some(Command::GoalNav(1));
        }
    }
    if is_key(&msg.text, Key::DownArrow) {
        // A closed list on the bare text field (field == 0) is native caret movement — the
        // TextInput shouldn't forward it here at all, but guard anyway for a stray event.
        return if menu_open {
            Some(Command::GoalMenuNav(1))
        } else if field != 0 {
            Some(Command::GoalMenu(true))
        } else {
            None
        };
    }
    if is_key(&msg.text, Key::UpArrow) {
        return menu_open.then_some(Command::GoalMenuNav(-1));
    }
    if is_key(&msg.text, Key::Return) {
        // On a history row (text field, list open) → pick it. On a chip (options open) → confirm
        // the live-applied selection and collapse the options. On the bare text field → submit.
        return Some(if field == 0 && menu_open {
            Command::GoalMenuPick
        } else if field != 0 {
            Command::GoalCollapse
        } else {
            Command::GoalSubmit
        });
    }
    None
}

/// Whether this argv selects a command line whose whole job is to print an answer and exit —
/// the modes where a closed stdout means the reader is satisfied, not that something broke.
///
/// One predicate rather than a check at each entry point, so the SIGPIPE decision is made in a
/// single place and can be tested without spawning a process. Deliberately excludes the modes
/// that outlive their output: the session daemon, the worker, and the GUI.
fn pipeable_cli(argv: &[String]) -> bool {
    pair::wants_pair(argv)
        || devices::wants_devices(argv)
        || devices::wants_revoke(argv)
        || pane::wants_pane(argv)
}

/// Put SIGPIPE back to its default disposition, so writing to a closed pipe ends this process
/// the way it ends `cat` or `ls` — silently, with the conventional status — instead of
/// returning an error that `println!` escalates into a panic.
#[cfg(unix)]
fn restore_default_sigpipe() {
    // SAFETY: `signal(2)` with `SIG_DFL` only writes this process's disposition for one
    // signal. Called once, on the main thread, before any of these CLIs has written a byte.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// No-op off unix: there is no SIGPIPE, and a closed pipe already surfaces as an ordinary
/// write error.
#[cfg(not(unix))]
fn restore_default_sigpipe() {}

#[cfg(test)]
mod tests {
    // `hyperpanes devices | head -1` used to end in a panic and a crash dialog: Rust
    // ignores SIGPIPE, so the closed pipe came back to `println!` as an error it could only
    // panic on. The disposition is restored for the print-and-exit CLIs and nothing else —
    // the daemon in particular must keep ignoring it, since a broken socket write there is a
    // condition to handle and not a reason to take the user's terminals down.
    #[test]
    fn only_the_print_and_exit_command_lines_die_on_a_closed_pipe() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        for yes in [
            vec!["hyperpanes", "pair"],
            vec!["hyperpanes", "devices"],
            vec!["hyperpanes", "revoke", "phone"],
            vec!["hyperpanes", "pane", "list"],
            vec!["hyperpanes", "pane", "read", "--all"],
        ] {
            assert!(
                super::pipeable_cli(&argv(&yes)),
                "{yes:?} is a pipeable CLI"
            );
        }

        for no in [
            vec!["hyperpanes"],
            vec!["hyperpanes", "--session-daemon", "/tmp/salt"],
            vec!["hyperpanes", "worker", "--queue", "q"],
            vec!["hyperpanes", "--kill-daemon"],
        ] {
            assert!(
                !super::pipeable_cli(&argv(&no)),
                "{no:?} keeps SIGPIPE ignored"
            );
        }
    }

    use super::*;

    fn msg(text: &str, ctrl: bool, alt: bool, shift: bool) -> KeyMsg {
        KeyMsg {
            text: text.into(),
            control: ctrl,
            alt,
            shift,
            meta: false,
        }
    }

    fn msg_meta(text: &str) -> KeyMsg {
        KeyMsg {
            text: text.into(),
            control: false,
            alt: false,
            shift: false,
            meta: true,
        }
    }

    fn keymap() -> keybindings::Keymap {
        // No user overrides → the compiled-in defaults (Ctrl+Shift+P → palette).
        keybindings::Keymap::default_for_tests()
    }

    // ---- --session-daemon mode parsing ----

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn session_daemon_salt_parses_space_and_eq_forms() {
        assert_eq!(
            session_daemon_salt(&argv(&["hyperpanes", "--session-daemon", "/data/dir"])),
            Some("/data/dir".to_string())
        );
        assert_eq!(
            session_daemon_salt(&argv(&["hyperpanes", "--session-daemon=/data/dir"])),
            Some("/data/dir".to_string())
        );
    }

    #[test]
    fn session_daemon_salt_is_none_for_a_normal_launch() {
        assert_eq!(session_daemon_salt(&argv(&["hyperpanes"])), None);
        assert_eq!(
            session_daemon_salt(&argv(&["hyperpanes", "-c", "ls", "--cwd", "/tmp"])),
            None
        );
        // A bare flag with no following salt yields None (nothing to run a daemon for).
        assert_eq!(
            session_daemon_salt(&argv(&["hyperpanes", "--session-daemon"])),
            None
        );
    }

    // ---- --kill-daemon flag parsing (M3) ----

    #[test]
    fn kill_daemon_flag_is_detected() {
        assert!(wants_kill_daemon(&argv(&["hyperpanes", "--kill-daemon"])));
        // Tolerates other args around it.
        assert!(wants_kill_daemon(&argv(&[
            "hyperpanes",
            "--foo",
            "--kill-daemon",
            "bar"
        ])));
    }

    #[test]
    fn kill_daemon_flag_is_absent_on_a_normal_launch() {
        assert!(!wants_kill_daemon(&argv(&["hyperpanes"])));
        assert!(!wants_kill_daemon(&argv(&["hyperpanes", "-c", "ls"])));
        // Not confused by the daemon-RUN flag.
        assert!(!wants_kill_daemon(&argv(&[
            "hyperpanes",
            "--session-daemon",
            "/data"
        ])));
    }

    // ---- --help / --version classification ----

    #[test]
    fn cli_info_mode_detects_help() {
        for flag in ["--help", "-h", "help"] {
            assert_eq!(
                cli_info_mode(&argv(&["hyperpanes", flag])),
                Some(InfoMode::Help),
                "flag {flag:?} not classified as Help"
            );
        }
    }

    #[test]
    fn cli_info_mode_detects_version() {
        for flag in ["--version", "-V"] {
            assert_eq!(
                cli_info_mode(&argv(&["hyperpanes", flag])),
                Some(InfoMode::Version),
                "flag {flag:?} not classified as Version"
            );
        }
    }

    #[test]
    fn cli_info_mode_is_none_for_a_normal_launch() {
        assert_eq!(cli_info_mode(&argv(&["hyperpanes"])), None);
        assert_eq!(
            cli_info_mode(&argv(&["hyperpanes", "-c", "ls", "--cwd", "/tmp"])),
            None
        );
        assert_eq!(
            cli_info_mode(&argv(&["hyperpanes", "worker", "--queue", "q"])),
            None
        );
        assert_eq!(cli_info_mode(&argv(&["hyperpanes", "pair"])), None);
        assert_eq!(cli_info_mode(&argv(&["hyperpanes", "--kill-daemon"])), None);
        // Only argv[1] is checked, not flags/args elsewhere on the line.
        assert_eq!(
            cli_info_mode(&argv(&["hyperpanes", "-c", "echo --help"])),
            None
        );
    }

    // ---- Ctrl+Shift+P → palette, pinned at the ROUTER level (the full text→tok→chord
    // path a live key event takes), for both encodings Slint can deliver the key in.

    #[test]
    fn bare_modifier_presses_route_no_chord() {
        // Slint named modifiers are C0 codepoints (Shift=U+0010 … MetaR=U+0018). U+0010 used
        // to remap to 'p' under the Ctrl control-char rule, so pressing the bare Shift key
        // with Ctrl already down was a phantom Ctrl+Shift+P that popped the palette (live-
        // reproduced; the old test here pinned that phantom as "the control-char encoding").
        for u in 0x10u32..=0x18 {
            let text = char::from_u32(u).unwrap().to_string();
            let cmd = route_chord(&keymap(), &msg(&text, true, false, true));
            assert!(cmd.is_none(), "modifier codepoint {u:#x} routed {cmd:?}");
        }
    }

    #[test]
    fn ctrl_shift_p_opens_palette_letter_encoding() {
        // Real letter keys arrive as their literal character (live-traced: Ctrl+Shift+C =
        // "C"): shifted = "P", plain = "p".
        for text in ["P", "p"] {
            let cmd = route_chord(&keymap(), &msg(text, true, false, true));
            assert!(
                matches!(cmd, Some(Command::PaletteOpen)),
                "text {text:?} got {cmd:?}"
            );
        }
    }

    #[test]
    fn tab_cycle_chords_route_and_unbound_goto_reaches_the_pty() {
        let km = keymap();
        // Ctrl+Shift+Tab takes the ctrl+shift branch of on_key, which routes via route_chord.
        assert!(matches!(
            route_chord(&km, &msg("\t", true, false, true)),
            Some(Command::PrevTab)
        ));
        assert!(matches!(
            route_chord(&km, &msg("\t", true, false, false)),
            Some(Command::NextTab)
        ));
        for (key, want_next) in [(Key::PageDown, true), (Key::PageUp, false)] {
            let s: SharedString = key.into();
            let cmd = route_chord(&km, &msg(&s, true, false, false));
            assert!(
                matches!(
                    (&cmd, want_next),
                    (Some(Command::NextTab), true) | (Some(Command::PrevTab), false)
                ),
                "{cmd:?}"
            );
        }
        // Unbound by default → None → on_key falls through and the key reaches the pty.
        for d in ["1", "2", "9"] {
            assert!(route_chord(&km, &msg(d, true, false, false)).is_none());
        }
    }

    #[test]
    fn ctrl_p_without_shift_is_not_the_palette() {
        for text in ["P", "p"] {
            assert!(route_chord(&keymap(), &msg(text, true, false, false)).is_none());
        }
    }

    #[test]
    fn ctrl_shift_c_copies_not_palette() {
        // The chord that surfaced the phantom: Ctrl+Shift+C must copy — and the bare-Shift
        // press on the way to it (previous test) must not open the palette first.
        for text in ["C", "c"] {
            let cmd = route_chord(&keymap(), &msg(text, true, false, true));
            assert!(
                matches!(cmd, Some(Command::CopyFocused)),
                "text {text:?} got {cmd:?}"
            );
        }
    }

    // ---- palette_key: the app-side keyboard while the palette overlay is open ----

    #[test]
    fn palette_key_edits_query() {
        // Printable text appends; Backspace pops (and is a no-op edit on empty).
        assert!(matches!(
            palette_key("la", &msg("y", false, false, false)),
            Some(Command::PaletteQuery(q)) if q == "lay"
        ));
        let bs: slint::SharedString = Key::Backspace.into();
        assert!(matches!(
            palette_key("lay", &msg(bs.as_str(), false, false, false)),
            Some(Command::PaletteQuery(q)) if q == "la"
        ));
        assert!(matches!(
            palette_key("", &msg(bs.as_str(), false, false, false)),
            Some(Command::PaletteQuery(q)) if q.is_empty()
        ));
    }

    #[test]
    fn palette_key_navigates_activates_dismisses() {
        let up: slint::SharedString = Key::UpArrow.into();
        let down: slint::SharedString = Key::DownArrow.into();
        let enter: slint::SharedString = Key::Return.into();
        let esc: slint::SharedString = Key::Escape.into();
        assert!(matches!(
            palette_key("", &msg(up.as_str(), false, false, false)),
            Some(Command::PaletteNav(-1))
        ));
        assert!(matches!(
            palette_key("", &msg(down.as_str(), false, false, false)),
            Some(Command::PaletteNav(1))
        ));
        assert!(matches!(
            palette_key("", &msg(enter.as_str(), false, false, false)),
            Some(Command::PaletteActivate)
        ));
        assert!(matches!(
            palette_key("", &msg(esc.as_str(), false, false, false)),
            Some(Command::CloseOverlay)
        ));
    }

    #[test]
    fn alt_v_routes_to_paste_image_in_every_text_form() {
        // Alt+V must resolve whether the platform reports the letter lower- or upper-case.
        // (U+0016 is Slint's right-Ctrl key code, not a letter, and must never match.)
        for text in ["v", "V"] {
            assert!(
                matches!(
                    route_chord(&keymap(), &msg(text, false, true, false)),
                    Some(Command::PasteImageFocused)
                ),
                "text {text:?}"
            );
        }
        assert!(route_chord(&keymap(), &msg("\u{16}", false, true, false)).is_none());
        // Ctrl+V stays the normal paste.
        assert!(matches!(
            route_chord(&keymap(), &msg("v", true, false, false)),
            Some(Command::PasteFocused)
        ));
    }

    // ---- t28 (#96): guarded Ctrl+G (group) / Esc (clear) ----

    #[test]
    fn ctrl_g_and_esc_route_only_with_a_selection() {
        let esc: slint::SharedString = Key::Escape.into();
        // Both encodings of Ctrl+G (letter / BEL control char).
        for text in ["g", "\u{07}"] {
            assert!(
                route_chord_in(&keymap(), &msg(text, true, false, false), false).is_none(),
                "no selection: Ctrl+G ({text:?}) must reach the pty"
            );
            assert!(
                matches!(
                    route_chord_in(&keymap(), &msg(text, true, false, false), true),
                    Some(Command::GroupSelection)
                ),
                "selection: Ctrl+G ({text:?}) groups"
            );
        }
        assert!(route_chord_in(&keymap(), &msg(&esc, false, false, false), false).is_none());
        assert!(matches!(
            route_chord_in(&keymap(), &msg(&esc, false, false, false), true),
            Some(Command::ClearSelection)
        ));
        // The unguarded entry point never matches them either.
        assert!(route_chord(&keymap(), &msg("g", true, false, false)).is_none());
    }

    #[test]
    fn palette_key_swallows_chords_and_control_chars() {
        // Ctrl+V (control char 0x16) must not become query text — and must not reach the
        // pty either (the caller swallows on None).
        assert!(palette_key("q", &msg("\u{16}", true, false, false)).is_none());
        // Alt+letter is a chord, not text.
        assert!(palette_key("q", &msg("x", false, true, false)).is_none());
        // Bare modifier presses carry control/private-use text — swallowed.
        assert!(palette_key("q", &msg("\u{11}", false, false, false)).is_none());
    }

    // ---- goal_key(field, menu_open, msg): only the forwarded nav/options/submit/dismiss keys
    // (the TextInput owns text + cursor; Left/Right never reach here). ----

    #[test]
    fn goal_key_options_toggle_and_tab() {
        let tab: slint::SharedString = Key::Tab.into();
        // Ctrl+O reveals/hides the option chips (letter or control-char form).
        assert!(matches!(
            goal_key(0, false, &msg("o", true, false, false)),
            Some(Command::GoalToggleOptions)
        ));
        assert!(matches!(
            goal_key(0, false, &msg("\u{0f}", true, false, false)),
            Some(Command::GoalToggleOptions)
        ));
        // Tab / Shift+Tab move field focus (reveal-then-cycle handled in state).
        assert!(matches!(
            goal_key(0, false, &msg(tab.as_str(), false, false, false)),
            Some(Command::GoalNav(1))
        ));
        assert!(matches!(
            goal_key(1, false, &msg(tab.as_str(), false, false, true)),
            Some(Command::GoalNav(-1))
        ));
        // With a chip focused, Left/Right also move between categories; on the text field they
        // don't reach goal_key (native cursor) — so they're not nav there.
        let left: slint::SharedString = Key::LeftArrow.into();
        let right: slint::SharedString = Key::RightArrow.into();
        assert!(matches!(
            goal_key(2, false, &msg(right.as_str(), false, false, false)),
            Some(Command::GoalNav(1))
        ));
        assert!(matches!(
            goal_key(2, false, &msg(left.as_str(), false, false, false)),
            Some(Command::GoalNav(-1))
        ));
        assert!(goal_key(0, false, &msg(left.as_str(), false, false, false)).is_none());
    }

    #[test]
    fn goal_key_paste_menu_submit_dismiss() {
        let up: slint::SharedString = Key::UpArrow.into();
        let down: slint::SharedString = Key::DownArrow.into();
        let enter: slint::SharedString = Key::Return.into();
        let esc: slint::SharedString = Key::Escape.into();
        // Ctrl+V pastes (image → attachment, else text).
        assert!(matches!(
            goal_key(0, false, &msg("v", true, false, false)),
            Some(Command::GoalPasteClipboard)
        ));
        // ↓ on the bare text field with the list closed is native caret movement — goal_key
        // never opens the list itself (that's Cmd+H now); on a chip it still opens that chip's
        // list, and an already-open list navigates either way. ↑ only navigates an open list.
        assert!(goal_key(0, false, &msg(down.as_str(), false, false, false)).is_none());
        assert!(matches!(
            goal_key(2, false, &msg(down.as_str(), false, false, false)),
            Some(Command::GoalMenu(true))
        ));
        assert!(matches!(
            goal_key(1, true, &msg(down.as_str(), false, false, false)),
            Some(Command::GoalMenuNav(1))
        ));
        assert!(matches!(
            goal_key(1, true, &msg(up.as_str(), false, false, false)),
            Some(Command::GoalMenuNav(-1))
        ));
        assert!(goal_key(0, false, &msg(up.as_str(), false, false, false)).is_none());
        // Cmd+H opens the goal-history list, or cycles it forward if already open.
        assert!(matches!(
            goal_key(0, false, &msg_meta("h")),
            Some(Command::GoalMenu(true))
        ));
        assert!(matches!(
            goal_key(0, true, &msg_meta("h")),
            Some(Command::GoalMenuNav(1))
        ));
        // Plain "h" without the meta modifier is ordinary typing — the TextInput's job.
        assert!(goal_key(0, false, &msg("h", false, false, false)).is_none());
        // Enter picks a HISTORY row (text field + list open); submits everywhere else.
        assert!(matches!(
            goal_key(0, true, &msg(enter.as_str(), false, false, false)),
            Some(Command::GoalMenuPick)
        ));
        // Enter on a chip confirms the live selection and collapses the options.
        assert!(matches!(
            goal_key(2, true, &msg(enter.as_str(), false, false, false)),
            Some(Command::GoalCollapse)
        ));
        // Enter on the bare text field submits.
        assert!(matches!(
            goal_key(0, false, &msg(enter.as_str(), false, false, false)),
            Some(Command::GoalSubmit)
        ));
        // Esc collapses the options/list first (chip focused, or a list open), then closes the box.
        assert!(matches!(
            goal_key(1, true, &msg(esc.as_str(), false, false, false)),
            Some(Command::GoalCollapse)
        ));
        assert!(matches!(
            goal_key(0, false, &msg(esc.as_str(), false, false, false)),
            Some(Command::CloseOverlay)
        ));
    }

    #[test]
    fn goal_key_ignores_text_keys() {
        // Printable text + backspace are the TextInput's job — goal_key returns None for them.
        assert!(goal_key(0, false, &msg("x", false, false, false)).is_none());
        let bs: slint::SharedString = Key::Backspace.into();
        assert!(goal_key(0, false, &msg(bs.as_str(), false, false, false)).is_none());
    }
}
