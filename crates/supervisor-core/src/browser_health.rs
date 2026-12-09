//! CHROME HEALTH (2026-12-09) — a node never takes a job it cannot render.
//!
//! Observed on Mac-min-1: the Mac restarted after a crash, nobody logged in,
//! and the system-mode node (`decent install --system`) still registered as
//! available. Its next job failed after 8 s with "Failed to launch the
//! browser process … NSNotificationCenter connection invalid", and the job
//! was dead for the customer. After the operator logged in, the same render
//! passed.
//!
//! Three rules, all node-side (dispatch already requeues a refused job at no
//! cost, even one that had started rendering):
//!
//! 1. **The job never dies of it.** runner-core 0.3.0 starts Chrome FIRST,
//!    through Remotion's own `openBrowser` with the render's settings, and
//!    reports a failure there as `{"type":"error","kind":"browser-launch"}`
//!    — before any customer code ran, so it is the machine's fault, never
//!    the job's (a composition throwing the same text is a plain error). The
//!    node then hands the job back (`jobRejected`; dispatch requeues it with
//!    the attempt refunded) — at most once per job per node, so a job can
//!    never circle the fleet for free.
//! 2. **The node steps aside.** It refuses assignments and its heartbeat
//!    says `available: false`, so dispatch stops choosing it. `decent
//!    status`, `doctor` and the TUI say why.
//! 3. **It comes back by itself.** It runs the payload runner's SELF-TEST
//!    (`DECENT_RUNNER_SELF_TEST=1`: one tiny frame through the real render
//!    path — same runner, Chrome, settings and cleanup as a job; see
//!    `runner::run_self_test`) after 1, 2, 5, 10, then every 15 minutes, and
//!    takes jobs again on the first pass. The same self-test runs once per
//!    node start, before the first job, so a Mac that restarted logged out
//!    steps aside before taking work.
//!
//! The check is deliberately NOT a hand-made `chrome --headless` command:
//! Remotion starts Chrome with dozens of settings (graphics, sandbox,
//! keychain…), and an imitation can pass while renders fail — or, as seen on
//! 2026-12-09, pop a "Chromium Safe Storage" keychain dialog at the operator.
//!
//! State is process-global (like `keepawake`): the runner task that sees the
//! failure and the connection loop that refuses work are different tasks,
//! and there is exactly one node per process. Under test it is per thread
//! (every test runs on its own current-thread runtime).

use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::runner::{SelfTestFailureKind, SelfTestOutcome};

/// Self-test backoff while blocked: 1, 2, 5, 10 minutes, then every 15.
const BACKOFF: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
    Duration::from_secs(900),
];

/// The reason shown while the once-per-start self-test runs.
pub const CHECKING_REASON: &str = "Checking that this Mac can render";

/// The sentence `decent status` shows while blocked.
pub const BLOCKED_SENTENCE: &str =
    "Chrome can't start on this Mac, so it takes no jobs. Logging in to the Mac's desktop usually fixes it; the node checks again by itself.";

/// How many handed-back job ids a node remembers.
const HANDED_BACK_MEMORY: usize = 64;

/// What a self-test needs: the payload (its runner and self-test project)
/// and the browser the node resolved for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    pub payload_dir: PathBuf,
    pub browser: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct Blocked {
    /// Short reason, never a URL or a secret (first line of the error).
    reason: String,
    /// Self-tests tried since the block began.
    checks: usize,
    next_check: Instant,
    check_running: bool,
}

#[derive(Debug, Default)]
struct State {
    blocked: Option<Blocked>,
    /// The payload + browser the last job used, for self-tests.
    runtime: Option<Runtime>,
    /// Jobs this node already handed back (rule 1 cap), newest last.
    handed_back: Vec<String>,
    /// One line about the last self-test, for status and doctor.
    last_self_test: Option<String>,
}

#[cfg(not(test))]
static STATE: Mutex<State> = Mutex::new(State {
    blocked: None,
    runtime: None,
    handed_back: Vec::new(),
    last_self_test: None,
});

#[cfg(not(test))]
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

#[cfg(test)]
thread_local! {
    static STATE: std::cell::RefCell<State> = std::cell::RefCell::new(State::default());
}

#[cfg(test)]
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// The first line of an error, trimmed and capped, for status and logs.
fn short_reason(reason: &str) -> String {
    let first = reason
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    first.chars().take(160).collect()
}

/// Remember the payload + browser a job used, for later self-tests.
pub fn remember_runtime(payload_dir: &Path, browser: Option<&Path>) {
    with_state(|s| {
        s.runtime = Some(Runtime {
            payload_dir: payload_dir.to_path_buf(),
            browser: browser.map(Path::to_path_buf),
        })
    });
}

/// Rule 1 + 2: a job's runner reported `kind: browser-launch`. Blocks the
/// node and returns true the first time this node sees `job_id` (hand it
/// back), false after that (fail it normally — the node stays blocked).
pub fn on_browser_launch_failure(job_id: &str, reason: &str, now: Instant) -> bool {
    mark_blocked(reason, now);
    with_state(|s| {
        if s.handed_back.iter().any(|j| j == job_id) {
            return false;
        }
        if s.handed_back.len() >= HANDED_BACK_MEMORY {
            s.handed_back.remove(0);
        }
        s.handed_back.push(job_id.to_string());
        true
    })
}

/// Rule 2: block the node. Keeps an existing block's backoff position.
pub fn mark_blocked(reason: &str, now: Instant) {
    with_state(|s| {
        if s.blocked.is_none() {
            s.blocked = Some(Blocked {
                reason: short_reason(reason),
                checks: 0,
                next_check: now + BACKOFF[0],
                check_running: false,
            });
        }
    });
}

/// True while the node must not take jobs.
pub fn is_blocked() -> bool {
    with_state(|s| s.blocked.is_some())
}

/// The short reason while blocked (for status and logs).
pub fn blocked_reason() -> Option<String> {
    with_state(|s| s.blocked.as_ref().map(|b| b.reason.clone()))
}

/// One line about the last self-test (for status and doctor).
pub fn last_self_test() -> Option<String> {
    with_state(|s| s.last_self_test.clone())
}

/// Clear the block.
pub fn clear() {
    with_state(|s| s.blocked = None);
}

/// When blocked and a self-test is due and none is running, claim it and
/// return what to test (`None` inside `Some`: no payload known yet — the
/// caller lifts the block and lets the next job be the test; rule 1 catches
/// it if Chrome still cannot start).
pub fn claim_due_check(now: Instant) -> Option<Option<Runtime>> {
    with_state(|s| {
        let runtime = s.runtime.clone();
        let b = s.blocked.as_mut()?;
        if b.check_running || now < b.next_check {
            return None;
        }
        b.check_running = true;
        Some(runtime)
    })
}

/// Record a finished self-test. Passed (or a payload that cannot self-test)
/// clears the block; a failure keeps it, names the reason, and schedules the
/// next check on the backoff.
pub fn finish_check(outcome: &SelfTestOutcome, now: Instant, at: SystemTime) {
    let summary = summarize(outcome, at);
    with_state(|s| {
        s.last_self_test = Some(summary);
        match outcome {
            SelfTestOutcome::Passed { .. } | SelfTestOutcome::Unsupported(_) => s.blocked = None,
            SelfTestOutcome::Failed { message, .. } => {
                if let Some(b) = s.blocked.as_mut() {
                    b.check_running = false;
                    b.reason = short_reason(message);
                    b.checks += 1;
                    b.next_check = now + BACKOFF[b.checks.min(BACKOFF.len() - 1)];
                }
            }
        }
    });
}

/// `2026-12-09 14:03 UTC` for a time (civil-from-days, no date library).
fn utc_minute(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (hour, minute) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// One plain line about a self-test, with its time.
fn summarize(outcome: &SelfTestOutcome, at: SystemTime) -> String {
    let when = utc_minute(at);
    match outcome {
        SelfTestOutcome::Passed { wall_ms, webgpu } => format!(
            "passed in {:.1} s, WebGPU {} (at {when})",
            *wall_ms as f64 / 1000.0,
            match webgpu {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            }
        ),
        SelfTestOutcome::Failed { kind, message } => format!(
            "failed ({}): {} (at {when})",
            match kind {
                SelfTestFailureKind::BrowserLaunch => "Chrome did not start",
                SelfTestFailureKind::Render => "the test frame did not render",
                SelfTestFailureKind::Missing => "no self-test",
            },
            short_reason(message)
        ),
        SelfTestOutcome::Unsupported(why) => {
            format!("not available: {} (at {when})", short_reason(why))
        }
    }
}

/// Once per process (the daemon starts at boot): block the node until the
/// self-test of the most recently used cached payload passes, so a Mac that
/// restarted with nobody logged in steps aside BEFORE its first job.
/// Returns false (and blocks nothing) when it already ran.
pub fn begin_startup_check(runtime: Runtime, now: Instant) -> bool {
    #[cfg(not(test))]
    static RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    #[cfg(not(test))]
    if RAN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    #[cfg(test)]
    thread_local! {
        static RAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    #[cfg(test)]
    if RAN.with(|r| r.replace(true)) {
        return false;
    }
    with_state(|s| {
        s.runtime = Some(runtime);
        if s.blocked.is_none() {
            s.blocked = Some(Blocked {
                reason: CHECKING_REASON.to_string(),
                checks: 0,
                next_check: now,
                check_running: false,
            });
        }
    });
    true
}

/// The most recently used complete cache entry of `kind` under `root`
/// (by the cache's own `.last-use` record, else the directory time).
fn most_recent(root: &Path, kind: &str, marker: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root.join(kind)).ok()?;
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|dir| dir.join(marker).exists())
        .max_by_key(|dir| crate::cache::entry_last_use(dir))
}

/// What the startup self-test should use: the most recently used cached
/// payload and browser. `None` until the node has run at least one job.
pub fn find_cached_runtime(root: &Path) -> Option<Runtime> {
    let payload_dir = most_recent(root, "payloads", "decent-render-runner")?;
    let browser = most_recent(root, "browsers", "executable")
        .and_then(|dir| crate::runner::browser_executable_in(&dir).ok());
    Some(Runtime {
        payload_dir,
        browser,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        with_state(|s| *s = State::default());
    }

    fn runtime(name: &str) -> Runtime {
        Runtime {
            payload_dir: PathBuf::from(format!("/p/{name}")),
            browser: Some(PathBuf::from("/b/chrome")),
        }
    }

    fn failed(message: &str) -> SelfTestOutcome {
        SelfTestOutcome::Failed {
            kind: SelfTestFailureKind::BrowserLaunch,
            message: message.to_string(),
        }
    }

    #[test]
    fn utc_minute_formats_known_instants() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(utc_minute(at(0)), "1970-01-01 00:00 UTC");
        // 2026-12-09 12:37:05 UTC (the caller-storage test render).
        assert_eq!(utc_minute(at(1_796_819_825)), "2026-12-09 12:37 UTC");
        // A leap day.
        assert_eq!(utc_minute(at(1_709_208_000)), "2024-02-29 12:00 UTC");
    }

    #[test]
    fn short_reason_keeps_the_first_line_only() {
        let r = short_reason("\n  Failed to launch the browser process!\nstack line\nmore");
        assert_eq!(r, "Failed to launch the browser process!");
        assert!(short_reason(&"x".repeat(500)).len() <= 160);
    }

    #[test]
    fn a_launch_failure_blocks_and_hands_a_job_back_once() {
        reset();
        let t0 = Instant::now();
        assert!(on_browser_launch_failure(
            "job-a",
            "Chrome could not be started\nstack",
            t0
        ));
        assert!(is_blocked());
        assert_eq!(
            blocked_reason().as_deref(),
            Some("Chrome could not be started")
        );
        // The same job again: fail it normally, still blocked.
        assert!(!on_browser_launch_failure("job-a", "again", t0));
        assert!(is_blocked());
        assert!(on_browser_launch_failure("job-b", "again", t0));
        // Memory stays bounded.
        for i in 0..(HANDED_BACK_MEMORY * 2) {
            on_browser_launch_failure(&format!("filler-{i}"), "x", t0);
        }
        assert!(with_state(|s| s.handed_back.len()) <= HANDED_BACK_MEMORY);
        reset();
    }

    #[test]
    fn checks_follow_the_backoff_and_a_pass_clears_the_block() {
        reset();
        let t0 = Instant::now();
        remember_runtime(Path::new("/p/x"), Some(Path::new("/b/chrome")));
        mark_blocked("Chrome could not be started", t0);
        assert!(claim_due_check(t0).is_none(), "not due before 1 minute");
        let t1 = t0 + BACKOFF[0];
        assert_eq!(
            claim_due_check(t1),
            Some(Some(Runtime {
                payload_dir: PathBuf::from("/p/x"),
                browser: Some(PathBuf::from("/b/chrome"))
            }))
        );
        assert!(claim_due_check(t1).is_none(), "one check at a time");
        finish_check(&failed("still no Chrome"), t1, SystemTime::now());
        assert_eq!(blocked_reason().as_deref(), Some("still no Chrome"));
        assert!(last_self_test()
            .unwrap()
            .starts_with("failed (Chrome did not start)"));
        assert!(claim_due_check(t1 + BACKOFF[0]).is_none());
        assert!(claim_due_check(t1 + BACKOFF[1]).is_some());
        finish_check(
            &SelfTestOutcome::Passed {
                wall_ms: 1200,
                webgpu: Some(true),
            },
            t1 + BACKOFF[1],
            SystemTime::now(),
        );
        assert!(!is_blocked());
        assert!(last_self_test()
            .unwrap()
            .starts_with("passed in 1.2 s, WebGPU yes"));
        reset();
    }

    #[test]
    fn a_payload_that_cannot_self_test_lifts_the_block() {
        reset();
        let t0 = Instant::now();
        mark_blocked("x", t0);
        assert!(claim_due_check(t0 + BACKOFF[0]).is_some());
        finish_check(
            &SelfTestOutcome::Unsupported("runner-core before 0.3.0".into()),
            t0,
            SystemTime::now(),
        );
        assert!(!is_blocked());
        reset();
    }

    #[test]
    fn backoff_caps_at_fifteen_minutes() {
        reset();
        let mut t = Instant::now();
        mark_blocked("x", t);
        for _ in 0..10 {
            t += Duration::from_secs(3600);
            assert!(claim_due_check(t).is_some());
            finish_check(&failed("no"), t, SystemTime::now());
        }
        assert!(claim_due_check(t + Duration::from_secs(899)).is_none());
        assert!(claim_due_check(t + Duration::from_secs(900)).is_some());
        reset();
    }

    #[test]
    fn startup_check_blocks_once_until_the_self_test_passes() {
        reset();
        let t0 = Instant::now();
        assert!(begin_startup_check(runtime("a"), t0));
        assert_eq!(blocked_reason().as_deref(), Some(CHECKING_REASON));
        assert_eq!(claim_due_check(t0), Some(Some(runtime("a"))));
        finish_check(
            &SelfTestOutcome::Passed {
                wall_ms: 900,
                webgpu: None,
            },
            t0,
            SystemTime::now(),
        );
        assert!(!is_blocked());
        assert!(!begin_startup_check(runtime("a"), t0), "once per process");
        reset();
    }

    #[test]
    fn finds_the_most_recently_used_payload_and_browser() {
        let root = tempfile::tempdir().unwrap();
        assert!(find_cached_runtime(root.path()).is_none());
        let seed = |kind: &str, sha: &str, marker: &str, last_use: u64| {
            let dir = root.path().join(kind).join(sha);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            if marker == "executable" {
                std::fs::write(dir.join("bin/chrome"), b"").unwrap();
                std::fs::write(dir.join("executable"), "bin/chrome").unwrap();
            } else {
                std::fs::write(dir.join(marker), b"").unwrap();
            }
            std::fs::write(dir.join(".last-use"), last_use.to_string()).unwrap();
        };
        seed("payloads", "old", "decent-render-runner", 1_000);
        seed("payloads", "new", "decent-render-runner", 2_000);
        seed("browsers", "b-old", "executable", 1_000);
        seed("browsers", "b-new", "executable", 3_000);
        // A torn entry without its marker is ignored.
        std::fs::create_dir_all(root.path().join("payloads/torn")).unwrap();
        let found = find_cached_runtime(root.path()).unwrap();
        assert!(found.payload_dir.ends_with("payloads/new"));
        assert!(found
            .browser
            .unwrap()
            .ends_with("browsers/b-new/bin/chrome"));
    }
}
