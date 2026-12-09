//! CHROME HEALTH (2026-12-09) — a node never takes a job it cannot start.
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
//! 1. **The job never dies of it.** When a job ends with Remotion's
//!    "Failed to launch the browser process", the node test-starts the same
//!    Chrome itself before believing it (the text alone could come from the
//!    customer's own composition). Only if that check fails too is the job
//!    reported as `jobRejected` (not `jobFailed`), so dispatch puts it back
//!    in line with the attempt refunded. Each node hands a given job back at
//!    most once; a second time it fails normally, so a job can never circle
//!    the fleet for free.
//! 2. **The node steps aside.** The node is then not available: it refuses
//!    assignments and its heartbeat says `available: false`, so dispatch
//!    stops choosing it. `decent status` says why.
//! 3. **It comes back by itself.** While blocked it test-starts the cached
//!    Chrome (headless, `about:blank`, about a second) on a growing backoff
//!    (1, 2, 5, 10, then every 15 minutes). The first success clears the
//!    block. The same check runs once when the node registers, against the
//!    most recently used cached browser, so a Mac that restarted logged out
//!    steps aside before its first job instead of after it.
//!
//! The probe cannot prove a render would work (only a render can); a probe
//! that passes while renders still fail is caught by rule 1 again, and the
//! growing backoff keeps that loop cheap.
//!
//! State is process-global (like `keepawake`): the runner task that sees
//! the failure and the connection loop that refuses work are different
//! tasks, and there is exactly one node per process.

use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Remotion's (puppeteer's) message when Chrome did not start. Matched on
/// the runner's failure text; stable across Remotion 4.x.
const LAUNCH_FAILURE_MARKER: &str = "failed to launch the browser process";

/// Probe backoff while blocked: 1, 2, 5, 10 minutes, then every 15.
const BACKOFF: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
    Duration::from_secs(600),
    Duration::from_secs(900),
];

/// A probe that has not finished in this long counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// The reason shown while the once-per-process startup check runs.
pub const CHECKING_REASON: &str = "Checking that Chrome starts";

/// The sentence `decent status` shows while blocked.
pub const BLOCKED_SENTENCE: &str =
    "Chrome can't start on this Mac, so it takes no jobs. Logging in to the Mac's desktop usually fixes it; the node checks again by itself.";

#[derive(Debug, Clone)]
struct Blocked {
    /// Short reason, never a URL or a secret (first line of the error).
    reason: String,
    /// Probes tried since the block began.
    probes: usize,
    next_probe: Instant,
    probe_running: bool,
}

#[derive(Debug, Default)]
struct State {
    blocked: Option<Blocked>,
    /// The browser the last job resolved, for the recovery probe.
    executable: Option<PathBuf>,
    /// Jobs this node already handed back (rule 1 cap), newest last.
    handed_back: Vec<String>,
}

/// How many handed-back job ids a node remembers.
const HANDED_BACK_MEMORY: usize = 64;

#[cfg(not(test))]
static STATE: Mutex<State> = Mutex::new(State {
    blocked: None,
    executable: None,
    handed_back: Vec::new(),
});

/// Run `f` on the node's state. Under test the state is per thread: every
/// test runs on its own current-thread runtime, so a test that blocks the
/// node cannot make a neighbouring test's node refuse its jobs.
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

/// True when a runner failure means "Chrome did not start" (rule 1).
pub fn is_browser_launch_failure(reason: &str) -> bool {
    reason.to_ascii_lowercase().contains(LAUNCH_FAILURE_MARKER)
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

/// Remember the browser a job resolved, for later probes.
pub fn remember_executable(executable: &Path) {
    with_state(|s| s.executable = Some(executable.to_path_buf()));
}

/// The browser the last job resolved, if any.
pub fn current_executable() -> Option<PathBuf> {
    with_state(|s| s.executable.clone())
}

/// Rule 1 cap: true the first time this node hands `job_id` back, false
/// after that (the job then fails normally).
pub fn take_hand_back(job_id: &str) -> bool {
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

/// What to do with a job whose runner reported a browser-launch failure.
#[derive(Debug, PartialEq, Eq)]
pub enum LaunchVerdict {
    /// Chrome really can't start here and this is the first hand-back of
    /// this job on this node: send `jobRejected`, the node is blocked.
    HandBack,
    /// Chrome can't start here, but this node already handed this job back
    /// once: send `jobFailed`; the node is still blocked.
    FailBlocked,
    /// Chrome starts fine (or there is no browser to check): the error is
    /// the job's own. Send `jobFailed`; nothing is blocked.
    Fail,
}

/// Rule 1: confirm a reported launch failure with our own check.
pub async fn judge_launch_failure(job_id: &str, now: impl Fn() -> Instant) -> LaunchVerdict {
    let Some(executable) = current_executable() else {
        return LaunchVerdict::Fail;
    };
    match probe(&executable).await {
        Ok(()) => LaunchVerdict::Fail,
        Err(reason) => {
            mark_blocked(&reason, now());
            if take_hand_back(job_id) {
                LaunchVerdict::HandBack
            } else {
                LaunchVerdict::FailBlocked
            }
        }
    }
}

/// Rule 2: block the node. Keeps an existing block's backoff position.
pub fn mark_blocked(reason: &str, now: Instant) {
    with_state(|s| {
        if s.blocked.is_none() {
            s.blocked = Some(Blocked {
                reason: short_reason(reason),
                probes: 0,
                next_probe: now + BACKOFF[0],
                probe_running: false,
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

/// Clear the block (a probe passed).
pub fn clear() {
    with_state(|s| s.blocked = None);
}

/// When blocked and a probe is due and none is running, claim it: returns
/// the executable to probe (or `None` inside `Some` when no browser is
/// known — the caller then lifts the block after the backoff, letting the
/// next job be the test; rule 1 catches it if it fails again).
pub fn claim_due_probe(now: Instant) -> Option<Option<PathBuf>> {
    with_state(|s| {
        let executable = s.executable.clone();
        let b = s.blocked.as_mut()?;
        if b.probe_running || now < b.next_probe {
            return None;
        }
        b.probe_running = true;
        Some(executable)
    })
}

/// Record a finished probe. Success clears the block; failure keeps it,
/// names the probe's reason, and schedules the next probe on the backoff.
pub fn finish_probe(result: Result<(), String>, now: Instant) {
    with_state(|s| {
        let Err(reason) = result else {
            s.blocked = None;
            return;
        };
        if let Some(b) = s.blocked.as_mut() {
            b.probe_running = false;
            b.reason = short_reason(&reason);
            b.probes += 1;
            b.next_probe = now + BACKOFF[b.probes.min(BACKOFF.len() - 1)];
        }
    });
}

/// Once per process (the daemon starts at boot): block the node while the
/// cached Chrome is test-started, so a Mac that restarted with nobody
/// logged in steps aside BEFORE its first job. Returns false (and blocks
/// nothing) when it already ran or no browser is cached yet.
pub fn begin_startup_check(executable: &Path, now: Instant) -> bool {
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
        s.executable = Some(executable.to_path_buf());
        if s.blocked.is_none() {
            s.blocked = Some(Blocked {
                reason: CHECKING_REASON.to_string(),
                probes: 0,
                next_probe: now,
                probe_running: false,
            });
        }
    });
    true
}

/// The most recently used cached browser under `root/browsers`, if any.
pub fn find_cached_browser(root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root.join("browsers")).ok()?;
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        let marker = dir.join("executable");
        if !marker.exists() {
            continue;
        }
        // The cache's own last-use record (`.last-use`, touched on every
        // cache hit), else the directory time.
        let used = crate::cache::entry_last_use(&dir);
        if newest.as_ref().is_none_or(|(t, _)| used > *t) {
            newest = Some((used, dir));
        }
    }
    let (_, dir) = newest?;
    crate::runner::browser_executable_in(&dir).ok()
}

/// Rule 3: start Chrome headless on `about:blank` and wait for the page.
/// Passing = the DOM appears on stdout. Chrome is then stopped by us: it
/// prints the page within about a second but can hang ~10 s in its own
/// shutdown and exit non-zero ("Teardown watchdog expired", seen with
/// Chrome for Testing 158 on macOS), so the exit status says nothing about
/// whether it started. Never renders, never touches the network, uses a
/// throwaway profile directory.
pub async fn probe(executable: &Path) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    let profile = tempfile_dir().map_err(|e| format!("no temp dir for the Chrome check: {e}"))?;
    let result = async {
        let mut command = tokio::process::Command::new(executable);
        // Its own process group, so stopping it below also stops Chrome's
        // helper processes (renderer, GPU, crashpad), not just the parent.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .arg("--headless=new")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            // Never touch the macOS keychain: without these Chrome asks for
            // "Chromium Safe Storage" and the logged-in user gets a password
            // dialog on every check (Remotion passes the same two flags).
            .arg("--use-mock-keychain")
            .arg("--password-store=basic")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--dump-dom")
            .arg("about:blank")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Chrome could not be started: {e}"))?;
        let mut stdout = child.stdout.take().ok_or("Chrome gave no output")?;
        let read_page = async {
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stdout.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return false;
                }
                seen.extend_from_slice(&buf[..n]);
                if String::from_utf8_lossy(&seen)
                    .to_ascii_lowercase()
                    .contains("<html")
                {
                    return true;
                }
            }
        };
        let outcome = tokio::time::timeout(PROBE_TIMEOUT, read_page).await;
        // Stop the whole group: SIGKILL to the group id (= the parent's pid).
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            // SAFETY: plain kill(2) on a process group we created above.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = child.start_kill();
        let status = child.wait().await.ok();
        match outcome {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!(
                "Chrome exited ({}) without opening a page",
                status
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown status".into())
            )),
            Err(_) => Err(format!(
                "Chrome did not open a page within {} seconds",
                PROBE_TIMEOUT.as_secs()
            )),
        }
    }
    .await;
    let _ = std::fs::remove_dir_all(&profile);
    result
}

fn tempfile_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "decent-chrome-check-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset() {
        with_state(|s| *s = State::default());
    }

    #[test]
    fn recognises_remotions_launch_failure_only() {
        assert!(is_browser_launch_failure(
            "Failed to launch the browser process!\nError: Closed with 0 signal: null"
        ));
        assert!(is_browser_launch_failure(
            "runner: failed to launch the browser process"
        ));
        assert!(!is_browser_launch_failure(
            "delayRender() timed out after 30000ms"
        ));
        assert!(!is_browser_launch_failure("Composition Main not found"));
    }

    #[test]
    fn short_reason_keeps_the_first_line_only() {
        let r = short_reason("\n  Failed to launch the browser process!\nstack line\nmore");
        assert_eq!(r, "Failed to launch the browser process!");
        assert!(short_reason(&"x".repeat(500)).len() <= 160);
    }

    #[test]
    fn block_backoff_and_recovery() {
        reset();
        let t0 = Instant::now();
        assert!(!is_blocked());
        mark_blocked("Failed to launch the browser process!\nstack", t0);
        assert!(is_blocked());
        assert_eq!(
            blocked_reason().as_deref(),
            Some("Failed to launch the browser process!")
        );
        // Not due before the first backoff step.
        assert!(claim_due_probe(t0).is_none());
        let t1 = t0 + BACKOFF[0];
        remember_executable(Path::new("/x/chrome"));
        assert_eq!(claim_due_probe(t1), Some(Some(PathBuf::from("/x/chrome"))));
        // Only one probe at a time.
        assert!(claim_due_probe(t1).is_none());
        // A failed probe moves to the next step and names its reason.
        finish_probe(Err("Chrome exited without opening a page".into()), t1);
        assert!(is_blocked());
        assert_eq!(
            blocked_reason().as_deref(),
            Some("Chrome exited without opening a page")
        );
        assert!(claim_due_probe(t1 + BACKOFF[0]).is_none());
        // A second mark does not reset the block.
        mark_blocked("again", t1);
        assert_eq!(
            blocked_reason().as_deref(),
            Some("Chrome exited without opening a page")
        );
        assert!(claim_due_probe(t1 + BACKOFF[1]).is_some());
        // A passing probe clears it.
        finish_probe(Ok(()), t1 + BACKOFF[1]);
        assert!(!is_blocked());
        reset();
    }

    #[test]
    fn startup_check_blocks_once_until_the_probe_passes() {
        reset();
        let t0 = Instant::now();
        assert!(begin_startup_check(Path::new("/x/chrome"), t0));
        assert!(is_blocked());
        assert_eq!(claim_due_probe(t0), Some(Some(PathBuf::from("/x/chrome"))));
        finish_probe(Ok(()), t0);
        assert!(!is_blocked());
        // Once per process.
        assert!(!begin_startup_check(Path::new("/x/chrome"), t0));
        assert!(!is_blocked());
        reset();
    }

    #[test]
    fn a_job_is_handed_back_at_most_once_per_node() {
        reset();
        assert!(take_hand_back("job-a"));
        assert!(!take_hand_back("job-a"));
        assert!(take_hand_back("job-b"));
        for i in 0..HANDED_BACK_MEMORY {
            take_hand_back(&format!("filler-{i}"));
        }
        // The oldest are forgotten, so memory stays bounded.
        assert!(with_state(|s| s.handed_back.len()) <= HANDED_BACK_MEMORY);
        reset();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_launch_failure_is_believed_only_if_our_own_check_fails() {
        use std::os::unix::fs::PermissionsExt;
        reset();
        // No browser known: cannot confirm, so the job's own failure.
        assert_eq!(
            judge_launch_failure("j0", Instant::now).await,
            LaunchVerdict::Fail
        );
        assert!(!is_blocked());

        let dir = tempfile::tempdir().unwrap();
        // Chrome that starts fine: a composition that merely THROWS the
        // launch text must not hand back or block anything.
        let good = dir.path().join("good-chrome");
        std::fs::write(&good, "#!/bin/sh\necho '<html></html>'\n").unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o755)).unwrap();
        remember_executable(&good);
        assert_eq!(
            judge_launch_failure("j1", Instant::now).await,
            LaunchVerdict::Fail
        );
        assert!(!is_blocked());

        // Chrome that cannot start: hand back once, then fail, blocked both times.
        let bad = dir.path().join("bad-chrome");
        std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        remember_executable(&bad);
        assert_eq!(
            judge_launch_failure("j2", Instant::now).await,
            LaunchVerdict::HandBack
        );
        assert!(is_blocked());
        assert_eq!(
            judge_launch_failure("j2", Instant::now).await,
            LaunchVerdict::FailBlocked
        );
        assert!(is_blocked());
        reset();
    }

    #[test]
    fn backoff_caps_at_fifteen_minutes() {
        reset();
        let mut t = Instant::now();
        mark_blocked("Failed to launch the browser process", t);
        for _ in 0..10 {
            t += Duration::from_secs(3600);
            assert!(claim_due_probe(t).is_some());
            finish_probe(Err("no page".into()), t);
        }
        assert!(claim_due_probe(t + Duration::from_secs(899)).is_none());
        assert!(claim_due_probe(t + Duration::from_secs(900)).is_some());
        reset();
    }

    #[test]
    fn finds_the_most_recent_cached_browser() {
        let root = tempfile::tempdir().unwrap();
        assert!(find_cached_browser(root.path()).is_none());
        for (sha, rel) in [("old", "bin/old-chrome"), ("new", "bin/new-chrome")] {
            let dir = root.path().join("browsers").join(sha);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join(rel), b"").unwrap();
            std::fs::write(dir.join("executable"), rel).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            // Touch the directory so its mtime orders the two.
            std::fs::write(dir.join(".touch"), b"").unwrap();
        }
        // A torn entry without the marker is ignored.
        std::fs::create_dir_all(root.path().join("browsers/torn")).unwrap();
        let found = find_cached_browser(root.path()).unwrap();
        assert!(found.ends_with("bin/new-chrome"), "{}", found.display());
    }

    #[tokio::test]
    async fn probe_reports_a_missing_or_failing_binary() {
        let err = probe(Path::new("/nonexistent/chrome")).await.unwrap_err();
        assert!(err.contains("could not be started"), "{err}");
        // `false` exits non-zero without printing a page.
        let err = probe(Path::new("/usr/bin/false")).await.unwrap_err();
        assert!(err.contains("without opening a page"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_passes_on_the_page_even_if_chrome_hangs_on_exit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("chrome");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho '<html><head></head><body></body></html>'\nsleep 20\nexit 2\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        probe(&fake).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_never_touches_the_keychain() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let fake = dir.path().join("chrome");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\necho '<html></html>'\n",
                args.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        probe(&fake).await.unwrap();
        let seen = std::fs::read_to_string(&args).unwrap();
        assert!(seen.contains("--use-mock-keychain"), "{seen}");
        assert!(seen.contains("--password-store=basic"), "{seen}");
    }

    /// Manual: `DECENT_TEST_CHROME=<path to Chrome for Testing> cargo test
    /// -p supervisor-core real_chrome -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a real Chrome; run by hand"]
    async fn real_chrome_passes_quickly() {
        let path = std::env::var("DECENT_TEST_CHROME").expect("DECENT_TEST_CHROME");
        let started = Instant::now();
        probe(Path::new(&path)).await.unwrap();
        println!("real Chrome check passed in {:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_passes_when_the_page_is_printed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("chrome");
        std::fs::write(
            &fake,
            "#!/bin/sh\necho '<html><head></head><body></body></html>'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        probe(&fake).await.unwrap();
    }
}
