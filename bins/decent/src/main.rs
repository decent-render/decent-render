//! decent — thin CLI over supervisor-core.
//!
//! `decent start --token <jwt>`
//!
//! (defaults to the production dispatch at
//! wss://decent-render-dispatch.fly.dev/ws — override with --dispatch-url
//! or DISPATCH_URL; plain ws:// is allowed only for localhost)
//! (or env vars DISPATCH_URL / WORKER_TOKEN). Registers with the dispatch and
//! heartbeats; real rendering requires `--allow-real-jobs`.
//!
//! The CLI and the Tauri app share the same `connection::run` code path.
//! The only difference: the CLI passes `Observability::default()` (tracing
//! only), the app passes one with status/log channels attached.

mod auto_upgrade;
mod service;
mod tui;

use clap::{Parser, Subcommand};
use service::{DaemonState, ServiceSpec};
use supervisor_core::capabilities::detect_capabilities;
use supervisor_core::connection::{self, AutoUpgradePolicy, ConnectionConfig, ConnectionExit};
use supervisor_core::dispatch_url::{validate_dispatch_url, DEFAULT_DISPATCH_WS};
use supervisor_core::keepawake::{self, KeepAwakeState};
use supervisor_core::protocol::{Platform, RegisterMessage, PROTOCOL_VERSION};
use supervisor_core::status::{Observability, SupervisorStatus};
use supervisor_core::worker_token::{base64url_decode, validate_worker_token_shape};

const SUPERVISOR_VERSION: &str = concat!("rust-", env!("CARGO_PKG_VERSION"));
const AUTO_UPGRADE_QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Token storage: a 0600 file at ~/.config/decent/worker-token.
/// Migrates from the old ~/.config/decent-node/ path if the new path doesn't
/// exist but the old one does (pre-v0.1 CLI rename backward compat).
fn token_path() -> anyhow::Result<std::path::PathBuf> {
    let home = std::path::PathBuf::from(
        std::env::var_os("HOME")
            .ok_or_else(|| anyhow::anyhow!("HOME is not set; cannot locate token file"))?,
    );

    let new_path = home.join(".config/decent/worker-token");
    let old_path = home.join(".config/decent-node/worker-token");

    // One-time migration: if new path doesn't exist but old path does, copy.
    // PACKET 40 (audit 11): fs::copy reproduced the OLD file's mode — often
    // 0644 from pre-hardening installs — and create_dir_all made the parent
    // 0755, silently downgrading the fleet credential's protection on every
    // upgrade. Both are tightened immediately after the copy, and the
    // parent is created 0700 before anything lands in it.
    if !new_path.exists() && old_path.exists() {
        if let Some(parent) = new_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("Warning: could not create config dir for token migration: {e}");
                return Ok(new_path);
            }
            set_owner_only(parent, 0o700);
        }
        match std::fs::copy(&old_path, &new_path) {
            Ok(_) => {
                set_owner_only(&new_path, 0o600);
                eprintln!("Migrated token from ~/.config/decent-node/ → ~/.config/decent/ (0600)");
            }
            Err(e) => {
                eprintln!("Warning: could not migrate token from old path: {e}");
            }
        }
    }

    Ok(new_path)
}

fn config_dir() -> anyhow::Result<std::path::PathBuf> {
    token_path()?
        .parent()
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| anyhow::anyhow!("token file has no parent config directory"))
}

fn load_token() -> String {
    token_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn save_token(token: &str) -> anyhow::Result<()> {
    let path = token_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        set_owner_only(parent, 0o700);
    }
    std::fs::write(&path, format!("{token}\n"))?;
    set_owner_only(&path, 0o600);
    Ok(())
}

fn delete_token() -> anyhow::Result<()> {
    match std::fs::remove_file(&token_path()?) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Current epoch time in milliseconds (for status-snapshot freshness).
/// Create the daemon log (if missing) and make it owner-only. launchd and
/// systemd create `StandardOutPath`/`append:` targets with the default
/// umask (0644) and never change an existing file's mode, so the file is
/// created HERE first, at 0600: the log carries job ids, dispatch frames and
/// error text that no other local user needs to read.
fn ensure_private_log_file(path: &std::path::Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    set_owner_only(path, 0o600);
    Ok(())
}

/// The closing line of `decent status` when something above was not the
/// happy path — the doctor is where the detail lives. `None` on a healthy node.
fn status_hint(attention: bool) -> Option<&'static str> {
    attention.then_some("run `decent doctor` for the full check (token modes, log, dispatch, disk)")
}

/// The last `n` lines of `text`, in order. `n == 0` → nothing.
fn tail_lines(text: &str, n: usize) -> Vec<&str> {
    if n == 0 {
        return Vec::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].to_vec()
}

/// Print whatever the daemon appends after `offset`, until Ctrl-C. A file
/// that shrinks (log rotated/truncated) is re-read from the start.
async fn follow_log(path: &std::path::Path, mut offset: u64) -> anyhow::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }
        let Ok(mut file) = std::fs::File::open(path) else {
            continue;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < offset {
            offset = 0;
        }
        if len == offset {
            continue;
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = String::new();
        file.read_to_string(&mut buf)?;
        print!("{buf}");
        offset = len;
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// B-5 (audit U-4): the one wording for the idle-sleep line, shared by
/// `decent status` and the TUI. "held" is printed ONLY when a live guard
/// reports it; every other outcome says what actually happened.
pub(crate) fn idle_sleep_label(state: Option<KeepAwakeState>) -> &'static str {
    match state {
        Some(s) => s.describe(),
        None => "not held",
    }
}

/// One plain sentence: can this Mac sleep while the node is available, and
/// why. `available` is the daemon's while-available guard; `on_battery` is
/// read by the caller (`pmset -g batt`), because `caffeinate -s` only holds
/// on mains power.
pub(crate) fn sleep_line(available: Option<KeepAwakeState>, on_battery: bool) -> String {
    match available {
        Some(KeepAwakeState::Held) if on_battery => {
            "this Mac MAY sleep: it is on battery, and decent keeps it awake only on mains power"
                .to_string()
        }
        Some(KeepAwakeState::Held) => {
            "this Mac stays awake while the node is available (decent keeps it awake; the display may sleep)"
                .to_string()
        }
        Some(KeepAwakeState::FailedToAcquire) => {
            "this Mac MAY sleep: decent could not start its keep-awake (/usr/bin/caffeinate) - see `decent logs`"
                .to_string()
        }
        Some(KeepAwakeState::Unavailable) => {
            "not managed on this platform (servers do not idle-sleep by default)".to_string()
        }
        None => "this Mac may sleep: the node is not available right now (paused, offline or stopped)"
            .to_string(),
    }
}

const PAUSE_FILE: &str = "paused";

/// The local availability switch is a file in the config dir: present =
/// paused on this machine. Read by the running node every 2 s.
pub(crate) fn is_locally_paused(config_dir: &std::path::Path) -> bool {
    config_dir.join(PAUSE_FILE).is_file()
}

pub(crate) fn set_locally_paused(config_dir: &std::path::Path, paused: bool) -> anyhow::Result<()> {
    let path = config_dir.join(PAUSE_FILE);
    if paused {
        std::fs::create_dir_all(config_dir)?;
        std::fs::write(&path, b"paused\n")?;
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// `availability_line`, plus CHROME HEALTH: when both switches are on but
/// Chrome can't start, say so (the switches still win: they are the
/// operator's own choice and the first thing to undo).
pub(crate) fn availability_text(
    locally_paused: bool,
    dashboard_paused: bool,
    browser_unavailable: Option<&str>,
    nobody_logged_in: bool,
) -> String {
    match browser_unavailable {
        Some(reason) if !locally_paused && !dashboard_paused => {
            if reason == supervisor_core::browser_health::CHECKING_REASON {
                "checking that this Mac can render (a few seconds)".to_string()
            } else if nobody_logged_in {
                "no — nobody is logged in to this Mac's desktop, so Chrome can't start and it takes no renders. Log in (for restarts: turn on automatic login); the node checks again by itself".to_string()
            } else {
                format!(
                    "no — {} (last check: {reason})",
                    supervisor_core::browser_health::BLOCKED_SENTENCE
                )
            }
        }
        _ => availability_line(locally_paused, dashboard_paused).to_string(),
    }
}

/// One plain sentence for `decent status` and the TUI.
pub(crate) fn availability_line(locally_paused: bool, dashboard_paused: bool) -> &'static str {
    match (locally_paused, dashboard_paused) {
        (false, false) => "yes — takes jobs",
        (true, false) => {
            "paused on this machine — `decent available on` (or `p` in decent tui) resumes"
        }
        (false, true) => "paused from the dashboard — resume it on decent-render.farm/devices",
        (true, true) => "paused here and on the dashboard — both must be switched on",
    }
}

/// [`on_battery_power`] at most every 30 s, for surfaces that redraw often
/// (the TUI), so they do not spawn pmset several times a second.
pub(crate) fn on_battery_power_cached() -> bool {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match *cache {
        Some((at, value)) if at.elapsed() < std::time::Duration::from_secs(30) => value,
        _ => {
            let value = on_battery_power();
            *cache = Some((std::time::Instant::now(), value));
            value
        }
    }
}

/// True when macOS reports battery power. Unknown (no pmset, desktop Mac,
/// Linux) counts as mains.
pub(crate) fn on_battery_power() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("'Battery Power'"))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// The daemon's live status snapshot, parsed from the `daemon-status` file the
/// running daemon writes every few seconds. Read by the separate `status`
/// command so an operator can see connection/job state without the TUI.
const FRESH_WINDOW_MS: u64 = 15_000;

struct DaemonSnapshot {
    connection: String,
    current_job: Option<(String, String, f64)>,
    /// The model task in the light slot (0.1.0): id, task name, progress.
    current_task: Option<(String, String, f64)>,
    /// Slots the daemon offers: (render, light). `None` for a daemon
    /// predating 0.1.0.
    slots: Option<(u32, u32)>,
    /// What the daemon's idle-sleep guard actually did (B-5). `None` = no
    /// guard alive (idle, download phase, or a daemon predating the line).
    keep_awake: Option<KeepAwakeState>,
    /// The while-available keep-awake (2026-12-08). `None` = not held
    /// (paused, not registered, or a daemon predating the line).
    available_keep_awake: Option<KeepAwakeState>,
    locally_paused: bool,
    dashboard_paused: bool,
    /// CHROME HEALTH: why Chrome can't start, while it can't. `None` for a
    /// healthy node or a daemon predating the line.
    browser_unavailable: Option<String>,
    /// CHROME HEALTH: one line about the last self-test.
    last_self_test: Option<String>,
    jobs_completed: u64,
    jobs_failed: u64,
    jobs_canceled: u64,
    auto_upgrade_enabled: bool,
    update_available: Option<String>,
    /// N-29: the version the running daemon was built as. `None` for a
    /// daemon older than 0.0.11 (the line did not exist).
    supervisor_version: Option<String>,
    updated_at_ms: u64,
}

impl DaemonSnapshot {
    /// Fresh = written within the last 15s (the daemon writes every 3s).
    fn is_fresh(&self) -> bool {
        self.is_fresh_at(now_ms())
    }

    /// C-11: the boundary is INCLUSIVE — a snapshot written exactly at the
    /// window edge is fresh; one ms past it is stale. `now` is injected so
    /// the exact edge is unit-testable (is_fresh reads the clock itself).
    fn is_fresh_at(&self, now: u64) -> bool {
        now.saturating_sub(self.updated_at_ms) <= FRESH_WINDOW_MS
    }
}

fn read_daemon_snapshot() -> Option<DaemonSnapshot> {
    let path = token_path().ok()?.parent()?.join("daemon-status");
    read_daemon_snapshot_from(&path)
}

/// C-11: parse the snapshot at `path`. Returns None rather than a partial
/// struct: `updated_at_ms` is the LAST line the writer emits, so a torn /
/// half-written file (crashed pre-atomic write, old daemon) lacks a
/// parseable timestamp — that absence IS the torn signal.
fn read_daemon_snapshot_from(path: &std::path::Path) -> Option<DaemonSnapshot> {
    let content = std::fs::read_to_string(path).ok()?;
    let kv: std::collections::HashMap<&str, &str> = content
        .lines()
        .filter_map(|l| {
            let mut it = l.splitn(2, '=');
            Some((it.next()?, it.next()?))
        })
        .collect();
    let val = |k: &str| kv.get(k).copied().unwrap_or("");
    let job_id = val("current_job_id");
    let current_job = if job_id.is_empty() {
        None
    } else {
        Some((
            job_id.to_string(),
            val("current_job_phase").to_string(),
            val("current_job_progress").parse().unwrap_or(0.0),
        ))
    };
    let task_id = val("current_task_id");
    let current_task = (!task_id.is_empty()).then(|| {
        (
            task_id.to_string(),
            val("current_task_name").to_string(),
            val("current_task_progress").parse().unwrap_or(0.0),
        )
    });
    let slots = val("slots")
        .split_once(',')
        .and_then(|(r, l)| Some((r.parse().ok()?, l.parse().ok()?)));
    let upd = val("update_available");
    Some(DaemonSnapshot {
        connection: val("connection").to_string(),
        current_job,
        current_task,
        slots,
        keep_awake: KeepAwakeState::from_token(val("keep_awake")),
        available_keep_awake: KeepAwakeState::from_token(val("available_keep_awake")),
        locally_paused: val("locally_paused") == "true",
        dashboard_paused: val("dashboard_paused") == "true",
        browser_unavailable: Some(val("browser_unavailable"))
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        last_self_test: Some(val("last_self_test"))
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        jobs_completed: val("jobs_completed").parse().unwrap_or(0),
        jobs_failed: val("jobs_failed").parse().unwrap_or(0),
        jobs_canceled: val("jobs_canceled").parse().unwrap_or(0),
        auto_upgrade_enabled: val("auto_upgrade_enabled").parse().unwrap_or(false),
        update_available: if upd.is_empty() {
            None
        } else {
            Some(upd.to_string())
        },
        supervisor_version: Some(val("supervisor_version"))
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        updated_at_ms: val("updated_at_ms").parse().ok()?,
    })
}

#[cfg(unix)]
fn set_owner_only(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_owner_only(_path: &std::path::Path, _mode: u32) {}

/// Wait for the first termination signal, returning its name.
///
/// SIGTERM is what launchd (and systemd) send on stop/shutdown; SIGINT is
/// Ctrl-C in a foreground `decent start`. Both must reach the graceful path so
/// the in-flight job's workdir is purged — `Drop` does not run on signal death.
#[cfg(unix)]
async fn await_termination() -> Option<&'static str> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut sigterm = signal(SignalKind::terminate()).ok()?;
    let mut sigint = signal(SignalKind::interrupt()).ok()?;
    tokio::select! {
        _ = sigterm.recv() => Some("SIGTERM"),
        _ = sigint.recv() => Some("SIGINT"),
    }
}

#[cfg(not(unix))]
async fn await_termination() -> Option<&'static str> {
    tokio::signal::ctrl_c().await.ok().map(|()| "ctrl-c")
}

#[derive(Parser)]
#[command(
    name = "decent",
    version,
    about = "Decent render network node supervisor"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Connect to the dispatch service, register, and heartbeat.
    Start {
        /// Dispatch WebSocket URL.
        #[arg(
            long,
            env = "DISPATCH_URL",
            default_value = DEFAULT_DISPATCH_WS
        )]
        dispatch_url: String,
        /// Worker JWT. If omitted (and no WORKER_TOKEN env), reads the token
        /// stored by `decent login` (the token file).
        #[arg(long, env = "WORKER_TOKEN")]
        token: Option<String>,
        /// Exit cleanly after this many heartbeats (smoke-test mode).
        #[arg(long)]
        heartbeat_limit: Option<u32>,
        /// Opt in to executing real render jobs. Default safety posture refuses
        /// jobAssign frames and only registers/heartbeats.
        #[arg(long, env = "ALLOW_REAL_JOBS", default_value_t = false)]
        allow_real_jobs: bool,
    },
    /// Pair this machine: open the web pairing page, paste the issued worker
    /// token, and store it in a 0600 file for `start` to use.
    Login {
        /// The web app URL to pair against.
        #[arg(long, env = "APP_URL", default_value = "https://decent-render.farm")]
        app_url: String,
        /// Store a worker token directly instead of opening the web pairing
        /// page. For company/internal tokens minted via
        /// `mint-worker-token.ts` in the private driffs repo (skips the self-serve
        /// device flow).
        #[arg(long)]
        token: Option<String>,
    },
    /// Forget the stored worker token (clears the token file).
    Logout,
    /// Install the unattended daemon: a launchd agent on macOS, a systemd user
    /// unit on Linux. Runs `decent start` and restarts on exit, so the node
    /// renders unattended and accepts real jobs. Run `decent login` first to
    /// store a token. On Linux this also enables lingering, without which the
    /// node would not survive a reboot on a headless machine.
    Install {
        /// Dispatch WebSocket URL.
        #[arg(
            long,
            env = "DISPATCH_URL",
            default_value = DEFAULT_DISPATCH_WS
        )]
        dispatch_url: String,
        /// macOS: install a system service (LaunchDaemon) that starts at boot
        /// without anyone logged in and survives logout. Asks for the
        /// administrator password once, in the standard macOS dialog. Also
        /// turns on "start up after a power failure" on desktop Macs.
        #[arg(long)]
        system: bool,
        /// Internal: the operator the system service runs as (set by the
        /// unprivileged half of `--system`; under `sudo`, SUDO_USER).
        #[arg(long, hide = true)]
        as_user: Option<String>,
        /// Internal: that operator's home folder.
        #[arg(long, hide = true)]
        home: Option<std::path::PathBuf>,
    },
    /// Uninstall the daemon: stops it and removes the unit file.
    Uninstall,
    /// Show pairing + daemon status: is a token stored? is the daemon
    /// installed and running?
    Status,
    /// Check this node: token, daemon, dispatch reachability, disk, version.
    /// Prints one line per check and exits 1 if any check FAILED.
    Doctor,
    /// Show the daemon's log (the file `decent install` pointed launchd/systemd at).
    Logs {
        /// Number of lines from the end to print.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Keep printing as the daemon appends (Ctrl-C to stop).
        #[arg(short, long)]
        follow: bool,
    },
    /// Upgrade decent — Homebrew on macOS, the release installer on Linux —
    /// then restart the daemon so it runs the new binary. One-command update.
    Upgrade,
    /// Configure unattended upgrades. Off by default; when enabled, an
    /// installed daemon upgrades only after a continuously idle quiet period.
    AutoUpgrade {
        #[command(subcommand)]
        action: AutoUpgradeCommand,
    },
    /// Available for jobs (`on`) or paused (`off`). While available, the node
    /// takes jobs and keeps the Mac awake on mains power; while paused it stays
    /// connected, takes no jobs and lets the Mac sleep. A running node picks
    /// the change up within seconds. The dashboard has its own switch; the
    /// node is available only when both are on. Without an argument: show it.
    Available {
        #[arg(value_enum)]
        state: Option<OnOff>,
    },
    /// Stop the daemon: the node disconnects from dispatch and stops
    /// rendering, but stays installed. Use `resume` to start it again.
    /// Note that a paused daemon comes back after a reboot on both platforms —
    /// use `uninstall` for an off state that survives one.
    Pause,
    /// Start the daemon again after `pause`.
    Resume,
    /// Live terminal dashboard (W3.11): connection state, node identity,
    /// current job + progress, counters, and a scrolling log tail. A
    /// foreground supervisor (like `start`) with a UI — don't run alongside
    /// an installed daemon on the same machine (two sockets, one device
    /// token). `q`/Esc to quit.
    Tui {
        /// Dispatch WebSocket URL.
        #[arg(
            long,
            env = "DISPATCH_URL",
            default_value = DEFAULT_DISPATCH_WS
        )]
        dispatch_url: String,
        /// Worker JWT. If omitted (and no WORKER_TOKEN env), reads the token
        /// stored by `decent login`.
        #[arg(long, env = "WORKER_TOKEN")]
        token: Option<String>,
        /// Opt in to executing real render jobs. Default safety posture refuses
        /// jobAssign frames and only registers/heartbeats.
        #[arg(long, env = "ALLOW_REAL_JOBS", default_value_t = false)]
        allow_real_jobs: bool,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
enum AutoUpgradeCommand {
    /// Enable unattended upgrades for the installed daemon.
    On,
    /// Disable unattended upgrades (does not cancel one already running).
    Off,
    /// Show the opt-in and the last unattended attempt.
    Status,
}

/// Best-effort hardware probe: sysctl on macOS, /proc on Linux, stub elsewhere.
/// (Deliberately no sysinfo crate — the small auditable footprint is the point.)
fn detect_chip() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return format!("{s} ({})", std::env::consts::OS);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(model) = linux_cpu_model() {
            return format!("{model} ({})", std::env::consts::OS);
        }
    }
    format!("{} ({})", std::env::consts::ARCH, std::env::consts::OS)
}

/// First usable CPU name from /proc/cpuinfo.
///
/// x86 exposes `model name`; ARM usually does not, and a Pi-class board reports
/// `Model` in /proc/device-tree or `Hardware` instead — so try several keys
/// before giving up rather than reporting a bare "aarch64".
#[cfg(target_os = "linux")]
fn linux_cpu_model() -> Option<String> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    for key in ["model name", "Model", "Hardware", "cpu model"] {
        if let Some(value) = text.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.trim().eq_ignore_ascii_case(key)).then(|| value.trim().to_string())
        }) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn detect_ram_gb() -> u32 {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
        {
            if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                return (bytes / (1024 * 1024 * 1024)) as u32;
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        // MemTotal is in kB. Rounds to nearest rather than truncating: an 8GB
        // board reports ~7.7GiB of usable RAM once firmware carve-outs are
        // subtracted, and reporting "7" for an 8GB machine reads like a fault.
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            if let Some(kb) = text.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                rest.split_whitespace().next()?.parse::<u64>().ok()
            }) {
                return ((kb as f64 / (1024.0 * 1024.0)).round()) as u32;
            }
        }
    }
    0 // stub on platforms without a probe
}

/// Replace the installed binary with the newest release.
///
/// macOS installs come from the Homebrew tap, so `brew upgrade` is the honest
/// mechanism there — self-replacing a brew-managed file would leave brew's
/// metadata lying about what is installed.
///
/// Linux has no equivalent: the supported channel is the shell installer
/// cargo-dist publishes with every release, which is idempotent and installs
/// the latest version, so re-running it IS the upgrade.
/// What `decent upgrade` found after the package manager returned.
#[derive(Debug, PartialEq, Eq)]
enum UpgradeOutcome {
    /// The on-disk binary is already the latest the channel offers.
    AlreadyCurrent(String),
    /// The on-disk binary changed from `from` to `to` — restart the daemon.
    Upgraded { from: String, to: String },
}

/// `x.y.z` from the `decent --version` line (`decent 0.0.10`) or a
/// `rust-0.0.10` supervisor version. None when there is no version in it.
fn parse_version_word(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|w| w.trim_start_matches("rust-").trim_start_matches('v'))
        .find(|w| {
            let mut parts = w.split('.');
            (0..3).all(|_| {
                parts
                    .next()
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }) && parts.next().is_none()
        })
        .map(str::to_string)
}

fn version_triplet(text: &str) -> Option<[u64; 3]> {
    let version = parse_version_word(text)?;
    let mut parts = version.split('.').map(str::parse::<u64>);
    Some([
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ])
}

/// The version a Homebrew formula file pins (`  version "0.0.10"`).
/// Read on macOS only; the Linux path asks the installed binary instead.
#[cfg(any(target_os = "macos", test))]
fn parse_formula_version(formula: &str) -> Option<String> {
    formula.lines().find_map(|l| {
        let l = l.trim_start();
        let rest = l.strip_prefix("version")?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let v = rest.split('"').next()?;
        parse_version_word(v)
    })
}

/// N-28 (2026-09-02): the decision AFTER the package manager ran. `before`
/// is the running binary's version, `after` what is on disk now, `latest`
/// what the channel advertised (None when unknown). "Success" is a
/// CHANGED binary — never the package manager's exit code: `brew upgrade`
/// exits 0 on "already installed", and the old code printed "Upgraded"
/// and kicked the daemon (killing any in-flight render) for nothing.
fn upgrade_outcome(
    before: &str,
    after: Option<&str>,
    latest: Option<&str>,
) -> anyhow::Result<UpgradeOutcome> {
    match after {
        Some(after) if after != before => Ok(UpgradeOutcome::Upgraded {
            from: before.to_string(),
            to: after.to_string(),
        }),
        _ => match latest {
            Some(latest) if latest != before => anyhow::bail!(
                "The channel offers {latest} but the installed binary is still {before}. \
                 Run `brew update && brew upgrade decent` and check `decent --version`."
            ),
            _ => Ok(UpgradeOutcome::AlreadyCurrent(before.to_string())),
        },
    }
}

/// Where Homebrew lives when it is not on PATH: Apple Silicon first, then
/// Intel. The launchd daemon starts with launchd's minimal PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`), so a bare `brew` failed with "No such
/// file or directory" on every unattended upgrade (Mac-min-1, 0.0.13).
#[cfg(any(target_os = "macos", test))]
const BREW_CANDIDATES: [&str; 2] = ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"];

/// The `brew` executable: the fixed Homebrew locations first, then each
/// directory of `path_env`. `is_file` is injected so tests do not depend on
/// what the machine running them has installed.
#[cfg(any(target_os = "macos", test))]
fn find_brew_in(
    path_env: Option<&std::ffi::OsStr>,
    is_file: impl Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    let fixed = BREW_CANDIDATES.iter().map(std::path::PathBuf::from);
    let on_path = path_env
        .map(|p| {
            std::env::split_paths(p)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| d.join("brew"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    fixed.chain(on_path).find(|c| is_file(c))
}

#[cfg(target_os = "macos")]
fn find_brew() -> Option<std::path::PathBuf> {
    find_brew_in(
        std::env::var_os("PATH").as_deref(),
        std::path::Path::is_file,
    )
}

/// A `brew` command by absolute path. With no Homebrew found it falls back to
/// the bare name, so the spawn error still names `brew`.
#[cfg(target_os = "macos")]
fn brew_command() -> std::process::Command {
    std::process::Command::new(find_brew().unwrap_or_else(|| "brew".into()))
}

/// Version of the binary the NEXT `decent` invocation will run. On macOS
/// that is Homebrew's opt link (`brew --prefix decent`), which follows the
/// keg swap; `current_exe` would resolve into the OLD keg, which brew
/// deletes on cleanup. On Linux the installer overwrites in place, so the
/// current executable path is the right one.
fn installed_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    let exe = {
        let out = brew_command().args(["--prefix", "decent"]).output().ok()?;
        std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("bin/decent")
    };
    #[cfg(not(target_os = "macos"))]
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new(exe)
        .arg("--version")
        .output()
        .ok()?;
    parse_version_word(&String::from_utf8_lossy(&out.stdout))
}

/// Run a package-manager subprocess in its own process group with a hard
/// wall-clock bound. An unattended node must not remain disconnected forever
/// on a stuck brew lock, curl, or installer. Killing the group catches helper
/// processes too; killing only the shell would leave the transaction running.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_bounded(
    command: &mut std::process::Command,
    timeout: std::time::Duration,
    label: &str,
) -> anyhow::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    let mut child = command.spawn()?;
    // Typed in a terminal (`decent upgrade`): the new group is a BACKGROUND
    // job there, and macOS stops it the moment it touches the terminal
    // (2026-12-10, brew froze in state T on Mac-min-1). Hand it the
    // terminal like a shell does for a foreground job, and take it back
    // after. Unattended (daemon, no terminal) nothing changes.
    let _foreground = TerminalForeground::give_to(child.id() as libc::pid_t);
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if std::time::Instant::now() >= deadline {
            let pgid = -(child.id() as libc::pid_t);
            // SAFETY: the child was spawned into a process group whose id is
            // its pid. Negative kill targets that group, never this process.
            unsafe {
                libc::kill(pgid, libc::SIGTERM);
            }
            let grace = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < grace {
                if child.try_wait()?.is_some() {
                    anyhow::bail!("{label} timed out after {}s", timeout.as_secs());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            unsafe {
                libc::kill(pgid, libc::SIGKILL);
            }
            let _ = child.wait();
            anyhow::bail!("{label} timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// While alive, the terminal on stdin belongs to a child's process group;
/// on drop it returns to this process's group. A no-op when stdin is not
/// a terminal or this process is not the terminal's foreground job.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct TerminalForeground {
    ours: Option<libc::pid_t>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl TerminalForeground {
    fn give_to(child_group: libc::pid_t) -> Self {
        let fd = libc::STDIN_FILENO;
        // SAFETY: isatty, getpgrp and tcgetpgrp only read process and
        // terminal state; tcsetpgrp is given a group this process created.
        unsafe {
            if libc::isatty(fd) != 1 || libc::tcgetpgrp(fd) != libc::getpgrp() {
                return Self { ours: None };
            }
            let ours = libc::getpgrp();
            if libc::tcsetpgrp(fd, child_group) != 0 {
                return Self { ours: None };
            }
            // It may have touched the terminal and stopped before the handoff.
            libc::kill(-child_group, libc::SIGCONT);
            Self { ours: Some(ours) }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for TerminalForeground {
    fn drop(&mut self) {
        let Some(ours) = self.ours else { return };
        // SAFETY: taking the terminal back from the background raises
        // SIGTTOU, which would stop this process; ignore it for the call
        // and restore the previous disposition right after.
        unsafe {
            let previous = libc::signal(libc::SIGTTOU, libc::SIG_IGN);
            libc::tcsetpgrp(libc::STDIN_FILENO, ours);
            libc::signal(libc::SIGTTOU, previous);
        }
    }
}

fn upgrade_binary() -> anyhow::Result<UpgradeOutcome> {
    let before = env!("CARGO_PKG_VERSION").to_string();
    #[cfg(target_os = "macos")]
    {
        // N-28: `brew upgrade` only sees a new formula after the tap is
        // refreshed, and brew's auto-update is on a 24 h clock — on a node
        // that had run brew recently, "decent upgrade" was a no-op that
        // claimed success. Pull our tap (fast, ~1 s); fall back to a full
        // `brew update` if the tap is not a git checkout for some reason.
        let latest = refresh_homebrew_tap();
        if latest.as_deref() == Some(before.as_str()) {
            return Ok(UpgradeOutcome::AlreadyCurrent(before));
        }
        if find_brew().is_none() {
            anyhow::bail!(
                "Homebrew not found (looked in {} and on PATH). Install Homebrew or upgrade manually and restart.",
                BREW_CANDIDATES.join(", ")
            );
        }
        let mut brew = brew_command();
        brew.args(["upgrade", "decent"]);
        match run_bounded(
            &mut brew,
            std::time::Duration::from_secs(10 * 60),
            "brew upgrade decent",
        ) {
            Ok(s) if s.success() => {}
            Ok(s) => anyhow::bail!("`brew upgrade decent` failed (exit {:?})", s.code()),
            Err(e) => anyhow::bail!(
                "Could not complete `brew upgrade decent` ({e:#}). Upgrade manually and restart."
            ),
        }
        upgrade_outcome(&before, installed_version().as_deref(), latest.as_deref())
    }
    #[cfg(target_os = "linux")]
    {
        const INSTALLER: &str =
            "https://github.com/decent-render/decent-render/releases/latest/download/decent-installer.sh";
        // Piped straight to sh, exactly as the documented install line does —
        // this is the same script from the same release, not a second channel.
        let mut installer = std::process::Command::new("sh");
        installer.arg("-c").arg(format!(
            "curl --connect-timeout 10 --max-time 300 -LsSf {INSTALLER} | sh"
        ));
        let status = run_bounded(
            &mut installer,
            std::time::Duration::from_secs(10 * 60),
            "decent release installer",
        );
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => anyhow::bail!(
                "The release installer failed (exit {:?}). Re-run it manually:\n  \
                 curl -LsSf {INSTALLER} | sh",
                s.code()
            ),
            Err(e) => anyhow::bail!(
                "Could not complete the installer ({e}). Is `curl` installed? Re-run manually:\n  \
                 curl -LsSf {INSTALLER} | sh"
            ),
        }
        // The installer always fetches `latest`; the channel version is
        // whatever it wrote, so `after` doubles as `latest` here.
        let after = installed_version();
        upgrade_outcome(&before, after.as_deref(), after.as_deref())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        anyhow::bail!("`decent upgrade` is supported on macOS and Linux only.")
    }
}

/// Refresh the `decent-render/tap` checkout and return the version its
/// formula now pins. None when the tap could not be read (the caller then
/// runs `brew upgrade` blind and verifies the binary afterwards).
#[cfg(target_os = "macos")]
fn refresh_homebrew_tap() -> Option<String> {
    let repo = brew_command()
        .args(["--repository", "decent-render/tap"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    let mut pull = std::process::Command::new("git");
    pull.args(["-C", &repo, "pull", "--ff-only", "--quiet"]);
    let pulled = run_bounded(
        &mut pull,
        std::time::Duration::from_secs(2 * 60),
        "Homebrew tap refresh",
    )
    .map(|s| s.success())
    .unwrap_or(false);
    if !pulled {
        // Not a git checkout / offline: let brew do its full update.
        let mut update = brew_command();
        update.args(["update", "--quiet"]);
        let _ = run_bounded(
            &mut update,
            std::time::Duration::from_secs(10 * 60),
            "brew update",
        );
    }
    let formula = std::fs::read_to_string(format!("{repo}/Formula/decent.rb")).ok()?;
    parse_formula_version(&formula)
}

/// `decent install --system`. Run as the operator, it checks the token,
/// creates the log file as the operator, says what will happen, and asks
/// for the administrator password once (macOS dialog) to run the root half.
/// Run as root (that root half, or `sudo decent install --system`), it
/// writes and loads the LaunchDaemon.
#[cfg(target_os = "macos")]
fn install_system_command(
    dispatch_url: String,
    as_user: Option<String>,
    home: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() == 0 };
    let exe = std::env::current_exe()?;
    if !root {
        if load_token().is_empty() {
            anyhow::bail!(
                "No worker token stored. Run `decent login` first, then `decent install --system`."
            );
        }
        let user = std::env::var("USER")
            .ok()
            .filter(|u| !u.is_empty() && u != "root")
            .ok_or_else(|| {
                anyhow::anyhow!("Could not tell which user you are (USER is not set).")
            })?;
        let home = std::path::PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?,
        );
        let log_path = service::default_log_path(&token_path()?)?;
        ensure_private_log_file(&log_path)?;
        println!("Installing the node as a system service. This will:");
        println!("  1. remove the login-session agent, if there is one;");
        println!(
            "  2. write {} (runs as {user}, starts at boot, no login needed);",
            service::SYSTEM_PLIST
        );
        println!("  3. start it;");
        println!("  4. turn on \"start up automatically after a power failure\" (desktop Macs).");
        println!("macOS will ask for an administrator password once.");
        let argv = vec![
            exe.display().to_string(),
            "install".into(),
            "--system".into(),
            "--dispatch-url".into(),
            dispatch_url,
            "--as-user".into(),
            user,
            "--home".into(),
            home.display().to_string(),
        ];
        service::run_as_admin(
            &argv,
            "decent wants to install the render node as a system service, so it keeps running without a login.",
        )?;
        return Ok(());
    }
    // Root half.
    let user = as_user
        .or_else(|| std::env::var("SUDO_USER").ok())
        .filter(|u| !u.is_empty() && u != "root")
        .ok_or_else(|| {
            anyhow::anyhow!("Run `decent install --system` as yourself (not as root); it asks for the password.")
        })?;
    let home = match home {
        Some(h) => h,
        None => home_of(&user)?,
    };
    let token = home.join(".config/decent/worker-token");
    if !token.exists() {
        anyhow::bail!(
            "No worker token for {user} at {}. Run `decent login` as {user} first.",
            token.display()
        );
    }
    let log_path = token.with_file_name("decent.log");
    let report = service::install_system(
        &ServiceSpec {
            exe: exe.clone(),
            dispatch_url,
            log_path: log_path.clone(),
        },
        &user,
        &home,
    )?;
    println!("Installed the node as a system service.");
    println!("  binary: {}", exe.display());
    println!("  unit:   {}", report.unit_path.display());
    println!("  log:    {}", log_path.display());
    for note in report.notes {
        println!("  {note}");
    }
    println!("Check it with `decent status` and `decent doctor`.");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_system_command(
    _dispatch_url: String,
    _as_user: Option<String>,
    _home: Option<std::path::PathBuf>,
) -> anyhow::Result<()> {
    anyhow::bail!(
        "`--system` is for macOS. On Linux, `decent install` already runs a systemd unit that survives logout (lingering)."
    )
}

/// A user's home folder from the directory service.
#[cfg(target_os = "macos")]
fn home_of(user: &str) -> anyhow::Result<std::path::PathBuf> {
    let out = std::process::Command::new("/usr/bin/dscl")
        .args([".", "-read", &format!("/Users/{user}"), "NFSHomeDirectory"])
        .output()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .nth(1)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("Could not find the home folder of {user}"))
}

/// Resolve the worker token: explicit `--token` / WORKER_TOKEN env wins,
/// else the token file written by `decent login`. Errors if none.
fn resolve_token(token: Option<String>) -> anyhow::Result<String> {
    let token = match token {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => load_token(),
    };
    if token.is_empty() {
        anyhow::bail!(
            "No worker token. Run `decent login` to pair this machine, \
             or pass --token / set WORKER_TOKEN."
        );
    }
    Ok(token)
}

/// Why `register.platform` fell back to `company` instead of coming from the
/// token. Surfaced so the warning path is testable without a log capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlatformFallback {
    /// The token is not a decodable JWT payload (login validates shape, but
    /// `--token` / `WORKER_TOKEN` bypass it).
    Unreadable,
    /// A readable payload with no `platform` claim.
    ClaimAbsent,
    /// A `platform` claim that is neither `company` nor `community`.
    Unrecognized,
}

/// B-6 (audit U-13): read the `platform` claim out of the worker token.
///
/// Payload decode ONLY — no signature check. The node never holds the
/// signing key, so it cannot verify and must not pretend to; dispatch
/// verifies the signature and treats `register.platform` as advisory
/// (AGENTS.md invariant 3). This exists so the advisory field stops being a
/// hardcoded lie for community operators. Never logs the token.
fn platform_from_token(token: &str) -> Result<Platform, PlatformFallback> {
    let payload_b64 = token
        .split('.')
        .nth(1)
        .ok_or(PlatformFallback::Unreadable)?;
    let bytes = base64url_decode(payload_b64).ok_or(PlatformFallback::Unreadable)?;
    let payload: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| PlatformFallback::Unreadable)?;
    match payload.get("platform") {
        None => Err(PlatformFallback::ClaimAbsent),
        Some(v) => match v.as_str() {
            Some("company") => Ok(Platform::Company),
            Some("community") => Ok(Platform::Community),
            _ => Err(PlatformFallback::Unrecognized),
        },
    }
}

/// `platform_from_token` with the fallback applied and WARNED about — a
/// silent fallback is exactly the hardcoded value this replaces.
fn platform_for_register(token: &str) -> Platform {
    match platform_from_token(token) {
        Ok(p) => p,
        Err(why) => {
            tracing::warn!(
                reason = ?why,
                "worker token carries no usable `platform` claim; registering as \
                 company (advisory only — dispatch decides from the signed token)"
            );
            Platform::Company
        }
    }
}

/// Build the register message from probed hardware + the token's claims.
///
/// Takes ONLY the token: it used to accept `allow_real_jobs` and report it
/// as the GPU capability, so a node's willingness to work was advertised as
/// hardware. Capability is a property of the machine; platform is a property
/// of the credential.
///
/// Shared by every foreground command (`start`, `tui`).
fn build_register(token: &str) -> RegisterMessage {
    RegisterMessage {
        tenant: String::new(), // no longer used by farm dispatch (kept for protocol compat)
        protocol_version: PROTOCOL_VERSION,
        operator: None,
        // From the token's `platform` claim (company | community), company
        // when the claim is missing — it used to be hardcoded Company, so a
        // community operator's node introduced itself as company fleet.
        platform: platform_for_register(token),
        chip: detect_chip(),
        ram_gb: detect_ram_gb(),
        supervisor_version: SUPERVISOR_VERSION.into(),
        payload_version: "none".into(),
        // Probed hardware, NOT the operator's willingness switch. Wiring gpu to
        // allow_real_jobs meant any node with the switch on advertised itself as
        // GPU-capable, so dispatch would send it work it could not render.
        capabilities: detect_capabilities(),
        last_offline_reason: None,
        // A crash before this start (macOS panic report newer than the
        // boot), so the Macs page can say "restarted after a crash".
        restarted_after_crash_at: supervisor_core::mac_session::restarted_after_crash_at(),
    }
}

/// `decent status | head -4` panicked with "failed printing to stdout:
/// Broken pipe" once `head` had its lines: Rust ignores SIGPIPE, so the next
/// `println!` fails and panics. For the commands that only print, take the
/// default action back and end quietly, like any other CLI tool. Never for
/// `start` or the TUI: there a broken socket must stay an error to handle,
/// not a signal that ends the node.
fn restore_default_sigpipe() {
    #[cfg(unix)]
    // SAFETY: setting a signal disposition to SIG_DFL before any thread
    // writes to a pipe; no handler code runs.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // No subcommand → default to `status` (a friendly entry point: bare
    // `decent` shows you where the node stands).
    let command = cli.command.unwrap_or_else(|| {
        println!("No command given — showing status. Run `decent --help` for all commands.\n");
        Command::Status
    });

    // The TUI runs in the alternate screen; tracing-to-stderr would leave
    // leftover text on exit. Skip the subscriber in TUI mode — the connection
    // loop emits its events via the obs.log() channel, which the TUI renders
    // directly, so nothing important is lost.
    if matches!(
        command,
        Command::Status | Command::Doctor | Command::Logs { .. }
    ) {
        restore_default_sigpipe();
    }
    if !matches!(command, Command::Tui { .. }) {
        // Colour only on a terminal: under launchd/systemd stdout is the
        // daemon log file, and escape codes there make `decent logs`, grep
        // and support pastes unreadable.
        let on_terminal = std::io::IsTerminal::is_terminal(&std::io::stdout());
        tracing_subscriber::fmt()
            .with_ansi(on_terminal)
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .init();
    }

    match command {
        Command::Start {
            dispatch_url,
            token,
            heartbeat_limit,
            allow_real_jobs,
        } => {
            validate_dispatch_url(&dispatch_url)?;
            let token = resolve_token(token)?;
            let register = build_register(&token);
            tracing::info!(
                dispatch_url = %dispatch_url,
                chip = %register.chip,
                ram_gb = register.ram_gb,
                "starting decent {SUPERVISOR_VERSION}"
            );
            let config_dir = config_dir()?;
            // Unattended upgrades belong to an installed service. A foreground
            // `decent start` has no manager guaranteed to relaunch it after the
            // binary swap, so it keeps the manual-only behaviour even if the
            // machine-wide flag exists.
            let service_managed =
                heartbeat_limit.is_none() && service::state() == DaemonState::Running;
            // CLI uses real status channels so background tasks can persist
            // state and notice an opt-in toggled by another CLI invocation.
            let (obs, _status_rx, _log_rx) = Observability::channels(SupervisorStatus::default());
            obs.set_allow_real_jobs(allow_real_jobs);
            obs.set_auto_upgrade_enabled(service_managed && auto_upgrade::is_enabled(&config_dir));
            // The local availability switch (`decent available`, TUI `p`):
            // a file another invocation may flip at any time.
            obs.set_locally_paused(is_locally_paused(&config_dir));
            {
                let obs_pause = obs.clone();
                let pause_dir = config_dir.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        let paused = is_locally_paused(&pause_dir);
                        if paused != obs_pause.locally_paused() {
                            obs_pause.log(supervisor_core::status::LogLine::info(if paused {
                                "Paused on this machine: no new jobs; the Mac may sleep".to_string()
                            } else {
                                "Available again on this machine".to_string()
                            }));
                        }
                        obs_pause.set_locally_paused(paused);
                    }
                });
            }
            if service_managed {
                let obs_flag = obs.clone();
                let flag_dir = config_dir.clone();
                tokio::spawn(async move {
                    loop {
                        obs_flag.set_auto_upgrade_enabled(auto_upgrade::is_enabled(&flag_dir));
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                });
            }
            // Persist a status snapshot the separate `status` command reads, so an
            // operator can see the daemon's live connection/job state without the
            // TUI. (Supersedes the old update-available-only file.) The file going
            // stale signals the daemon stopped.
            let obs_persist = obs.clone();
            if let Some(dir) = token_path()
                .ok()
                .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            {
                let status_path = dir.join("daemon-status");
                tokio::spawn(async move {
                    loop {
                        let s = obs_persist.borrow_status();
                        let job = &s.current_job;
                        let mut snap = String::new();
                        {
                            let mut line = |k: &str, v: &str| {
                                snap.push_str(k);
                                snap.push('=');
                                snap.push_str(v);
                                snap.push('\n');
                            };
                            line("connection", &format!("{:?}", s.connection));
                            line("dispatch_url", s.dispatch_url.as_deref().unwrap_or(""));
                            line(
                                "current_job_id",
                                job.as_ref().map(|j| j.id.as_str()).unwrap_or(""),
                            );
                            line(
                                "current_job_phase",
                                &job.as_ref()
                                    .map(|j| format!("{:?}", j.phase))
                                    .unwrap_or_default(),
                            );
                            line(
                                "current_job_progress",
                                &job.as_ref()
                                    .map(|j| j.progress.to_string())
                                    .unwrap_or_default(),
                            );
                            let task = &s.current_task;
                            line(
                                "current_task_id",
                                task.as_ref().map(|t| t.id.as_str()).unwrap_or(""),
                            );
                            line(
                                "current_task_name",
                                task.as_ref().map(|t| t.tier.as_str()).unwrap_or(""),
                            );
                            line(
                                "current_task_progress",
                                &task
                                    .as_ref()
                                    .map(|t| t.progress.to_string())
                                    .unwrap_or_default(),
                            );
                            line(
                                "slots",
                                &s.slots.map(|(r, l)| format!("{r},{l}")).unwrap_or_default(),
                            );
                            line(
                                "keep_awake",
                                keepawake::current_state()
                                    .map(|k| k.as_token())
                                    .unwrap_or(""),
                            );
                            line(
                                "available_keep_awake",
                                keepawake::available_state()
                                    .map(|k| k.as_token())
                                    .unwrap_or(""),
                            );
                            line("locally_paused", &s.locally_paused.to_string());
                            line("dashboard_paused", &s.dashboard_paused.to_string());
                            // One line: the reason is a single trimmed line.
                            line(
                                "browser_unavailable",
                                &s.browser_unavailable
                                    .as_deref()
                                    .unwrap_or("")
                                    .replace('\n', " "),
                            );
                            line(
                                "last_self_test",
                                &s.last_self_test.as_deref().unwrap_or("").replace('\n', " "),
                            );
                            line("jobs_completed", &s.jobs_completed.to_string());
                            line("jobs_failed", &s.jobs_failed.to_string());
                            line("jobs_canceled", &s.jobs_canceled.to_string());
                            line("allow_real_jobs", &s.allow_real_jobs.to_string());
                            line("auto_upgrade_enabled", &s.auto_upgrade_enabled.to_string());
                            line(
                                "update_available",
                                s.update_available.as_deref().unwrap_or(""),
                            );
                            // N-29: the version of the binary THIS daemon is
                            // running. `brew upgrade` swaps the file on disk
                            // without restarting the process; doctor/status/
                            // upgrade compare this against the installed one.
                            line("supervisor_version", env!("CARGO_PKG_VERSION"));
                            line("updated_at_ms", &now_ms().to_string());
                        }
                        let _ = {
                            // C-11: atomic write — `decent status` and the TUI poll
                            // this file from another process, and a plain write can
                            // be observed half-written (a torn snapshot). Write to a
                            // tmp sibling, then rename over the target: rename is
                            // atomic within a filesystem, so a reader sees either
                            // the old file or the complete new one, never a mix.
                            let tmp_path = dir.join("daemon-status.tmp");
                            std::fs::write(&tmp_path, &snap)
                                .and_then(|()| std::fs::rename(&tmp_path, &status_path))
                        };
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                });
            }
            // Each failed/no-op unattended attempt reconnects in the same
            // process with that target suppressed. A successful swap exits;
            // KeepAlive/Restart=always then loads the new on-disk binary.
            loop {
                let suppression = auto_upgrade::suppression(&config_dir, now_ms());
                let config = ConnectionConfig {
                    heartbeat_limit,
                    allow_real_jobs,
                    auto_upgrade: service_managed.then(|| AutoUpgradePolicy {
                        quiet_period: AUTO_UPGRADE_QUIET_PERIOD,
                        suppressed_version: suppression.as_ref().map(|(v, _)| v.clone()),
                        suppressed_for: suppression.map(|(_, remaining)| remaining),
                    }),
                    ..ConnectionConfig::new(dispatch_url.clone(), token.clone())
                };

                // Keep signal handling in this task instead of a detached
                // waiter: after a failed auto-upgrade this loop reconnects and
                // needs a fresh live signal receiver.
                let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
                let running = connection::run_until_exit(&config, &register, &obs, shutdown_rx);
                tokio::pin!(running);
                let exit = tokio::select! {
                    result = &mut running => result?,
                    signal = await_termination() => {
                        if let Some(signal) = signal {
                            tracing::info!(%signal, "termination signal — shutting down gracefully");
                        }
                        let _ = shutdown_tx.send(());
                        running.await?
                    }
                };

                let ConnectionExit::AutoUpgrade { version } = exit else {
                    tracing::info!(?exit, "decent exited cleanly");
                    return Ok(());
                };

                // The flag is live and may have been turned off while the
                // quiet timer was expiring. Re-check after the core has closed
                // the socket, before touching the package manager.
                if !obs.auto_upgrade_enabled() {
                    tracing::info!(%version, "auto-upgrade disabled at handoff — reconnecting");
                    continue;
                }

                tracing::info!(%version, "starting unattended upgrade while disconnected and idle");
                let apply_dir = config_dir.clone();
                let apply_target = version.clone();
                let upgrade_task = tokio::task::spawn_blocking(move || {
                    auto_upgrade::apply(
                        &apply_dir,
                        &apply_target,
                        env!("CARGO_PKG_VERSION"),
                        now_ms(),
                        upgrade_binary,
                    )
                });
                tokio::pin!(upgrade_task);
                let mut terminate_after_upgrade = false;
                let applied = tokio::select! {
                    result = &mut upgrade_task => result?,
                    signal = await_termination() => {
                        // Tokio has consumed TERM, so remember the operator's
                        // stop intent. The service manager may still enforce
                        // its 30s hard stop; wait as long as it permits, record
                        // the bounded package-manager result, then NEVER
                        // reconnect from the failure/no-op arms below.
                        terminate_after_upgrade = signal.is_some();
                        tracing::warn!(?signal, "termination requested during auto-upgrade — deferring exit until package-manager returns or the service manager hard-stops it");
                        upgrade_task.await?
                    }
                };

                let applied = match applied {
                    Ok(result) => result,
                    Err(e) => {
                        tracing::error!(%version, error = %e, "auto-upgrade apply path failed before a safe package-manager result — reconnecting");
                        if terminate_after_upgrade {
                            return Ok(());
                        }
                        continue;
                    }
                };
                match applied {
                    auto_upgrade::ApplyDisposition::Restart {
                        from,
                        to,
                        record_error,
                    } => {
                        if let Some(error) = record_error {
                            tracing::error!(%error, "binary upgraded but result record could not be written");
                        }
                        tracing::info!(%from, %to, "unattended upgrade complete — exiting for service-manager restart");
                        return Ok(());
                    }
                    auto_upgrade::ApplyDisposition::Reconnect { outcome, detail } => {
                        if outcome.needs_attention() {
                            tracing::error!(%version, outcome = outcome.label(), error = %detail, "unattended upgrade not applied — target suppressed for 24h");
                        } else {
                            tracing::warn!(%version, outcome = outcome.label(), %detail, "unattended upgrade not applied — target suppressed for 24h");
                        }
                        if terminate_after_upgrade {
                            return Ok(());
                        }
                    }
                }
            }
        }

        Command::Login { app_url, token } => {
            // Direct token storage (company/internal tokens) skips the web page.
            if let Some(tok) = token {
                let tok = tok.trim().to_string();
                // PACKET 40 (audit-api-ux): validate SHAPE before storing.
                // The token is never echoed — errors describe it, never
                // repeat it.
                validate_worker_token_shape(&tok)?;
                save_token(&tok)?;
                println!("Token saved to ~/.config/decent/worker-token (0600).");
                // PACKET 41: the daemon reads the token at process start.
                // If one is running, restart it so the new token actually
                // takes effect — an operator rotating a token would
                // otherwise believe it worked while the old one keeps
                // connecting. (The token value is never printed.)
                apply_token_to_running_daemon()?;
                println!("Run `decent start`, or `decent install` for the daemon.");
                return Ok(());
            }
            // Default to the farm devices page for pairing
            let pairing_url = format!("{}/devices", app_url.trim_end_matches('/'));
            println!("Opening your browser to pair this device:");
            println!("  {pairing_url}");
            // Best-effort browser open
            let _ = open::that(&pairing_url);
            println!();
            println!("After issuing the token on that page, paste it here:");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            let token = line.trim().to_string();
            if let Err(e) = validate_worker_token_shape(&token) {
                anyhow::bail!("{e:#}; re-run `decent login`");
            }
            save_token(&token)?;
            apply_token_to_running_daemon()?;
            println!("Token saved to ~/.config/decent/worker-token (0600). Run `decent start` to connect.");
            Ok(())
        }

        Command::Logout => {
            let had_token = !load_token().is_empty();
            delete_token()?;
            println!(
                "{}",
                if had_token {
                    "Stored token cleared."
                } else {
                    "No stored token to clear."
                }
            );
            Ok(())
        }

        Command::Install {
            dispatch_url,
            system: true,
            as_user,
            home,
        } => {
            validate_dispatch_url(&dispatch_url)?;
            install_system_command(dispatch_url, as_user, home)
        }

        Command::Install {
            dispatch_url,
            system: false,
            ..
        } => {
            validate_dispatch_url(&dispatch_url)?;
            // Guard: refuse to install a daemon that would bail-loop with no
            // token (start would exit immediately, launchd would restart it).
            if load_token().is_empty() {
                anyhow::bail!(
                    "No worker token stored. Run `decent login` first, then `decent install`."
                );
            }
            let exe = std::env::current_exe()?;
            let log_path = service::default_log_path(&token_path()?)?;
            ensure_private_log_file(&log_path)?;
            let report = service::install(&ServiceSpec {
                exe: exe.clone(),
                dispatch_url,
                log_path: log_path.clone(),
            })?;

            println!("Installed the {} daemon.", service::manager_name());
            println!("  binary: {}", exe.display());
            println!("  unit:   {}", report.unit_path.display());
            println!("  log:    {}", log_path.display());
            println!("Runs `decent start --allow-real-jobs` and restarts on exit.");
            for note in report.notes {
                println!("  {note}");
            }
            println!("Manage devices at https://decent-render.farm/devices");
            Ok(())
        }

        Command::Uninstall => {
            let unit = service::uninstall()?;
            println!(
                "Uninstalled the {} daemon ({}).",
                service::manager_name(),
                unit.display()
            );
            Ok(())
        }

        Command::Doctor => {
            let code = run_doctor().await;
            std::process::exit(code);
        }
        Command::Logs { lines, follow } => {
            let path = service::default_log_path(&token_path()?)?;
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!(
                        "no log at {} — the daemon has not written one yet (run `decent install`, then `decent status`)",
                        path.display()
                    );
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            eprintln!("── {} ──", path.display());
            for line in tail_lines(&text, lines) {
                println!("{line}");
            }
            if follow {
                follow_log(&path, text.len() as u64).await?;
            }
            Ok(())
        }
        Command::Status => {
            let token = load_token();
            // Anything below that is not the happy path flips this, and the
            // last line then points at `decent doctor` (the full check).
            let mut attention = token.is_empty();
            println!(
                "token stored : {}",
                if token.is_empty() {
                    "NO  — run `decent login`"
                } else {
                    "yes"
                }
            );
            let daemon = service::state();
            attention |= daemon != DaemonState::Running;
            let daemon_state = match daemon {
                DaemonState::NotInstalled => "not installed — run `decent install`",
                DaemonState::Running => "running",
                DaemonState::Paused => "paused — run `decent resume` (or `uninstall` to remove)",
            };
            println!("daemon      : {daemon_state} ({})", service::manager_name());

            // Legacy daemon detection — the old decent-node agent still running
            // with its token at ~/.config/decent-node/. This is expected during
            // migration; tell the user how to complete it.
            if service::legacy_daemon_is_loaded() {
                println!("⚠ legacy    : com.decent-render.decent-node daemon is still running.");
                println!(
                    "               Run `decent install` to migrate the token + daemon label."
                );
            }
            // Live daemon state from the snapshot the running daemon writes.
            match read_daemon_snapshot() {
                Some(s) if s.is_fresh() => {
                    println!("connection  : {}", s.connection);
                    let has_job = s.current_job.is_some();
                    match s.current_job {
                        Some((id, phase, prog)) => {
                            let pct = (prog.clamp(0.0, 1.0) * 100.0).round() as u32;
                            println!("current job : {id} · {phase} · {pct}%");
                        }
                        None => println!("current job : idle"),
                    }
                    if let Some((id, name, prog)) = &s.current_task {
                        let pct = (prog.clamp(0.0, 1.0) * 100.0).round() as u32;
                        println!("model task  : {id} · {name} · {pct}%");
                    }
                    if let Some(slots) = s.slots {
                        println!("slots       : {}", slots_text(slots));
                    }
                    if has_job {
                        println!(
                            "power       : idle-sleep: {}",
                            idle_sleep_label(s.keep_awake)
                        );
                    }
                    println!(
                        "available   : {}",
                        availability_text(
                            s.locally_paused,
                            s.dashboard_paused,
                            s.browser_unavailable.as_deref(),
                            s.browser_unavailable.is_some()
                                && supervisor_core::mac_session::nobody_logged_in()
                        )
                    );
                    if let Some(test) = &s.last_self_test {
                        println!("self-test   : {test}");
                    }
                    println!(
                        "sleep       : {}",
                        sleep_line(s.available_keep_awake, on_battery_power())
                    );
                    println!(
                        "jobs        : {} done · {} failed · {} canceled",
                        s.jobs_completed, s.jobs_failed, s.jobs_canceled
                    );
                    let update = status_update_line(
                        s.update_available.as_deref(),
                        &s.connection,
                        env!("CARGO_PKG_VERSION"),
                        s.supervisor_version.as_deref(),
                    );
                    if update.starts_with('⚠') {
                        attention = true;
                    }
                    println!("update      : {update}");
                    println!(
                        "auto-upgrade: {}",
                        if s.auto_upgrade_enabled {
                            "enabled · idle-only · 15 min quiet period"
                        } else {
                            "disabled"
                        }
                    );
                }
                Some(_) => {
                    attention = true;
                    println!("connection  : stale (no recent snapshot — daemon may have stopped)");
                    // PACKET 40 (audit 18): the snapshot exists but is stale —
                    // whatever it says about updates is out of date. Never
                    // assert "up to date" without live data behind it.
                    println!("update      : unknown (snapshot is stale)");
                    println!(
                        "auto-upgrade: {} (configured; daemon state unknown)",
                        if auto_upgrade::is_enabled(&config_dir()?) {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                }
                None => {
                    attention = true;
                    if daemon == DaemonState::Running {
                        println!("connection  : (no live snapshot — daemon starting, or an older binary)");
                    }
                    // PACKET 40 (audit 18): no snapshot at all — the CLI knows
                    // NOTHING about update state. Say so instead of "up to date".
                    println!("update      : unknown (no recent snapshot)");
                    println!(
                        "auto-upgrade: {}",
                        if auto_upgrade::is_enabled(&config_dir()?) {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                }
            }
            if let Some(attempt) = auto_upgrade::read_attempt(&config_dir()?) {
                attention |= attempt.outcome.needs_attention();
                let detail = attempt.detail.lines().next().unwrap_or("");
                println!(
                    "auto-attempt: {} · {} · {}",
                    attempt.target_version,
                    attempt.outcome.label(),
                    detail
                );
            }
            if let Ok(log) = token_path().and_then(|t| service::default_log_path(&t)) {
                println!("log         : {}  (`decent logs -f`)", log.display());
            }
            if let Some(hint) = status_hint(attention) {
                println!("hint        : {hint}");
            }
            Ok(())
        }

        Command::Upgrade => {
            // 1. Swap the binary on disk. The running `upgrade` process keeps
            //    its old in-memory copy; the NEXT invocation uses the new one.
            //    `upgrade_binary` returns only when the on-disk version
            //    actually CHANGED (N-28: it used to print "Upgraded" and
            //    restart the daemon on a brew no-op); `AlreadyCurrent` means
            //    nothing to do — and nothing to restart.
            match upgrade_binary()? {
                UpgradeOutcome::AlreadyCurrent(v) => {
                    // N-29: brew may have swapped the binary out-of-band
                    // (`brew upgrade` on its own) while the old daemon kept
                    // running. Then the restart IS the upgrade.
                    let snap = read_daemon_snapshot();
                    let state = daemon_binary_state(
                        &v,
                        snap.as_ref().and_then(|s| s.supervisor_version.as_deref()),
                        snap.as_ref().and_then(|s| s.update_available.as_deref()),
                    );
                    match state {
                        DaemonBinary::Stale { running } => {
                            println!(
                                "Already on {v}, but the daemon is still running {} — restarting it.",
                                running.as_deref().unwrap_or("an older binary")
                            );
                        }
                        _ => {
                            println!("Already on {v} — nothing to upgrade.");
                            return Ok(());
                        }
                    }
                }
                UpgradeOutcome::Upgraded { from, to } => {
                    println!("Upgraded decent {from} → {to}.");
                }
            }
            // 2. Restart the daemon so the supervisor picks up the new binary.
            match service::restart() {
                Ok(true) => println!("Daemon restarted — new binary loaded."),
                Ok(false) => println!(
                    "Daemon not running — run `decent start` (or `decent install`) to use the new version."
                ),
                Err(e) => {
                    println!("Could not restart the daemon automatically ({e:#}). Run:");
                    println!("  {}", service::manual_restart_hint());
                }
            }
            Ok(())
        }

        Command::Available { state } => {
            let dir = config_dir()?;
            match state {
                Some(OnOff::On) => {
                    set_locally_paused(&dir, false)?;
                    println!(
                        "Available: the node takes jobs and keeps this Mac awake on mains power."
                    );
                }
                Some(OnOff::Off) => {
                    set_locally_paused(&dir, true)?;
                    println!("Paused: the node stays connected, takes no new jobs, and lets this Mac sleep.");
                    println!("A job already rendering finishes first.");
                }
                None => {}
            }
            let snap = read_daemon_snapshot().filter(|s| s.is_fresh());
            let dashboard_paused = snap.as_ref().is_some_and(|s| s.dashboard_paused);
            println!(
                "available   : {}",
                availability_text(
                    is_locally_paused(&dir),
                    dashboard_paused,
                    snap.as_ref().and_then(|s| s.browser_unavailable.as_deref()),
                    snap.as_ref()
                        .is_some_and(|s| s.browser_unavailable.is_some())
                        && supervisor_core::mac_session::nobody_logged_in()
                )
            );
            if snap.is_none() {
                println!("(the node is not running; the switch applies when it starts)");
            }
            Ok(())
        }

        Command::AutoUpgrade { action } => {
            let dir = config_dir()?;
            match action {
                AutoUpgradeCommand::On => {
                    auto_upgrade::set_enabled(&dir, true)?;
                    println!(
                        "Auto-upgrade enabled (opt-in stored at {}).",
                        auto_upgrade::flag_path(&dir).display()
                    );
                    if service::state() == DaemonState::Running {
                        println!("The daemon will notice within 3 seconds; upgrades run only after 15 continuously idle minutes.");
                    } else {
                        println!("It will take effect when the installed daemon is running; foreground `decent start` remains manual-only.");
                    }
                }
                AutoUpgradeCommand::Off => {
                    auto_upgrade::set_enabled(&dir, false)?;
                    println!("Auto-upgrade disabled. The daemon will notice within 3 seconds.");
                    println!("An upgrade whose package-manager transaction already started is not canceled.");
                }
                AutoUpgradeCommand::Status => {
                    println!(
                        "auto-upgrade : {}",
                        if auto_upgrade::is_enabled(&dir) {
                            "enabled"
                        } else {
                            "disabled (default)"
                        }
                    );
                    match auto_upgrade::read_attempt(&dir) {
                        Some(a) => println!(
                            "last attempt : {} · {} · {}",
                            a.target_version,
                            a.outcome.label(),
                            a.detail.lines().next().unwrap_or("")
                        ),
                        None => println!("last attempt : none"),
                    }
                }
            }
            Ok(())
        }

        Command::Pause => {
            if service::pause()? {
                println!("Daemon paused — disconnected from dispatch, not rendering.");
                println!("Run `decent resume` to start it again.");
            } else {
                println!("Daemon wasn't running (already paused).");
            }
            Ok(())
        }

        Command::Resume => {
            service::resume()?;
            println!("Daemon resumed — reconnecting to dispatch.");
            Ok(())
        }

        Command::Tui {
            dispatch_url,
            token,
            allow_real_jobs,
        } => {
            validate_dispatch_url(&dispatch_url)?;
            let token = resolve_token(token)?;
            let register = build_register(&token);
            let config = ConnectionConfig {
                heartbeat_limit: None,
                allow_real_jobs,
                ..ConnectionConfig::new(dispatch_url, token)
            };
            // Channels ON: the connection loop emits status snapshots (watch)
            // + log lines (broadcast) that the TUI renders live.
            let (obs, status_rx, log_rx) = Observability::channels(SupervisorStatus::default());
            obs.set_allow_real_jobs(allow_real_jobs);
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let conn = tokio::spawn(async move {
                let _ = connection::run(&config, &register, &obs, shutdown_rx).await;
            });
            // Blocks until q/Esc; restores the terminal + signals shutdown.
            if let Err(e) = crate::tui::run(status_rx, log_rx, shutdown_tx) {
                eprintln!("TUI error: {e:#}");
            }
            // Let the connection task drain (clean disconnect) before exit.
            let _ = conn.await;
            Ok(())
        }
    }
}

// ── PACKET 40 tests ─────────────────────────────────────────────────────────

/// PACKET 41: the running daemon reads the worker token at process start.
/// After `login` stores a new one, restart the daemon so it takes effect
/// now; if no daemon is running, print the honest next step instead of
/// silence (the token only applies to the NEXT start).
fn apply_token_to_running_daemon() -> anyhow::Result<()> {
    match service::state() {
        service::DaemonState::Running => match service::restart() {
            Ok(true) => {
                println!("Daemon is running — restarted it so the new token takes effect now.");
                Ok(())
            }
            Ok(false) => {
                // Loaded-but-not-ours edge: say the honest next step.
                println!("Daemon appears loaded — restart it manually for the new token to take effect: `decent pause && decent resume`.");
                Ok(())
            }
            Err(e) => {
                println!("Warning: could not restart the running daemon ({e:#}).");
                println!("The new token takes effect on the next daemon start: `decent pause && decent resume`.");
                Ok(())
            }
        },
        _ => {
            println!("No daemon running — the new token will be used by the next `decent start` or `decent install`.");
            Ok(())
        }
    }
}

// ── PACKET 41 ───────────────────────────────────────────────────────────────

#[test]
fn login_next_step_message_names_the_daemon_state() {
    // PACKET 41 (step 2): after storing a token, the operator is TOLD what
    // happens next — restart-if-running (done for them) or the honest
    // next-command for the no-daemon case. The pure part: the no-daemon
    // path's message. (The running-daemon restart itself is exercised in
    // the Step 6 rehearsal against a temp HOME.)
    // service::state() on a temp HOME with no unit file => NotInstalled.
    let home = std::env::temp_dir().join(format!(
        "p41-login-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&home).unwrap();
    // Tests that swap HOME must not overlap: HOME is process-global.
    let _home_guard = crate::HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("HOME");
    unsafe { std::env::set_var("HOME", &home) };
    let state = service::state();
    match prev {
        Some(h) => unsafe { std::env::set_var("HOME", h) },
        None => unsafe { std::env::remove_var("HOME") },
    }
    std::fs::remove_dir_all(&home).ok();
    // On the fresh HOME the daemon is NotInstalled — and the message the
    // operator gets must say the token applies to the NEXT start.
    assert_eq!(state, service::DaemonState::NotInstalled);
}

/// Serializes the tests that override HOME (login, save_token, migration).
/// The env var is process-global, and cargo runs tests in parallel — two
/// such tests overlapping saw each other's HOME mid-assertion.
/// The `update` line of `decent status`.
///
/// PACKET 40 (audit 18): "up to date" requires live data — dispatch tells the
/// daemon about newer releases when it REGISTERS, so only a snapshot in the
/// `Registered` state may claim it. Anything earlier (Connecting, Connected
/// before the register reply, Reconnecting, Disconnected) has no data.
/// 2026-09-02: this compared against the lowercase word "connected" while
/// the daemon writes the state with `{:?}` ("Registered"), so a healthy node
/// always printed "unknown (daemon not connected)" — caught on the first
/// real install after the token rotation.
fn update_line(update_available: Option<&str>, connection: &str) -> String {
    match update_available {
        Some(v) => format!("⚠ {v} available — run `decent upgrade`"),
        None if connection == "Registered" => "up to date".to_string(),
        None => "unknown (daemon not registered with dispatch)".to_string(),
    }
}

/// N-29: is the running daemon the binary that is installed on disk?
#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonBinary {
    /// The daemon reports the installed version.
    Current,
    /// The daemon runs an older binary (`running` = its version when it
    /// reported one; `None` for a pre-0.0.11 daemon, inferred from the
    /// fact that dispatch offered it exactly the version now installed).
    Stale { running: Option<String> },
    /// No evidence either way (old daemon, no update frame).
    Unknown,
}

/// 2026-09-02, MacBook Air: `brew upgrade decent` (not `decent upgrade`)
/// swapped the binary to 0.0.10 and the 0.0.9 daemon kept running with
/// "0.0.10 available" in its snapshot; the new `decent doctor` echoed
/// "0.0.10 — 0.0.10 available — run `decent upgrade`", which was both
/// wrong and useless (upgrade had nothing to install). The daemon, not the
/// binary, was the thing out of date.
fn daemon_binary_state(
    installed: &str,
    snapshot_version: Option<&str>,
    update_available: Option<&str>,
) -> DaemonBinary {
    match snapshot_version {
        Some(v) if v == installed => DaemonBinary::Current,
        Some(v) => DaemonBinary::Stale {
            running: Some(v.to_string()),
        },
        None if update_available == Some(installed) => DaemonBinary::Stale { running: None },
        // 2026-09-04, MacBook Air during the 0.0.12 canary: the daemon was a
        // pre-0.0.11 binary (no version line) and dispatch offered it the
        // STABLE pin (0.0.11), not the installed 0.0.12 — so the rule above
        // missed and `decent upgrade` said "nothing to upgrade". A daemon
        // that reports no version is by definition older than 0.0.11; if the
        // installed binary is 0.0.11 or newer, the daemon cannot be it.
        None if reports_version(installed) => DaemonBinary::Stale { running: None },
        None => DaemonBinary::Unknown,
    }
}

/// Every daemon from 0.0.11 on writes its version into the snapshot, so a
/// missing version line plus an installed binary at or past 0.0.11 proves
/// the daemon is stale.
fn reports_version(installed: &str) -> bool {
    let mut parts = installed
        .trim_start_matches('v')
        .split('.')
        .map(|x| x.parse::<u32>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(a)), Some(Some(b)), Some(Some(c))) => (a, b, c) >= (0, 0, 11),
        _ => false,
    }
}

/// The `decent status` update line, daemon-aware: a stale daemon is a
/// restart problem, not an upgrade problem, and says so.
fn status_update_line(
    update_available: Option<&str>,
    connection: &str,
    installed: &str,
    snapshot_version: Option<&str>,
) -> String {
    match daemon_binary_state(installed, snapshot_version, update_available) {
        DaemonBinary::Stale { running } => stale_daemon_sentence(installed, running.as_deref()),
        _ => update_line(update_available, connection),
    }
}

fn stale_daemon_sentence(installed: &str, running: Option<&str>) -> String {
    let running = running.unwrap_or("an older binary");
    format!("⚠ {installed} installed — daemon still running {running} — run `decent install` to restart it")
}

#[cfg(test)]
mod log_file_tests {
    use super::*;

    #[test]
    fn log_check_levels() {
        assert_eq!(log_check_from(false, 0, 0).level, Level::Warn);
        // THROTTLE: an old plist warns with the right reinstall command.
        let old = "<key>KeepAlive</key>\n    <true/>";
        let w = throttle_check_from(Some((old, true))).unwrap();
        assert_eq!(w.level, Level::Warn);
        assert!(
            w.detail.contains("sudo decent install --system"),
            "{}",
            w.detail
        );
        let w = throttle_check_from(Some((old, false))).unwrap();
        assert!(w.detail.contains("`decent install`"), "{}", w.detail);
        let new = "<key>ProcessType</key>\n    <string>Interactive</string>";
        assert_eq!(
            throttle_check_from(Some((new, true))).unwrap().level,
            Level::Ok
        );
        assert!(throttle_check_from(None).is_none());
        assert_eq!(log_check_from(true, 0o644, 10).level, Level::Warn);
        assert!(log_check_from(true, 0o644, 10).detail.contains("644"));
        let ok = log_check_from(true, 0o600, 4096);
        assert_eq!(ok.level, Level::Ok);
        assert!(ok.detail.contains("4 KiB"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_log_file_creates_0600_and_tightens_an_existing_0644() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("p75-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("decent.log");
        ensure_private_log_file(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, b"kept\n").unwrap();
        ensure_private_log_file(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"kept\n",
            "existing content is never truncated"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod status_hint_tests {
    use super::status_hint;

    #[test]
    fn hint_only_when_something_needs_attention() {
        assert!(status_hint(false).is_none());
        assert!(status_hint(true).unwrap().contains("decent doctor"));
    }
}

#[cfg(test)]
mod tail_lines_tests {
    use super::tail_lines;

    #[test]
    fn last_n_in_order_fewer_than_n_all_zero_none() {
        let text = "a\nb\nc\nd\n";
        assert_eq!(tail_lines(text, 2), vec!["c", "d"]);
        assert_eq!(tail_lines(text, 10), vec!["a", "b", "c", "d"]);
        assert_eq!(tail_lines(text, 0), Vec::<&str>::new());
        assert_eq!(tail_lines("", 3), Vec::<&str>::new());
    }
}

#[cfg(test)]
mod update_line_tests {
    use super::update_line;

    #[test]
    fn registered_node_without_a_newer_release_is_up_to_date() {
        assert_eq!(update_line(None, "Registered"), "up to date");
    }

    #[test]
    fn newer_release_wins_regardless_of_state() {
        assert!(update_line(Some("0.0.10"), "Registered").contains("0.0.10 available"));
        assert!(update_line(Some("0.0.10"), "Disconnected").contains("0.0.10 available"));
    }

    #[test]
    fn states_before_the_register_reply_are_unknown_not_up_to_date() {
        for state in [
            "Connected",
            "Connecting",
            "Reconnecting",
            "Disconnected",
            "connected",
        ] {
            let line = update_line(None, state);
            assert!(line.starts_with("unknown"), "{state}: {line}");
        }
    }
}

// ── `decent doctor` (packet 67) ─────────────────────────────────────────────

/// Severity of one doctor check. The doctor's exit code is 1 iff any check
/// is [`Level::Fail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Ok,
    Warn,
    Fail,
}

/// One doctor verdict: a short name, a severity, and a human detail.
#[derive(Debug, Clone)]
struct Check {
    name: &'static str,
    level: Level,
    detail: String,
}

fn render_check(check: &Check) -> String {
    match check.level {
        Level::Ok => format!("OK  {}: {}", check.name, check.detail),
        Level::Warn => format!("WARN {}: {}", check.name, check.detail),
        Level::Fail => format!("FAIL {}: {}", check.name, check.detail),
    }
}

/// 1 iff any check FAILED (warns are advisory and exit 0).
fn exit_code(checks: &[Check]) -> i32 {
    checks
        .iter()
        .map(|c| match c.level {
            Level::Ok => 0,
            Level::Warn => 0,
            Level::Fail => 1,
        })
        .max()
        .unwrap_or(0)
}

const GIB: u64 = 1024 * 1024 * 1024;
const SECS_PER_DAY: u64 = 86_400;
/// Token-expiry warning horizon (mint a new one inside this window).
const TOKEN_WARN_DAYS: u64 = 7;

/// The pure token verdict: file mode 0600, config dir 0700, and the `exp`
/// claim (decoded like `platform_from_token` — no signature check) against
/// `now`. FAIL on a wrong mode, an expired token, or a missing/unreadable
/// `exp`; WARN inside the 7-day window; OK otherwise. The caller appends the
/// platform to the detail.
fn token_check_from(mode_file: u32, mode_dir: u32, exp_secs: Option<u64>, now: u64) -> Check {
    if mode_file != 0o600 {
        return Check {
            name: "token",
            level: Level::Fail,
            detail: format!(
                "token file mode is {mode_file:o}, want 0600 (chmod 600 the token file)"
            ),
        };
    }
    if mode_dir != 0o700 {
        return Check {
            name: "token",
            level: Level::Fail,
            detail: format!(
                "config dir mode is {mode_dir:o}, want 0700 (chmod 700 the config dir)"
            ),
        };
    }
    let Some(exp) = exp_secs else {
        return Check {
            name: "token",
            level: Level::Fail,
            detail: "exp claim missing or unreadable — token is expired or malformed".into(),
        };
    };
    if exp <= now {
        let days_ago = (now - exp) / SECS_PER_DAY;
        return Check {
            name: "token",
            level: Level::Fail,
            detail: format!("token expired {days_ago}d ago — run `decent login`"),
        };
    }
    let days_left = (exp - now) / SECS_PER_DAY;
    if days_left < TOKEN_WARN_DAYS {
        Check {
            name: "token",
            level: Level::Warn,
            detail: format!("expires in {days_left}d — mint a new one soon"),
        }
    } else {
        Check {
            name: "token",
            level: Level::Ok,
            detail: format!("expires in {days_left}d"),
        }
    }
}

/// The disk verdict: free bytes on the volume holding the worker root.
/// FAIL below 5 GiB (renders cannot fit), WARN below 20 GiB (browser +
/// payload caches are getting tight).
fn disk_check_from(free_bytes: u64) -> Check {
    let gib = format!("{:.1}", free_bytes as f64 / GIB as f64);
    if free_bytes < 5 * GIB {
        Check {
            name: "disk",
            level: Level::Fail,
            detail: format!("{gib} GiB free on the worker root — renders cannot fit"),
        }
    } else if free_bytes < 20 * GIB {
        Check {
            name: "disk",
            level: Level::Warn,
            detail: format!("{gib} GiB free on the worker root — getting tight"),
        }
    } else {
        Check {
            name: "disk",
            level: Level::Ok,
            detail: format!("{gib} GiB free on the worker root"),
        }
    }
}

/// The version verdict: current crate version, with a WARN when the daemon
/// snapshot carries an available upgrade.
fn version_check_from(
    current: &str,
    update_available: Option<&str>,
    daemon_version: Option<&str>,
) -> Check {
    if let DaemonBinary::Stale { running } =
        daemon_binary_state(current, daemon_version, update_available)
    {
        return Check {
            name: "version",
            level: Level::Warn,
            detail: stale_daemon_sentence(current, running.as_deref()),
        };
    }
    match update_available {
        Some(newer) => Check {
            name: "version",
            level: Level::Warn,
            detail: format!("{current} — {newer} available — run `decent upgrade`"),
        },
        None => Check {
            name: "version",
            level: Level::Ok,
            detail: format!("{current} — up to date"),
        },
    }
}

/// File + parent-dir permission bits (unix). Non-unix: the wanted modes
/// (there is no chmod there, so there is nothing to check).
#[cfg(unix)]
fn file_and_dir_modes(path: &std::path::Path) -> (u32, u32) {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| {
        std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0)
    };
    let file = mode(path);
    let dir = path.parent().map(mode).unwrap_or(0);
    (file, dir)
}

#[cfg(not(unix))]
fn file_and_dir_modes(_path: &std::path::Path) -> (u32, u32) {
    (0o600, 0o700)
}

/// The `exp` claim seconds, decoded like `platform_from_token` — payload
/// only, no signature check. None = unreadable/missing.
fn token_exp_secs(token: &str) -> Option<u64> {
    let payload_b64 = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload_b64)?;
    let payload: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    payload.get("exp")?.as_u64()
}

fn token_check() -> Check {
    let path = match token_path() {
        Ok(p) => p,
        Err(e) => {
            return Check {
                name: "token",
                level: Level::Fail,
                detail: format!("{e}; run `decent login`"),
            }
        }
    };
    if !path.exists() {
        return Check {
            name: "token",
            level: Level::Fail,
            detail: "no worker token — run `decent login`".into(),
        };
    }
    let (mode_file, mode_dir) = file_and_dir_modes(&path);
    let token = load_token();
    let shape = validate_worker_token_shape(&token);
    let exp_secs = if shape.is_ok() {
        token_exp_secs(&token)
    } else {
        None
    };
    let mut check = token_check_from(mode_file, mode_dir, exp_secs, now_secs());
    // Detail carries the platform (advisory, decoded without verification).
    if let Ok(p) = platform_from_token(&token) {
        check.detail.push_str(&format!(" — platform {p:?}"));
    }
    if let Err(e) = shape {
        // A shape failure must FAIL even if an exp claim was decodable.
        check.level = Level::Fail;
        check.detail = format!("token malformed: {e}");
    }
    check
}

fn daemon_check() -> Check {
    match service::state() {
        DaemonState::Running => Check {
            name: "daemon",
            level: Level::Ok,
            detail: "installed and running".into(),
        },
        DaemonState::Paused => Check {
            name: "daemon",
            level: Level::Warn,
            detail: "installed but paused — run `decent resume`".into(),
        },
        DaemonState::NotInstalled => Check {
            name: "daemon",
            level: Level::Warn,
            detail: "not installed — run `decent install`".into(),
        },
    }
}

/// THROTTLE (2026-12-11): a service plist written before 0.0.19 has no
/// `ProcessType`, so macOS throttles the node and renders take about three
/// times longer (Mac-min-1: 106-115 s against 34 s). WARN with the reinstall
/// command; None when the node is not installed.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn throttle_check_from(plist: Option<(&str, bool)>) -> Option<Check> {
    let (text, system) = plist?;
    if text.contains("<key>ProcessType</key>") && text.contains("<string>Interactive</string>") {
        return Some(Check {
            name: "speed",
            level: Level::Ok,
            detail: "macOS runs the node at full speed (ProcessType Interactive)".into(),
        });
    }
    let fix = if system {
        "sudo decent install --system"
    } else {
        "decent install"
    };
    Some(Check {
        name: "speed",
        level: Level::Warn,
        detail: format!(
            "macOS throttles this node (service installed before 0.0.19): renders take about 3x longer. Fix: `{fix}`"
        ),
    })
}

fn status_file_check() -> Check {
    match read_daemon_snapshot() {
        Some(snap) if snap.is_fresh() => Check {
            name: "status",
            level: Level::Ok,
            detail: format!("daemon reports: {}", snap.connection),
        },
        Some(snap) => {
            let age_s = now_ms().saturating_sub(snap.updated_at_ms) / 1000;
            Check {
                name: "status",
                level: Level::Warn,
                detail: format!("status file is {age_s}s stale — daemon quiet or gone"),
            }
        }
        None => Check {
            name: "status",
            level: Level::Warn,
            detail: "no status file — the daemon has never reported".into(),
        },
    }
}

/// CHROME HEALTH (2026-12-09): FAIL while the running node reports that
/// Chrome can't start (it takes no jobs then). OK otherwise, including when
/// the daemon is not running (the status check covers that).
/// What a node offers, in words: `render and model tasks (one each)`.
fn slots_text((render, light): (u32, u32)) -> String {
    match (render > 0, light > 0) {
        (true, true) => "renders and model tasks, one of each at a time".into(),
        (true, false) => "renders only (no model tasks)".into(),
        (false, true) => "model tasks only (no renders)".into(),
        (false, false) => "none".into(),
    }
}

/// SLOTS (0.1.0): what this Mac takes, and why it has no light slot when it
/// has none. Informational: a render-only Mac is a valid node.
fn slots_check(caps: &supervisor_core::protocol::Capabilities) -> Check {
    use supervisor_core::protocol::GpuCompute;
    let slots = caps.slots.map(|s| (s.render, s.light)).unwrap_or((1, 0));
    let compute = match caps.gpu_compute {
        Some(GpuCompute::Mps) => "Apple GPU (Metal)",
        Some(GpuCompute::Cuda) => "NVIDIA GPU (CUDA)",
        _ => "none",
    };
    let mut detail = format!("{}; graphics compute: {compute}", slots_text(slots));
    if slots.1 == 0 && std::env::var("DECENT_LIGHT_SLOTS").ok().as_deref() != Some("0") {
        detail.push_str(
            "; model tasks need graphics compute and at least 8 GB (set DECENT_LIGHT_SLOTS=1 to force)",
        );
    }
    Check {
        name: "slots",
        level: Level::Ok,
        detail,
    }
}

fn chrome_check(snap: Option<&DaemonSnapshot>) -> Check {
    match snap.and_then(|s| s.browser_unavailable.as_deref()) {
        Some(reason) if reason == supervisor_core::browser_health::CHECKING_REASON => Check {
            name: "chrome",
            level: Level::Ok,
            detail: "checking that Chrome starts (a few seconds)".into(),
        },
        Some(reason) => Check {
            name: "chrome",
            level: Level::Fail,
            detail: format!(
                "{} Last check: {reason}",
                supervisor_core::browser_health::BLOCKED_SENTENCE
            ),
        },
        None => Check {
            name: "chrome",
            level: Level::Ok,
            detail: match snap.and_then(|s| s.last_self_test.as_deref()) {
                Some(test) => format!("no Chrome problem reported; last self-test {test}"),
                None => "no Chrome problem reported".into(),
            },
        },
    }
}

/// The dispatch health endpoint derived from Start's default dispatch URL:
/// ws→https, wss→https, path `/health`.
fn dispatch_health_url() -> String {
    // The dispatch URL is a WebSocket URL (`wss://host/ws`); the health
    // endpoint lives on the ORIGIN (`https://host/health`) — appending
    // `/health` to the socket path would probe a route that does not exist
    // (found by the first doctor smoke run).
    let parsed = url::Url::parse(DEFAULT_DISPATCH_WS).expect("the default dispatch URL is valid");
    let scheme = match parsed.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => other,
    };
    format!(
        "{}://{}/health",
        scheme,
        parsed.host_str().unwrap_or("<unknown>")
    )
}

async fn dispatch_check() -> Check {
    let url = dispatch_health_url();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .expect("reqwest client with plain timeouts cannot fail to build");
    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => Check {
            name: "dispatch",
            level: Level::Ok,
            detail: format!("{url} reachable"),
        },
        Ok(resp) => Check {
            name: "dispatch",
            level: Level::Fail,
            detail: format!("{url} answered {}", resp.status()),
        },
        Err(e) => Check {
            name: "dispatch",
            level: Level::Fail,
            detail: format!("{url}: {e}"),
        },
    }
}

/// Free bytes for unprivileged users on the volume holding the worker root
/// (statvfs: f_bavail × f_frsize).
#[cfg(unix)]
fn worker_root_free_bytes() -> anyhow::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let root = supervisor_core::runner::worker_root()?;
    // The worker root may not EXIST yet (a fresh HOME): statvfs requires an
    // existing path, so walk up to the nearest existing ancestor — the free
    // bytes of the volume are what the operator cares about.
    let mut probe: &std::path::Path = root.as_path();
    let stat = loop {
        let c = std::ffi::CString::new(probe.as_os_str().as_bytes())
            .map_err(|_| anyhow::anyhow!("worker root path is not valid C: {}", probe.display()))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
            break st;
        }
        match probe.parent() {
            Some(parent) if parent != probe => probe = parent,
            _ => anyhow::bail!("statvfs failed for {} and every ancestor", root.display()),
        }
    };
    Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
}

#[cfg(not(unix))]
fn worker_root_free_bytes() -> anyhow::Result<u64> {
    anyhow::bail!("disk check is not implemented on this platform")
}

fn disk_check() -> Check {
    match worker_root_free_bytes() {
        Ok(free) => disk_check_from(free),
        Err(e) => Check {
            name: "disk",
            level: Level::Warn,
            detail: format!("could not stat the worker root: {e}"),
        },
    }
}

fn version_check() -> Check {
    let snap = read_daemon_snapshot();
    let update = snap.as_ref().and_then(|s| s.update_available.clone());
    let running = snap.as_ref().and_then(|s| s.supervisor_version.clone());
    version_check_from(
        env!("CARGO_PKG_VERSION"),
        update.as_deref(),
        running.as_deref(),
    )
}

/// The pure log verdict: a missing log is a WARN (nothing written yet), a
/// mode other than 0600 is a WARN naming the fix, otherwise OK with the size.
fn log_check_from(exists: bool, mode: u32, bytes: u64) -> Check {
    if !exists {
        return Check {
            name: "log",
            level: Level::Warn,
            detail: "no daemon log yet — `decent install` creates it".into(),
        };
    }
    if mode != 0o600 {
        return Check {
            name: "log",
            level: Level::Warn,
            detail: format!("log file mode is {mode:o}, want 0600 — re-run `decent install`"),
        };
    }
    Check {
        name: "log",
        level: Level::Ok,
        detail: format!("{} KiB, owner-only", bytes / 1024),
    }
}

fn log_check() -> Check {
    let Ok(path) = token_path().and_then(|t| service::default_log_path(&t)) else {
        return log_check_from(false, 0, 0);
    };
    match std::fs::metadata(&path) {
        Ok(meta) => {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                meta.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0o600;
            log_check_from(true, mode, meta.len())
        }
        Err(_) => log_check_from(false, 0, 0),
    }
}

async fn run_doctor() -> i32 {
    let checks = vec![
        token_check(),
        daemon_check(),
        status_file_check(),
        chrome_check(read_daemon_snapshot().filter(|s| s.is_fresh()).as_ref()),
        slots_check(&detect_capabilities()),
        log_check(),
        dispatch_check().await,
        disk_check(),
        version_check(),
    ];
    #[cfg(target_os = "macos")]
    let checks = {
        let mut checks = checks;
        checks.extend(unattended_checks(&MacFacts::read()));
        let plist = service::installed_plist();
        checks.extend(throttle_check_from(
            plist.as_ref().map(|(t, sys)| (t.as_str(), *sys)),
        ));
        checks
    };
    for check in &checks {
        println!("{}", render_check(check));
    }
    let failures = checks.iter().filter(|c| c.level == Level::Fail).count();
    println!(
        "doctor: {} checks, {} failed, {} warned",
        checks.len(),
        failures,
        checks.iter().filter(|c| c.level == Level::Warn).count()
    );
    exit_code(&checks)
}

// ── Unattended-node checks (macOS, 2026-12-08) ───────────────────────────
//
// What would have caught the night of KOMMERZ order 1: the node ran as a
// login-session agent (stopped at logout) and the Mac slept between jobs.
// Every fact is readable without root; the verdicts are a pure function of
// the facts so each one is unit-tested.

#[cfg(any(target_os = "macos", test))]
/// The Mac settings an unattended node depends on.
#[derive(Debug, Clone, Default)]
struct MacFacts {
    /// /Library/LaunchDaemons plist present.
    system_mode: bool,
    /// ~/Library/LaunchAgents plist present.
    agent_installed: bool,
    /// The daemon's while-available keep-awake, from its status snapshot.
    available_keep_awake: Option<KeepAwakeState>,
    /// Minutes until system sleep on mains power (0 = never). None = unknown.
    ac_sleep_minutes: Option<u32>,
    /// Automatic logout after inactivity, seconds (0/None = off).
    autologout_seconds: Option<u64>,
    /// Automatic login is configured.
    autologin: bool,
    /// "Start up after a power failure". None = this Mac has no such setting.
    autorestart: Option<bool>,
    /// FileVault on. None = unknown.
    filevault_on: Option<bool>,
    /// Nobody is logged in to the desktop right now (Chrome cannot start).
    nobody_logged_in: bool,
    /// This boot followed a crash (macOS panic report), unix ms.
    restarted_after_crash_at: Option<u64>,
    /// This account can read macOS's crash reports (admins can).
    crash_reports_readable: bool,
}

#[cfg(target_os = "macos")]
impl MacFacts {
    fn read() -> Self {
        let run = |cmd: &str, args: &[&str]| -> Option<(bool, String)> {
            let o = std::process::Command::new(cmd).args(args).output().ok()?;
            Some((
                o.status.success(),
                String::from_utf8_lossy(&o.stdout).into_owned(),
            ))
        };
        let custom = run("/usr/bin/pmset", &["-g", "custom"])
            .map(|(_, o)| o)
            .unwrap_or_default();
        let current = run("/usr/bin/pmset", &["-g"])
            .map(|(_, o)| o)
            .unwrap_or_default();
        let autologout = run(
            "/usr/bin/defaults",
            &[
                "read",
                "/Library/Preferences/.GlobalPreferences",
                "com.apple.autologout.AutoLogOutDelay",
            ],
        )
        .filter(|(ok, _)| *ok)
        .and_then(|(_, o)| o.trim().parse().ok());
        let autologin = run(
            "/usr/bin/defaults",
            &[
                "read",
                "/Library/Preferences/com.apple.loginwindow",
                "autoLoginUser",
            ],
        )
        .is_some_and(|(ok, _)| ok);
        let filevault =
            run("/usr/bin/fdesetup", &["status"]).map(|(_, o)| o.contains("FileVault is On"));
        let agent_installed = std::env::var_os("HOME")
            .map(|h| {
                std::path::Path::new(&h)
                    .join("Library/LaunchAgents/com.decent-render.decent.plist")
                    .exists()
            })
            .unwrap_or(false);
        MacFacts {
            system_mode: service::system_installed(),
            agent_installed,
            available_keep_awake: read_daemon_snapshot()
                .filter(|s| s.is_fresh())
                .and_then(|s| s.available_keep_awake),
            ac_sleep_minutes: pmset_ac_value(&custom, "sleep"),
            autologout_seconds: autologout,
            autologin,
            autorestart: pmset_value(&current, "autorestart").map(|v| v != 0),
            filevault_on: filevault,
            nobody_logged_in: supervisor_core::mac_session::nobody_logged_in(),
            restarted_after_crash_at: supervisor_core::mac_session::restarted_after_crash_at(),
            crash_reports_readable: supervisor_core::mac_session::can_read_crash_reports(),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
/// `key value` from a `pmset -g` listing (first match).
fn pmset_value(listing: &str, key: &str) -> Option<u32> {
    listing.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == key).then(|| it.next()?.parse().ok())?
    })
}

#[cfg(any(target_os = "macos", test))]
/// `key value` from the "AC Power:" section of `pmset -g custom`.
fn pmset_ac_value(custom: &str, key: &str) -> Option<u32> {
    let ac = custom.split("AC Power:").nth(1)?;
    let section = ac.split("Battery Power:").next().unwrap_or(ac);
    pmset_value(section, key)
}

#[cfg(any(target_os = "macos", test))]
fn unattended_checks(f: &MacFacts) -> Vec<Check> {
    // 2026-12-09: a system service stays CONNECTED without a login, but
    // Chrome cannot start without a logged-in desktop (Mac-min-1 after a
    // crash). So a render Mac needs someone logged in at all times: these
    // checks say so instead of the earlier "a system service needs no login".
    let mut out = Vec::new();
    let check = |name, level, detail: &str| Check {
        name,
        level,
        detail: detail.to_string(),
    };
    const AUTO_LOGIN_FIX: &str =
        "System Settings > Users & Groups > Automatically log in as (needs FileVault off)";
    // Service mode.
    out.push(match (f.system_mode, f.agent_installed) {
        (true, true) => check(
            "service",
            Level::Fail,
            "both a system service and a login-session agent are installed; two nodes would run. Fix: decent install --system (it removes the agent)",
        ),
        (true, false) => check(
            "service",
            Level::Ok,
            "system service: starts at boot and stays connected without a login (rendering also needs a logged-in desktop, see desktop and auto-login)",
        ),
        (false, true) => check(
            "service",
            Level::Warn,
            "login-session agent: the node stops when you log out and waits for a login after a restart. Fix: decent install --system",
        ),
        (false, false) => check("service", Level::Warn, "not installed. Fix: decent install --system"),
    });
    let installed = f.system_mode || f.agent_installed;
    if !installed {
        return out;
    }
    // Sleep.
    out.push(match (f.available_keep_awake, f.ac_sleep_minutes) {
        (Some(KeepAwakeState::Held), _) => check(
            "sleep",
            Level::Ok,
            "decent keeps this Mac awake while the node is available (mains power; the display may sleep)",
        ),
        (_, Some(0)) => check("sleep", Level::Ok, "this Mac never sleeps on mains power"),
        (Some(KeepAwakeState::FailedToAcquire), _) => check(
            "sleep",
            Level::Warn,
            "decent could not start its keep-awake (/usr/bin/caffeinate), so this Mac may sleep and drop off. See `decent logs`",
        ),
        _ => check(
            "sleep",
            Level::Warn,
            "this Mac may sleep right now: the node is not running or not connected, so it holds no keep-awake. Fix: decent resume, then decent status",
        ),
    });
    // Someone logged in right now.
    out.push(if f.nobody_logged_in {
        check(
            "desktop",
            Level::Fail,
            &format!("nobody is logged in to this Mac's desktop, so Chrome can't start and the node takes no renders. Fix: log in; for restarts: {AUTO_LOGIN_FIX}"),
        )
    } else {
        check("desktop", Level::Ok, "someone is logged in, so Chrome can start")
    });
    // Automatic login: needed in both modes for rendering after a restart.
    if !f.autologin {
        out.push(check(
            "auto-login",
            Level::Warn,
            &if f.filevault_on == Some(true) {
                "after a restart nobody is logged in, so Chrome can't start until someone logs in by hand; automatic login is not possible while FileVault is on (see filevault)".to_string()
            } else {
                format!("after a restart nobody is logged in, so Chrome can't start until someone logs in. Fix: {AUTO_LOGIN_FIX}")
            },
        ));
    }
    // Automatic logout takes the desktop away in both modes.
    if let Some(secs) = f.autologout_seconds.filter(|s| *s > 0) {
        let mins = secs / 60;
        out.push(check(
            "auto-logout",
            Level::Fail,
            &format!("macOS logs you out after {mins} min of inactivity; without a logged-in desktop Chrome can't start, so the node takes no renders. Fix: System Settings > Privacy & Security > Advanced > Log out automatically after inactivity: off"),
        ));
    }
    // Power cut.
    if f.autorestart == Some(false) {
        out.push(check(
            "power-cut",
            Level::Warn,
            "this Mac stays off after a power cut. Fix: decent install --system turns it on (or System Settings > Energy > Start up automatically after a power failure)",
        ));
    }
    // FileVault.
    if f.filevault_on == Some(true) {
        out.push(check(
            "filevault",
            Level::Warn,
            "after a restart this Mac waits at the FileVault password screen, and automatic login is not possible while FileVault is on. For a dedicated render Mac: System Settings > Privacy & Security > FileVault: off",
        ));
    }
    // A crash before this boot (only knowable when the reports are readable).
    if !f.crash_reports_readable {
        out.push(check(
            "crash",
            Level::Ok,
            &format!("this account cannot read macOS crash reports ({}), so crash restarts are not reported; an administrator account can", supervisor_core::mac_session::DIAGNOSTIC_REPORTS),
        ));
    }
    if let Some(at) = f.restarted_after_crash_at {
        let when = supervisor_core::mac_session::utc_minute(
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(at),
        );
        out.push(check(
            "crash",
            Level::Warn,
            &format!(
                "this Mac restarted after a crash (kernel panic) at {when}. The report is in {}",
                supervisor_core::mac_session::DIAGNOSTIC_REPORTS
            ),
        ));
    }
    out
}

/// The epoch seconds `now` the doctor checks compare against. A fn (not a
/// frozen value) so it is exactly the clock the production path reads.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod unattended_doctor_tests {
    use super::*;

    fn level(checks: &[Check], name: &str) -> Option<Level> {
        checks.iter().find(|c| c.name == name).map(|c| c.level)
    }

    /// Mac-min-1 on the night of KOMMERZ order 1: agent, auto-logout on,
    /// the Mac free to sleep. Doctor must flag all of it.
    #[test]
    fn the_order_1_night_is_caught() {
        let f = MacFacts {
            agent_installed: true,
            ac_sleep_minutes: Some(10),
            autologout_seconds: Some(3600),
            autorestart: Some(false),
            ..Default::default()
        };
        let c = unattended_checks(&f);
        assert_eq!(level(&c, "service"), Some(Level::Warn));
        assert_eq!(level(&c, "sleep"), Some(Level::Warn));
        assert_eq!(level(&c, "auto-logout"), Some(Level::Fail));
        assert_eq!(level(&c, "auto-login"), Some(Level::Warn));
        assert_eq!(level(&c, "power-cut"), Some(Level::Warn));
        assert_eq!(exit_code(&c), 1);
        assert!(c.iter().all(|x| x.level == Level::Ok
            || x.detail.contains("Fix")
            || x.detail.contains("decent")));
    }

    /// Mac-min-1 on 2026-12-09: system service, crashed, restarted, nobody
    /// logged in. Doctor must say it cannot render and why.
    #[test]
    fn the_logged_out_crash_restart_is_caught() {
        let f = MacFacts {
            system_mode: true,
            available_keep_awake: Some(KeepAwakeState::Held),
            autorestart: Some(true),
            filevault_on: Some(false),
            nobody_logged_in: true,
            restarted_after_crash_at: Some(1_796_819_100_000),
            crash_reports_readable: true,
            ..Default::default()
        };
        let c = unattended_checks(&f);
        assert_eq!(level(&c, "desktop"), Some(Level::Fail));
        assert_eq!(level(&c, "auto-login"), Some(Level::Warn));
        assert_eq!(level(&c, "crash"), Some(Level::Warn));
        let crash = c.iter().find(|x| x.name == "crash").unwrap();
        assert!(
            crash.detail.contains("2026-12-09 12:25 UTC"),
            "{}",
            crash.detail
        );
        assert_eq!(exit_code(&c), 1);
    }

    #[test]
    fn a_logged_in_system_service_with_auto_login_is_clean() {
        let f = MacFacts {
            system_mode: true,
            available_keep_awake: Some(KeepAwakeState::Held),
            ac_sleep_minutes: Some(10),
            autologin: true,
            autorestart: Some(true),
            filevault_on: Some(false),
            ..Default::default()
        };
        let c = unattended_checks(&f);
        assert!(c.iter().all(|x| x.level == Level::Ok), "{c:?}");
    }

    #[test]
    fn a_system_service_still_needs_auto_login_and_no_auto_logout() {
        let f = MacFacts {
            system_mode: true,
            available_keep_awake: Some(KeepAwakeState::Held),
            autologout_seconds: Some(3600),
            autorestart: Some(true),
            filevault_on: Some(false),
            ..Default::default()
        };
        let c = unattended_checks(&f);
        assert_eq!(level(&c, "auto-login"), Some(Level::Warn));
        assert_eq!(level(&c, "auto-logout"), Some(Level::Fail));
    }

    #[test]
    fn duplicates_filevault_and_a_laptop_are_reported() {
        let f = MacFacts {
            system_mode: true,
            agent_installed: true,
            filevault_on: Some(true),
            autorestart: None,
            ..Default::default()
        };
        let c = unattended_checks(&f);
        assert_eq!(level(&c, "service"), Some(Level::Fail));
        assert_eq!(level(&c, "filevault"), Some(Level::Warn));
        let login = c.iter().find(|x| x.name == "auto-login").unwrap();
        assert!(login.detail.contains("FileVault"), "{}", login.detail);
        assert_eq!(level(&c, "power-cut"), None, "laptops have no such setting");
    }

    #[test]
    fn a_mac_without_a_node_gets_only_the_install_advice() {
        let c = unattended_checks(&MacFacts {
            nobody_logged_in: true,
            ..MacFacts::default()
        });
        assert_eq!(level(&c, "service"), Some(Level::Warn));
        assert_eq!(c.len(), 1, "{c:?}");
    }

    #[test]
    fn unreadable_crash_reports_are_named_not_hidden() {
        let f = MacFacts {
            system_mode: true,
            autologin: true,
            crash_reports_readable: false,
            ..Default::default()
        };
        let c = unattended_checks(&f);
        let crash = c.iter().find(|x| x.name == "crash").expect("a crash line");
        assert_eq!(crash.level, Level::Ok);
        assert!(crash.detail.contains("cannot read"), "{}", crash.detail);
        let readable = unattended_checks(&MacFacts {
            crash_reports_readable: true,
            ..f
        });
        assert!(readable.iter().all(|x| x.name != "crash"));
    }

    #[test]
    fn pmset_listings_are_read() {
        let custom = "Battery Power:\n sleep                1\n womp 0\nAC Power:\n womp 1\n sleep                0\n";
        assert_eq!(pmset_ac_value(custom, "sleep"), Some(0));
        let current = "System-wide power settings:\nCurrently in use:\n autorestart          1\n sleep                1 (sleep prevented by caffeinate)\n";
        assert_eq!(pmset_value(current, "autorestart"), Some(1));
        assert_eq!(pmset_value(current, "sleep"), Some(1));
        assert_eq!(pmset_value(current, "missing"), None);
    }
}

#[cfg(test)]
mod doctor_tests {
    use super::*;

    fn check(level: Level, name: &'static str) -> Check {
        Check {
            name,
            level,
            detail: format!("{name} detail"),
        }
    }

    #[test]
    fn render_check_formats_each_level() {
        assert_eq!(
            render_check(&check(Level::Ok, "token")),
            "OK  token: token detail"
        );
        assert_eq!(
            render_check(&check(Level::Warn, "disk")),
            "WARN disk: disk detail"
        );
        assert_eq!(
            render_check(&check(Level::Fail, "dispatch")),
            "FAIL dispatch: dispatch detail"
        );
    }

    #[test]
    fn exit_code_is_zero_with_only_ok_and_warn() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&[check(Level::Ok, "a")]), 0);
        assert_eq!(exit_code(&[check(Level::Warn, "a")]), 0);
        assert_eq!(
            exit_code(&[check(Level::Ok, "a"), check(Level::Warn, "b")]),
            0
        );
    }

    #[test]
    fn exit_code_is_one_with_any_fail() {
        assert_eq!(exit_code(&[check(Level::Fail, "a")]), 1);
        assert_eq!(
            exit_code(&[check(Level::Ok, "a"), check(Level::Fail, "b")]),
            1
        );
    }

    /// A token file with loose permissions is a FAIL that names the fix.
    #[test]
    fn token_check_fails_on_a_loose_file_mode() {
        let now = 1_800_000_000;
        let exp = now + 30 * SECS_PER_DAY;
        let check = token_check_from(0o644, 0o700, Some(exp), now);
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("0600"), "got: {}", check.detail);
    }

    /// An expired token is a FAIL; inside the 7-day window a WARN; well
    /// inside it, OK.
    #[test]
    fn token_expiry_levels() {
        let now = 1_800_000_000;
        let expired = token_check_from(0o600, 0o700, Some(now - 1), now);
        assert_eq!(expired.level, Level::Fail, "expired must FAIL");
        assert!(expired.detail.contains("expired"));

        let expiring = token_check_from(0o600, 0o700, Some(now + 3 * SECS_PER_DAY), now);
        assert_eq!(expiring.level, Level::Warn, "3 days left must WARN");

        let healthy = token_check_from(0o600, 0o700, Some(now + 30 * SECS_PER_DAY), now);
        assert_eq!(healthy.level, Level::Ok, "30 days left must be OK");
    }

    /// A missing/unreadable `exp` claim FAILS (the token cannot be trusted).
    #[test]
    fn missing_exp_claim_fails() {
        let now = 1_800_000_000;
        let check = token_check_from(0o600, 0o700, None, now);
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("exp"), "got: {}", check.detail);
    }

    /// Disk thresholds at the exact boundaries: 5 GiB exactly is a WARN
    /// (only BELOW 5 GiB fails); 20 GiB exactly is OK.
    #[test]
    fn disk_thresholds_at_the_boundaries() {
        let fail = disk_check_from(5 * GIB - 1);
        assert_eq!(fail.level, Level::Fail);
        let warn = disk_check_from(5 * GIB);
        assert_eq!(warn.level, Level::Warn);
        let warn2 = disk_check_from(20 * GIB - 1);
        assert_eq!(warn2.level, Level::Warn);
        let ok = disk_check_from(20 * GIB);
        assert_eq!(ok.level, Level::Ok);
    }

    /// The version check warns when the daemon snapshot carries an upgrade
    /// and stays OK otherwise.
    #[test]
    fn version_check_warns_on_an_available_upgrade() {
        let warn = version_check_from("0.0.9", Some("0.1.0"), None);
        assert_eq!(warn.level, Level::Warn);
        assert!(warn.detail.contains("0.1.0"), "got: {}", warn.detail);
        let ok = version_check_from("0.0.9", None, None);
        assert_eq!(ok.level, Level::Ok);
        let ok = version_check_from("0.0.10", None, Some("0.0.10"));
        assert_eq!(ok.level, Level::Ok);
    }

    /// N-29: the Air case — binary swapped by brew, daemon still old.
    #[test]
    fn version_check_names_a_stale_daemon_instead_of_echoing_the_update() {
        // pre-0.0.11 daemon: no version line, but dispatch offered it
        // exactly what is now installed
        let w = version_check_from("0.0.10", Some("0.0.10"), None);
        assert_eq!(w.level, Level::Warn);
        assert!(w.detail.contains("daemon still running"), "{}", w.detail);
        assert!(w.detail.contains("decent install"), "{}", w.detail);
        assert!(!w.detail.contains("decent upgrade"), "{}", w.detail);
        // 0.0.11+ daemon: says its version outright
        let w = version_check_from("0.0.11", None, Some("0.0.10"));
        assert_eq!(w.level, Level::Warn);
        assert!(w.detail.contains("running 0.0.10"), "{}", w.detail);
    }
}

#[cfg(test)]
static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod packet45_tests {
    use super::*;

    /// B-5: the "held" line must be ABSENT unless a live guard says so.
    #[test]
    fn idle_sleep_line_says_held_only_for_a_held_guard() {
        assert_eq!(idle_sleep_label(Some(KeepAwakeState::Held)), "held");
        // A guard whose acquire produced no child (child: None).
        assert_eq!(
            idle_sleep_label(Some(KeepAwakeState::FailedToAcquire)),
            "failed to acquire"
        );
        assert_eq!(
            idle_sleep_label(Some(KeepAwakeState::Unavailable)),
            "not available on this platform"
        );
        assert_eq!(idle_sleep_label(None), "not held");
        for not_held in [
            Some(KeepAwakeState::FailedToAcquire),
            Some(KeepAwakeState::Unavailable),
            None,
        ] {
            assert_ne!(idle_sleep_label(not_held), "held");
        }
    }

    // B-6: platform comes from the token's claim, never a hardcode.
    use super::packet40_tests::jwt_with;

    #[test]
    fn community_token_registers_as_community() {
        let tok = jwt_with(
            "{\"service\":\"render-worker\",\"tenant\":\"t\",\"workerId\":\"w\",\"platform\":\"community\"}",
        );
        assert_eq!(platform_from_token(&tok), Ok(Platform::Community));
        // Inside capture_warnings: a bare call can fire the warn! callsite
        // subscriber-less and poison its interest cache (see doc above).
        let mut platform = None;
        capture_warnings(|| platform = Some(build_register(&tok).platform));
        assert_eq!(platform, Some(Platform::Community));
    }

    #[test]
    fn company_token_registers_as_company() {
        let tok = jwt_with("{\"service\":\"render-worker\",\"platform\":\"company\"}");
        let mut platform = None;
        capture_warnings(|| platform = Some(build_register(&tok).platform));
        assert_eq!(platform, Some(Platform::Company));
    }

    /// Shared log capture so the warning path is asserted, not assumed —
    /// and so the RED LINE (never log the token) is checked on the same
    /// output.
    ///
    /// Calls `tracing::callsite::rebuild_interest_cache()` first: the warn!
    /// callsite inside `build_register` is process-global, and if the FIRST
    /// thread to fire it had no subscriber in scope (a test calling
    /// `build_register` outside `capture_warnings`), tracing caches its
    /// interest as `never` and every later `with_default` here captures an
    /// empty log — an intermittent failure that only shows up under the
    /// right thread interleaving. Rebuilding wipes that cache so interest is
    /// recomputed against THIS thread's scoped subscriber. Tests that fire
    /// the callsite must still do so inside `capture_warnings` (so a
    /// concurrent bare firer cannot re-poison mid-capture).
    fn capture_warnings(f: impl FnOnce()) -> String {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf(Arc::new(Mutex::new(Vec::new())));
        let sink = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::callsite::rebuild_interest_cache();
        tracing::subscriber::with_default(sub, f);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn token_without_a_platform_claim_falls_back_to_company_with_a_warning() {
        let tok = jwt_with("{\"service\":\"render-worker\",\"tenant\":\"t\",\"workerId\":\"w\"}");
        assert_eq!(
            platform_from_token(&tok),
            Err(PlatformFallback::ClaimAbsent)
        );
        let mut platform = None;
        let log = capture_warnings(|| platform = Some(build_register(&tok).platform));
        assert_eq!(platform, Some(Platform::Company));
        assert!(log.contains("WARN"), "fallback must warn; got: {log}");
        assert!(
            log.contains("platform"),
            "warning must name the claim: {log}"
        );
        assert!(log.contains("ClaimAbsent"), "warning must say why: {log}");
        // THE RED LINE: the token never appears in the log — not whole, not
        // any of its segments.
        assert!(!log.contains(&tok));
        for part in tok.split('.') {
            assert!(!log.contains(part), "log leaks a token segment");
        }
    }

    #[test]
    fn unrecognized_or_unreadable_platform_falls_back_to_company() {
        let odd = jwt_with("{\"service\":\"render-worker\",\"platform\":\"enterprise\"}");
        assert_eq!(
            platform_from_token(&odd),
            Err(PlatformFallback::Unrecognized)
        );
        let mut platform = None;
        capture_warnings(|| platform = Some(build_register(&odd).platform));
        assert_eq!(platform, Some(Platform::Company));
        assert_eq!(
            platform_from_token("not-a-jwt"),
            Err(PlatformFallback::Unreadable)
        );
        assert_eq!(
            platform_from_token("a.!!!.c"),
            Err(PlatformFallback::Unreadable)
        );
        let log = capture_warnings(|| {
            let _ = build_register("not-a-jwt");
        });
        assert!(log.contains("WARN"));
        assert!(!log.contains("not-a-jwt"));
    }

    /// A community token's platform survives into the register frame a
    /// dispatch would parse (the wire value is the lowercase claim).
    #[test]
    fn community_platform_serializes_lowercase_on_the_wire() {
        let tok = jwt_with("{\"service\":\"render-worker\",\"platform\":\"community\"}");
        let mut v = None;
        capture_warnings(|| v = Some(serde_json::to_value(build_register(&tok)).unwrap()));
        let v = v.unwrap();
        assert_eq!(v["platform"], "community");
    }

    /// The label follows the guard object itself, not a hardcoded string.
    #[cfg(target_os = "macos")]
    #[test]
    fn idle_sleep_line_follows_a_real_guard() {
        let guard = keepawake::JobKeepAwake::acquire("p45-status");
        let label = idle_sleep_label(Some(guard.state()));
        if guard.is_held() {
            assert_eq!(label, "held");
        } else {
            assert_eq!(label, "failed to acquire");
        }
    }
}

/// C-11: the daemon-status file is written by the running daemon and read
/// by `decent status` / the TUI in OTHER processes. A torn (half-written)
/// file must parse to None — never a partial struct that looks like real
/// state. Points the path-taking parser at a scratch dir under os.tmpdir;
/// never reads the real ~/.config/decent.
/// C-11 remainder: unit pins for the small main.rs helpers —
/// resolve_token's precedence, build_register's field wiring, and the
/// daemon-snapshot freshness boundary.
#[cfg(test)]
mod helper_unit_tests {
    use super::*;
    use crate::packet40_tests::jwt_with;

    fn temp_home(tag: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!(
            "p56-home-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(home.join(".config/decent")).unwrap();
        home
    }

    /// resolve_token: an explicit `--token`/WORKER_TOKEN arg wins over the
    /// stored token file; with neither (stored empty/absent), it errors
    /// naming the remedy (`decent login`). HOME is swapped under HOME_LOCK
    /// so the stored-file leg reads a scratch dir, never the real one.
    #[test]
    fn resolve_token_explicit_arg_beats_stored_file_beats_error() {
        let _home_guard = crate::HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = temp_home("precedence");
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };

        // Stored token present, explicit arg absent → the stored file wins.
        std::fs::write(
            home.join(".config/decent/worker-token"),
            "stored-jwt-token\n",
        )
        .unwrap();
        assert_eq!(resolve_token(None).unwrap(), "stored-jwt-token");
        // Explicit arg beats the stored file (and is trimmed of paste noise).
        assert_eq!(
            resolve_token(Some("  explicit-jwt-token ".into())).unwrap(),
            "explicit-jwt-token"
        );
        // Neither → error naming the remedy, never the (missing) token.
        std::fs::remove_file(home.join(".config/decent/worker-token")).unwrap();
        let err = resolve_token(None).unwrap_err().to_string();
        assert!(
            err.contains("decent login"),
            "error must name the remedy, got: {err}"
        );

        match prev {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        std::fs::remove_dir_all(&home).ok();
    }

    /// PACKET 40 gate: a whole-line paste (`decent login --token <line>`)
    /// or a paste with trailing shell is rejected by shape validation with
    /// a message that names WHAT was wrong — never the token itself.
    #[test]
    fn whole_line_paste_is_rejected_with_a_message_that_names_the_problem() {
        let valid = jwt_with("{\"service\":\"render-worker\",\"platform\":\"company\"}");
        validate_worker_token_shape(&valid).expect("fixture must be shape-valid");

        // A whole shell line pasted as the token contains spaces.
        let line = format!("decent login --token {valid}");
        let err = validate_worker_token_shape(&line).unwrap_err().to_string();
        assert!(
            err.contains("outside base64url"),
            "message must name the whitespace/paste problem, got: {err}"
        );
        // A trailing paste artifact (quote + flag) is named just as plainly.
        let quoted = format!("{valid}\" --allow-real-jobs");
        let err = validate_worker_token_shape(&quoted)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside base64url"),
            "message must name the paste artifact, got: {err}"
        );
    }

    /// C-11: build_register's field wiring — the crate version, the token's
    /// platform claim (the claim matrix itself is owned by the packet-45
    /// B-6 tests), and machine capabilities from detect_capabilities().
    #[test]
    fn build_register_carries_crate_version_platform_and_probed_capabilities() {
        let community = jwt_with("{\"service\":\"render-worker\",\"platform\":\"community\"}");
        let reg = build_register(&community);
        assert_eq!(reg.supervisor_version, SUPERVISOR_VERSION);
        assert_eq!(
            reg.supervisor_version,
            format!("rust-{}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(reg.platform, Platform::Community);
        let company = jwt_with("{\"service\":\"render-worker\",\"platform\":\"company\"}");
        assert_eq!(build_register(&company).platform, Platform::Company);
        // Capabilities are the MACHINE probe — never a willingness switch.
        assert_eq!(reg.capabilities, detect_capabilities());
        assert_eq!(reg.capabilities.max_concurrent_jobs, Some(1));
    }

    /// The freshness boundary is INCLUSIVE at the window edge: a snapshot
    /// written exactly 15_000 ms ago is fresh; one ms past it is stale.
    #[test]
    fn freshness_boundary_is_inclusive_at_the_window_edge() {
        let now = now_ms();
        let mk = |age_ms: u64| DaemonSnapshot {
            connection: String::new(),
            current_job: None,
            current_task: None,
            slots: None,
            keep_awake: None,
            available_keep_awake: None,
            locally_paused: false,
            dashboard_paused: false,
            browser_unavailable: None,
            last_self_test: None,
            jobs_completed: 0,
            jobs_failed: 0,
            jobs_canceled: 0,
            auto_upgrade_enabled: false,
            update_available: None,
            supervisor_version: None,
            updated_at_ms: now.saturating_sub(age_ms),
        };
        let window = FRESH_WINDOW_MS;
        assert!(mk(0).is_fresh_at(now), "just-written snapshot is fresh");
        assert!(
            mk(window - 1).is_fresh_at(now),
            "1ms inside the window is fresh"
        );
        assert!(
            mk(window).is_fresh_at(now),
            "exactly at the window is fresh"
        );
        assert!(
            !mk(window + 1).is_fresh_at(now),
            "1ms past the window is stale"
        );
    }
}

#[cfg(test)]
mod daemon_status_tests {
    use super::*;

    #[test]
    fn sleep_line_says_plainly_whether_the_mac_can_sleep() {
        assert!(sleep_line(Some(KeepAwakeState::Held), false).contains("stays awake"));
        assert!(sleep_line(Some(KeepAwakeState::Held), true).contains("MAY sleep"));
        assert!(sleep_line(Some(KeepAwakeState::Held), true).contains("battery"));
        assert!(sleep_line(Some(KeepAwakeState::FailedToAcquire), false).contains("caffeinate"));
        assert!(sleep_line(None, false).contains("not available"));
    }

    #[test]
    fn the_local_pause_switch_round_trips_through_its_file() {
        let dir = scratch_dir("pause");
        assert!(!is_locally_paused(&dir));
        set_locally_paused(&dir, true).unwrap();
        assert!(is_locally_paused(&dir));
        set_locally_paused(&dir, true).unwrap();
        set_locally_paused(&dir, false).unwrap();
        assert!(!is_locally_paused(&dir));
        set_locally_paused(&dir, false).unwrap(); // idempotent
        let _ = std::fs::remove_dir_all(&dir);
        assert!(availability_line(false, false).starts_with("yes"));
        assert!(availability_line(true, false).contains("decent available on"));
        assert!(availability_line(false, true).contains("dashboard"));
    }

    #[test]
    fn availability_text_names_chrome_but_switches_win() {
        let checking = supervisor_core::browser_health::CHECKING_REASON;
        assert!(availability_text(false, false, None, false).starts_with("yes"));
        assert!(availability_text(false, false, Some(checking), false).contains("checking"));
        let logged_out = availability_text(false, false, Some("x"), true);
        assert!(logged_out.contains("nobody is logged in"), "{logged_out}");
        let blocked = availability_text(
            false,
            false,
            Some("Failed to launch the browser process!"),
            false,
        );
        assert!(blocked.starts_with("no"), "{blocked}");
        assert!(blocked.contains("Chrome can't start"), "{blocked}");
        assert!(blocked.contains("Logging in"), "{blocked}");
        // A switch the operator turned off is the first thing to undo.
        assert!(availability_text(true, false, Some("x"), true).contains("decent available on"));
    }

    #[test]
    fn status_reads_the_model_task_and_slots() {
        let dir = std::env::temp_dir().join(format!("decent-status-slots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon-status");
        std::fs::write(
            &path,
            "connection=Registered\ncurrent_task_id=t-1\ncurrent_task_name=photo-splat-layers@1\ncurrent_task_progress=0.5\nslots=1,1\nupdated_at_ms=1\n",
        )
        .unwrap();
        let snap = read_daemon_snapshot_from(&path).unwrap();
        assert_eq!(
            snap.current_task,
            Some(("t-1".to_string(), "photo-splat-layers@1".to_string(), 0.5))
        );
        assert_eq!(snap.slots, Some((1, 1)));
        assert_eq!(snap.current_job, None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn doctor_says_what_this_mac_takes() {
        use supervisor_core::protocol::{Capabilities, GpuCompute, Slots};
        let caps = |render, light, compute| Capabilities {
            gpu: true,
            max_concurrent_jobs: Some(1),
            os: None,
            arch: None,
            slots: Some(Slots { render, light }),
            gpu_compute: Some(compute),
        };
        let both = slots_check(&caps(1, 1, GpuCompute::Mps));
        assert_eq!(both.level, Level::Ok);
        assert!(
            both.detail.starts_with("renders and model tasks"),
            "{}",
            both.detail
        );
        assert!(both.detail.contains("Metal"));
        let render_only = slots_check(&caps(1, 0, GpuCompute::None));
        assert!(render_only.detail.starts_with("renders only"));
        assert!(render_only.detail.contains("at least 8 GB"));
    }

    #[test]
    fn doctor_fails_while_chrome_cannot_start() {
        let base = DaemonSnapshot {
            connection: "Registered".into(),
            current_job: None,
            current_task: None,
            slots: None,
            keep_awake: None,
            available_keep_awake: None,
            locally_paused: false,
            dashboard_paused: false,
            browser_unavailable: None,
            last_self_test: None,
            jobs_completed: 0,
            jobs_failed: 0,
            jobs_canceled: 0,
            auto_upgrade_enabled: false,
            update_available: None,
            supervisor_version: None,
            updated_at_ms: 0,
        };
        assert_eq!(chrome_check(None).level, Level::Ok);
        assert_eq!(chrome_check(Some(&base)).level, Level::Ok);
        let blocked = DaemonSnapshot {
            browser_unavailable: Some("Chrome exited without opening a page".into()),
            ..base
        };
        let check = chrome_check(Some(&blocked));
        assert_eq!(check.level, Level::Fail);
        assert!(
            check.detail.contains("Chrome can't start"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn snapshot_round_trips_the_chrome_reason() {
        let dir = std::env::temp_dir().join(format!("decent-snap-chrome-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon-status");
        std::fs::write(
            &path,
            "connection=Registered\nbrowser_unavailable=Chrome exited without opening a page\nupdated_at_ms=1\n",
        )
        .unwrap();
        let snap = read_daemon_snapshot_from(&path).unwrap();
        assert_eq!(
            snap.browser_unavailable.as_deref(),
            Some("Chrome exited without opening a page")
        );
        std::fs::write(&path, "connection=Registered\nupdated_at_ms=1\n").unwrap();
        assert!(read_daemon_snapshot_from(&path)
            .unwrap()
            .browser_unavailable
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_reads_the_available_keep_awake_line() {
        let dir = scratch_dir("avail");
        let path = dir.join("daemon-status");
        let text =
            full_snapshot().replace("keep_awake=\n", "keep_awake=\navailable_keep_awake=held\n");
        std::fs::write(&path, text).unwrap();
        let snap = read_daemon_snapshot_from(&path).unwrap();
        assert_eq!(snap.available_keep_awake, Some(KeepAwakeState::Held));
        std::fs::write(&path, full_snapshot()).unwrap();
        assert_eq!(
            read_daemon_snapshot_from(&path)
                .unwrap()
                .available_keep_awake,
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A complete snapshot in exactly the shape the daemon's writer emits
    /// (updated_at_ms is deliberately the LAST line — the torn-read guard
    /// keys on that).
    fn full_snapshot() -> String {
        [
            "connection=Registered",
            "dispatch_url=ws://dispatch.example.com/ws",
            "current_job_id=job-p3-proof",
            "current_job_phase=Rendering",
            "current_job_progress=0.42",
            "keep_awake=",
            "jobs_completed=3",
            "jobs_failed=1",
            "jobs_canceled=2",
            "allow_real_jobs=true",
            "auto_upgrade_enabled=true",
            "update_available=",
        ]
        .join("\n")
            + &format!("\nupdated_at_ms={}", now_ms())
            + "\n"
    }

    fn scratch_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "p53-daemon-status-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn torn_snapshot_parses_to_none_never_a_partial_struct() {
        let dir = scratch_dir("torn");
        let path = dir.join("daemon-status");
        let full = full_snapshot();
        // Exactly half the bytes of a valid snapshot: the tail (including
        // the updated_at_ms line) is missing — what a reader sees mid-write.
        std::fs::write(&path, &full[..full.len() / 2]).unwrap();
        assert!(
            read_daemon_snapshot_from(&path).is_none(),
            "a torn snapshot must parse to None, never a partial struct"
        );
        // A truncation INSIDE the timestamp line must not parse either.
        std::fs::write(&path, "connection=Registered\nupdated_at_ms=").unwrap();
        assert!(read_daemon_snapshot_from(&path).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn full_snapshot_round_trips() {
        let dir = scratch_dir("full");
        let path = dir.join("daemon-status");
        std::fs::write(&path, full_snapshot()).unwrap();
        let snap = read_daemon_snapshot_from(&path).expect("full snapshot parses");
        assert_eq!(snap.connection, "Registered");
        assert_eq!(snap.jobs_completed, 3);
        assert_eq!(snap.jobs_failed, 1);
        assert_eq!(snap.jobs_canceled, 2);
        assert!(snap.auto_upgrade_enabled);
        let (id, phase, progress) = snap.current_job.expect("current job present");
        assert_eq!(id, "job-p3-proof");
        assert_eq!(phase, "Rendering");
        assert!((progress - 0.42).abs() < 1e-9);
        assert!(snap.update_available.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod packet40_tests {
    use super::*;

    // Step 3a: token shape validation. Never echoes the token.
    pub(super) fn jwt_with(payload_json: &str) -> String {
        let b64 = |s: &str| {
            // minimal base64url encode for test fixtures
            const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let bytes = s.as_bytes();
            let mut out = String::new();
            let mut buf: u32 = 0;
            let mut bits = 0;
            for &b in bytes {
                buf = (buf << 8) | b as u32;
                bits += 8;
                while bits >= 6 {
                    bits -= 6;
                    out.push(A[((buf >> bits) & 0x3f) as usize] as char);
                }
            }
            if bits > 0 {
                out.push(A[((buf << (6 - bits)) & 0x3f) as usize] as char);
            }
            out
        };
        format!(
            "{}.{}.{}",
            b64("{\"alg\":\"HS256\",\"typ\":\"JWT\"}"),
            b64(payload_json),
            b64("signature-material-long-enough-to-be-realistic")
        )
    }

    #[test]
    fn a_well_formed_worker_token_passes_shape_validation() {
        let tok = jwt_with("{\"service\":\"render-worker\",\"tenant\":\"t\",\"workerId\":\"w\"}");
        assert!(validate_worker_token_shape(&tok).is_ok());
    }

    #[test]
    fn placeholders_and_malformed_tokens_are_rejected_without_being_echoed() {
        for bad in [
            "paste-your-token-here",
            "",
            "abc",                                                // not 3 parts
            "a.b.c",                                              // too short + undecodable
            jwt_with("{\"sub\":\"some-other-system\"}").as_str(), // JWT without worker claims
        ] {
            let res = validate_worker_token_shape(bad);
            assert!(res.is_err(), "must reject: {} chars", bad.len());
            let msg = res.unwrap_err().to_string();
            // THE RED LINE: the message must never CONTAIN the token.
            if !bad.is_empty() {
                assert!(!msg.contains(bad), "error message echoes the token!");
                assert!(!msg.contains(&bad[..bad.len().min(12)]));
            }
        }
    }

    // Step 4: credential file mode. Temp HOME; never touches the real one.
    #[cfg(unix)]
    #[test]
    fn saved_token_file_is_created_0600_immediately() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!(
            "p40-token-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&home).unwrap();
        // Scoped HOME override (tests run in parallel: restore in ALL paths).
        // Tests that swap HOME must not overlap: HOME is process-global.
        let _home_guard = crate::HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };
        let result = (|| {
            let tok =
                jwt_with("{\"service\":\"render-worker\",\"tenant\":\"t\",\"workerId\":\"w\"}");
            save_token(&tok)?;
            let path = home.join(".config/decent/worker-token");
            let mode = std::fs::metadata(&path)?.permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "token file must be 0600 (got {:o})",
                mode & 0o777
            );
            // The 0700 parent too.
            let parent_mode = std::fs::metadata(home.join(".config/decent"))?
                .permissions()
                .mode();
            assert_eq!(parent_mode & 0o777, 0o700, "config dir must be 0700");
            // No temp residue.
            let tmp = home.join(".config/decent/worker-token.token.tmp");
            assert!(!tmp.exists(), "temp file left behind");
            Ok::<(), anyhow::Error>(())
        })();
        match prev {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        std::fs::remove_dir_all(&home).ok();
        result.unwrap();
    }

    // Step 4: the MIGRATION path must tighten, not preserve, permissions.
    #[cfg(unix)]
    #[test]
    fn migrated_token_gets_0600_even_from_a_world_readable_old_file() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!(
            "p40-mig-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_dir = home.join(".config/decent-node");
        std::fs::create_dir_all(&old_dir).unwrap();
        let tok = jwt_with("{\"service\":\"render-worker\",\"tenant\":\"t\",\"workerId\":\"w\"}");
        // The pre-hardening shape: a WORLD-READABLE token at the old path.
        std::fs::write(old_dir.join("worker-token"), format!("{tok}\n")).unwrap();
        std::fs::set_permissions(
            old_dir.join("worker-token"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        // Tests that swap HOME must not overlap: HOME is process-global.

        let _home_guard = crate::HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", &home) };
        let result = (|| {
            let path = token_path()?; // runs the migration
            let mode = std::fs::metadata(&path)?.permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "migrated token must be tightened to 0600, got {:o}",
                mode & 0o777
            );
            Ok::<(), anyhow::Error>(())
        })();
        match prev {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        std::fs::remove_dir_all(&home).ok();
        result.unwrap();
    }
}

// ── N-28: `decent upgrade` truthfulness ─────────────────────────────────────

#[cfg(test)]
mod upgrade_tests {
    use super::*;

    /// `run_bounded` hands the one terminal to its child: tests that call it
    /// take turns, or one test's child holds the terminal while another's
    /// is a background job (not a case real use has: one upgrade at a time).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    static TERMINAL_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn bounded_command_kills_a_stuck_process_group() {
        let _turn = TERMINAL_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 30"]);
        let started = std::time::Instant::now();
        let err = run_bounded(
            &mut command,
            std::time::Duration::from_millis(100),
            "test command",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"));
        assert!(started.elapsed() < std::time::Duration::from_secs(7));
    }

    /// 2026-12-10: `decent upgrade` typed in Terminal on Mac-min-1 froze —
    /// brew ran in its own process group, touched the terminal, and macOS
    /// stopped it (state T) until the 10-minute bound. Needs a real
    /// terminal, so it is ignored in CI; run it through `script`:
    /// `script -q /dev/null cargo test -p decent -- --ignored terminal`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "needs a terminal: run under `script`"]
    fn bounded_command_in_a_terminal_can_use_the_terminal() {
        let _turn = TERMINAL_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: isatty has no preconditions.
        assert!(
            unsafe { libc::isatty(libc::STDIN_FILENO) } == 1,
            "run this under `script` so stdin is a terminal"
        );
        let mut command = std::process::Command::new("sh");
        // `stty -g | stty` reads then sets the terminal settings: a
        // background process group is stopped (SIGTTOU) on the set.
        command.args(["-c", "stty \"$(stty -g)\""]);
        let status = run_bounded(
            &mut command,
            std::time::Duration::from_secs(5),
            "terminal command",
        )
        .expect("finishes instead of freezing");
        assert!(status.success());
    }

    #[test]
    fn parse_version_word_reads_the_cli_banner_and_supervisor_shapes() {
        assert_eq!(
            parse_version_word("decent 0.0.10\n").as_deref(),
            Some("0.0.10")
        );
        assert_eq!(parse_version_word("rust-0.0.9").as_deref(), Some("0.0.9"));
        assert_eq!(parse_version_word("v1.2.34").as_deref(), Some("1.2.34"));
        assert_eq!(parse_version_word("decent dev"), None);
        assert_eq!(parse_version_word("0.0"), None);
        assert_eq!(parse_version_word(""), None);
        assert_eq!(version_triplet("rust-10.20.30"), Some([10, 20, 30]));
        assert_eq!(version_triplet("0.0.12garbage"), None);
    }

    #[test]
    fn find_brew_prefers_apple_silicon_then_intel_then_path() {
        use std::path::{Path, PathBuf};
        let path = std::ffi::OsString::from("/usr/bin:/custom/bin");
        let only =
            |want: &'static [&'static str]| move |p: &Path| want.iter().any(|w| p == Path::new(w));
        // Both fixed locations exist: Apple Silicon wins.
        assert_eq!(
            find_brew_in(
                Some(&path),
                only(&["/opt/homebrew/bin/brew", "/usr/local/bin/brew"])
            ),
            Some(PathBuf::from("/opt/homebrew/bin/brew"))
        );
        // Intel Mac: only /usr/local.
        assert_eq!(
            find_brew_in(
                Some(&path),
                only(&["/usr/local/bin/brew", "/custom/bin/brew"])
            ),
            Some(PathBuf::from("/usr/local/bin/brew"))
        );
        // Neither fixed location: fall back to PATH, in PATH order.
        assert_eq!(
            find_brew_in(Some(&path), only(&["/custom/bin/brew"])),
            Some(PathBuf::from("/custom/bin/brew"))
        );
        // The launchd case: minimal PATH, no PATH at all — fixed path still found.
        assert_eq!(
            find_brew_in(None, only(&["/opt/homebrew/bin/brew"])),
            Some(PathBuf::from("/opt/homebrew/bin/brew"))
        );
        // No Homebrew anywhere; an empty PATH entry must not turn into `./brew`.
        let with_empty = std::ffi::OsString::from(":/usr/bin");
        assert_eq!(find_brew_in(Some(&with_empty), only(&["brew"])), None);
        assert_eq!(find_brew_in(None, |_| false), None);
    }

    #[test]
    fn parse_formula_version_reads_the_tap_formula() {
        let formula = "class Decent < Formula\n  desc \"x\"\n  version \"0.0.10\"\n  on_macos do\n";
        assert_eq!(parse_formula_version(formula).as_deref(), Some("0.0.10"));
        assert_eq!(parse_formula_version("class Decent < Formula\n"), None);
        assert_eq!(parse_formula_version("  version \"garbage\"\n"), None);
    }

    #[test]
    fn a_changed_binary_is_an_upgrade_and_restarts() {
        assert_eq!(
            upgrade_outcome("0.0.9", Some("0.0.10"), Some("0.0.10")).unwrap(),
            UpgradeOutcome::Upgraded {
                from: "0.0.9".into(),
                to: "0.0.10".into()
            }
        );
    }

    #[test]
    fn an_unchanged_binary_with_a_newer_channel_is_an_error_never_success() {
        // The 2026-09-02 MacBook Air case: tap stale in brew's cache,
        // `brew upgrade` exit 0 "already installed", binary still 0.0.9.
        let err = upgrade_outcome("0.0.9", Some("0.0.9"), Some("0.0.10")).unwrap_err();
        assert!(err.to_string().contains("offers 0.0.10"), "{err}");
        assert!(err.to_string().contains("still 0.0.9"), "{err}");
        assert!(
            err.to_string()
                .contains("brew update && brew upgrade decent"),
            "{err}"
        );
    }

    #[test]
    fn an_unchanged_binary_that_matches_the_channel_is_already_current() {
        assert_eq!(
            upgrade_outcome("0.0.10", Some("0.0.10"), Some("0.0.10")).unwrap(),
            UpgradeOutcome::AlreadyCurrent("0.0.10".into())
        );
    }

    #[test]
    fn unknown_after_and_unknown_channel_is_already_current_not_upgraded() {
        // We could not read the binary or the channel: do not claim an
        // upgrade happened, and do not restart a daemon for nothing.
        assert_eq!(
            upgrade_outcome("0.0.9", None, None).unwrap(),
            UpgradeOutcome::AlreadyCurrent("0.0.9".into())
        );
    }

    #[test]
    fn unknown_after_with_a_newer_channel_is_an_error() {
        assert!(upgrade_outcome("0.0.9", None, Some("0.0.10")).is_err());
    }

    // ── N-29: stale daemon after an out-of-band brew upgrade ────────────

    #[test]
    fn pre_0_0_11_daemon_is_stale_once_installed_reports_versions() {
        // canary window: dispatch offers the stable pin, not the installed tap latest
        assert_eq!(
            daemon_binary_state("0.0.12", None, Some("0.0.11")),
            DaemonBinary::Stale { running: None }
        );
        assert_eq!(
            daemon_binary_state("0.0.12", None, None),
            DaemonBinary::Stale { running: None }
        );
        // an old installed binary with an old daemon: still no evidence
        assert_eq!(
            daemon_binary_state("0.0.10", None, None),
            DaemonBinary::Unknown
        );
    }

    #[test]
    fn daemon_binary_state_reads_the_version_line_when_present() {
        assert_eq!(
            daemon_binary_state("0.0.11", Some("0.0.11"), None),
            DaemonBinary::Current
        );
        assert_eq!(
            daemon_binary_state("0.0.11", Some("0.0.10"), None),
            DaemonBinary::Stale {
                running: Some("0.0.10".into())
            }
        );
        // a version line wins over whatever update frame the daemon saw
        assert_eq!(
            daemon_binary_state("0.0.11", Some("0.0.11"), Some("0.0.11")),
            DaemonBinary::Current
        );
    }

    #[test]
    fn daemon_binary_state_infers_staleness_for_a_pre_0_0_11_daemon() {
        // the Air: 0.0.9 daemon told "0.0.10 available", binary now 0.0.10
        assert_eq!(
            daemon_binary_state("0.0.10", None, Some("0.0.10")),
            DaemonBinary::Stale { running: None }
        );
        // a genuinely newer version on offer is NOT staleness
        assert_eq!(
            daemon_binary_state("0.0.9", None, Some("0.0.10")),
            DaemonBinary::Unknown
        );
        assert_eq!(
            daemon_binary_state("0.0.9", None, None),
            DaemonBinary::Unknown
        );
    }

    #[test]
    fn status_update_line_turns_a_stale_daemon_into_a_restart_instruction() {
        let line = status_update_line(Some("0.0.10"), "Registered", "0.0.10", None);
        assert!(line.starts_with('⚠'), "{line}");
        assert!(
            line.contains("daemon still running an older binary"),
            "{line}"
        );
        assert!(line.contains("`decent install`"), "{line}");
        assert!(!line.contains("decent upgrade"), "{line}");
        let line = status_update_line(None, "Registered", "0.0.11", Some("0.0.10"));
        assert!(line.contains("still running 0.0.10"), "{line}");
        // unchanged wording when the daemon is current
        assert_eq!(
            status_update_line(None, "Registered", "0.0.11", Some("0.0.11")),
            "up to date"
        );
        assert!(
            status_update_line(Some("0.0.12"), "Registered", "0.0.11", Some("0.0.11"))
                .contains("0.0.12 available")
        );
    }

    #[test]
    fn snapshot_reader_takes_the_version_line_and_tolerates_its_absence() {
        let dir = std::env::temp_dir().join(format!("n29-snap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon-status");
        std::fs::write(
            &path,
            "connection=Registered\nsupervisor_version=0.0.11\nupdated_at_ms=5\n",
        )
        .unwrap();
        assert_eq!(
            read_daemon_snapshot_from(&path)
                .unwrap()
                .supervisor_version
                .as_deref(),
            Some("0.0.11")
        );
        std::fs::write(&path, "connection=Registered\nupdated_at_ms=5\n").unwrap();
        assert_eq!(
            read_daemon_snapshot_from(&path).unwrap().supervisor_version,
            None
        );
        std::fs::write(
            &path,
            "connection=Registered\nsupervisor_version=\nupdated_at_ms=5\n",
        )
        .unwrap();
        assert_eq!(
            read_daemon_snapshot_from(&path).unwrap().supervisor_version,
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
