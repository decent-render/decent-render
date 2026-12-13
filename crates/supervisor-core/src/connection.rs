//! The one outbound WebSocket to the dispatch service.
//!
//! Mirrors the connection behavior of the TS reference worker
//! (driffs `scripts/spike-worker.ts`): connect with `?token=` on the URL,
//! send `register` immediately, heartbeat every 20 s, retry the initial
//! connect with a short delay (the dispatch may still be starting), and
//! process server messages inline.
//!
//! The loop accepts an [`Observability`] bundle. When channels are attached
//! (Tauri app), it emits structured status snapshots and tailable log lines.
//! When they are `None` (CLI), it falls back to `tracing` only. Both skins
//! drive the exact same code path.
//!
//! There is no `ServerMessageHandler` trait — the observation mechanism is
//! the [`Observability`] bundle alone. One mechanism, not two.
//!
//! The crate's tests for everything in this file live in the child module
//! `connection/tests.rs` (declared below as `#[cfg(test)] mod tests;`).

use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::oneshot;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use crate::protocol::{
    HeartbeatMessage, JobAcceptedMessage, JobCanceledAckMessage, JobRejectedMessage,
    NotReadyReason, RegisterMessage, RejectReason, ServerMessage, SlotCounts, WorkerMessage,
};
use crate::runner::{run_job, InFlightJob, JobOutcome};
use crate::status::{ConnectionState, JobPhase, JobStatus, LogLine, Observability};

/// Policy for handing an available supervisor update back to the process
/// owner at a structurally idle point. The core only closes the connection;
/// package-manager and service-manager work stays outside supervisor-core.
#[derive(Debug, Clone)]
pub struct AutoUpgradePolicy {
    pub quiet_period: Duration,
    /// A target whose last unattended attempt failed recently. Dispatch may
    /// repeat the notification on every reconnect; suppressing it here avoids
    /// a package-manager/restart loop while still surfacing the banner.
    pub suppressed_version: Option<String>,
    /// Remaining suppression duration at process-loop construction. The gate
    /// keeps the target and automatically re-enables it when this expires.
    pub suppressed_for: Option<Duration>,
}

#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Dispatch WebSocket URL, e.g. `ws://localhost:8790/ws`.
    pub dispatch_url: String,
    /// Worker JWT; sent as the `?token=` query parameter.
    pub token: String,
    /// Heartbeat period. The dispatch expects 20 s.
    pub heartbeat_interval: Duration,
    /// Initial-connect retries (the TS worker retries 15× at 1 s — the
    /// dispatch may start near-simultaneously with the worker).
    pub max_connect_attempts: u32,
    pub connect_retry_delay: Duration,
    /// If set, close the socket cleanly after sending this many heartbeats.
    /// Used for smoke tests; `None` runs until the server closes.
    pub heartbeat_limit: Option<u32>,
    /// Safety gate: default false refuses jobAssign. Real rendering only runs
    /// when the CLI/env opts in. This is the *initial* value — the live flag
    /// is read from `Observability::allows_real_jobs()` so the app can toggle
    /// it at runtime.
    pub allow_real_jobs: bool,
    /// PACKET 23: reconnect after a disconnect instead of returning (and, in
    /// `decent start`, exiting the process). Abrupt TLS closes (the
    /// `fly deploy` shape), RSTs and clean server closes alike loop back to a
    /// fresh connect with backoff. Terminal exits — shutdown signal,
    /// smoke-test heartbeat limit, upgrade-required close — still end the
    /// run. Tests that pin a single session's teardown set this to false.
    pub reconnect: bool,
    /// PACKET 28: base delay for the jittered exponential reconnect
    /// backoff (attempt n targets base·2^(n−1), full jitter below, capped
    /// at `reconnect_backoff_max`). The initial-connect retry loop inside
    /// a session keeps the FLAT `connect_retry_delay` — launchd/systemd
    /// restart policy owns cold-start cadence.
    pub reconnect_backoff_base: Duration,
    /// PACKET 28: hard cap on the reconnect backoff target (and thus on
    /// any jittered delay — jitter is drawn in [0, target], never above).
    /// Doubles as the healthy-session threshold: a session that stayed
    /// connected this long resets the curve.
    pub reconnect_backoff_max: Duration,
    /// None preserves the historical/manual-only behaviour byte for byte.
    pub auto_upgrade: Option<AutoUpgradePolicy>,
}

impl ConnectionConfig {
    pub fn new(dispatch_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            dispatch_url: dispatch_url.into(),
            token: token.into(),
            heartbeat_interval: Duration::from_secs(20),
            max_connect_attempts: 15,
            connect_retry_delay: Duration::from_secs(1),
            heartbeat_limit: None,
            allow_real_jobs: false,
            reconnect: true,
            reconnect_backoff_base: Duration::from_secs(1),
            reconnect_backoff_max: Duration::from_secs(60),
            auto_upgrade: None,
        }
    }

    /// The handshake request, carrying the worker token in an Authorization
    /// header rather than the query string.
    ///
    /// `?token=` put a long-lived worker credential into every proxy, CDN and
    /// platform access log along the path. Dispatch still accepts the query
    /// parameter for supervisors released before this, so a mixed fleet keeps
    /// working; nothing here needs to send both, and sending both would put the
    /// token back in the logs.
    fn handshake_request(
        &self,
    ) -> anyhow::Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = self.dispatch_url.as_str().into_client_request()?;
        let value = format!("Bearer {}", self.token);
        request.headers_mut().insert(
            "authorization",
            value
                .parse()
                .map_err(|_| anyhow!("worker token is not a valid header value"))?,
        );
        Ok(request)
    }
}

/// PACKET 40 (audit-api-ux): classify tungstenite connect errors.
/// `Error::Http(resp)` is the handshake being REFUSED at the HTTP layer —
/// auth/version policy, not reachability.
fn is_auth_rejection(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(
        rejection_status_opt(e),
        Some(reqwest::StatusCode::UNAUTHORIZED) | Some(reqwest::StatusCode::FORBIDDEN)
    )
}

fn rejection_status_opt(e: &tokio_tungstenite::tungstenite::Error) -> Option<reqwest::StatusCode> {
    match e {
        tokio_tungstenite::tungstenite::Error::Http(resp) => Some(resp.status()),
        _ => None,
    }
}

fn rejection_status(e: &tokio_tungstenite::tungstenite::Error) -> reqwest::StatusCode {
    rejection_status_opt(e).unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
}

/// Connect, register, heartbeat, and process server messages.
///
/// Returns `Ok(())` on a clean self-initiated close (heartbeat limit reached,
/// shutdown signal, or server close) or when the server closes the socket after
/// we ever connected; returns an error if the dispatch is unreachable after all
/// connect attempts.
///
/// `obs` is the sole observation surface. The CLI passes
/// `Observability::default()` (tracing-only); the Tauri app passes one with
/// status/log channels attached. There is no handler callback — everything
/// the caller needs to observe flows through `obs`.
///
/// `shutdown` is a oneshot receiver that triggers graceful shutdown: cancels
/// any in-flight job (SIGTERM runner → purge workdir), sends a Close frame,
/// and returns `Ok(())`. The CLI fires it on SIGTERM/SIGINT — without that the
/// process dies on the signal and `Drop` never runs, leaving the job workdir
/// (user content) on disk. The Tauri app fires it from the Stop button.
///
/// Why a connection session ended. `run()` treats the non-terminal
/// variants as "reconnect with backoff"; the terminal ones end the
/// process-level run (operator asked for it, or dispatch demanded an
/// upgrade a retry cannot fix).
///
/// PACKET 23: before this, every disconnect — abrupt TLS abort
/// (`peer closed connection without sending TLS close_notify`),
/// ECONNRESET, EOF mid-frame, a clean server Close, stream end —
/// returned out of `run()` and `decent start` exited with code 1 (or
/// 0). Every `fly deploy` of dispatch killed every foreground node;
/// daemon nodes survived only because launchd restarted them. There
/// was NO reconnect path to unify with: the premise "clean closes
/// already reconnect" was false. Now `run()` itself loops: one
/// session's teardown (drains any in-flight job exactly as before)
/// is followed by a fresh connect, with the same backoff the
/// initial-connect loop uses, until shutdown, heartbeat-limit, or an
/// upgrade-required close ends the run.
/// Why the process-level connection loop stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionExit {
    Shutdown,
    HeartbeatLimit,
    UpgradeRequired,
    /// A nonterminal socket close when reconnect was explicitly disabled
    /// (principally focused tests and embedders owning their own retry loop).
    Disconnected,
    /// The socket is closed and no job or teardown is in flight. The caller
    /// may now run its trusted package-manager upgrade without an assignment
    /// racing into the swap window.
    AutoUpgrade {
        version: String,
    },
}

#[derive(Debug)]
enum Disconnect {
    /// SIGTERM/SIGINT or TUI quit — run() returns Ok.
    Shutdown,
    /// Smoke-test heartbeat_limit reached — run() returns Ok.
    HeartbeatLimit,
    /// dispatch raised its minimum protocol version; retrying is
    /// pointless until the operator upgrades. run() returns Ok.
    UpgradeRequired,
    /// An available update remained continuously idle for the configured
    /// quiet period. The socket has been closed without canceling a job.
    AutoUpgrade(String),
    /// Socket died without a close handshake (TLS abort, RST, EOF
    /// mid-frame) — the fly-deploy shape. Reconnect.
    Abnormal,
    /// Server sent a clean Close (or the stream simply ended).
    /// Reconnect: dispatch redeploys also produce clean closes, and
    /// an operator restarting dispatch should not silently take
    /// every foreground node down either.
    Clean,
}

/// F4 CANCEL-ACK: the dispatch-initiated cancel currently being torn down.
/// Recorded at cancel-frame RECEIPT (the zero point of `teardown_ms`),
/// cleared when that job's terminal frame arrives. The ack itself is sent
/// only AFTER the job task (teardown + purge) is joined — never here.
#[derive(Debug, Clone)]
struct CanceledJob {
    tenant: String,
    job_id: String,
    /// The lease attempt being torn down (C-4): `CancelMessage` carries no
    /// attempt on the wire, so it comes from the in-flight record.
    attempt: Option<u32>,
    received_at: Instant,
}

impl CanceledJob {
    /// The (job, attempt) pair the suppression guard matches against.
    fn pair(&self) -> (&str, Option<u32>) {
        (self.job_id.as_str(), self.attempt)
    }
}

/// F4: the ONE shared ack decision (verify F-2 — "pin the wiring" / F2b's
/// lesson: a decision that exists in two code paths gets mutated in both).
/// BOTH emission sites — the live suppression branch and the
/// disconnect-drain — ask this same predicate: only a FAILED terminal is an
/// ack. The cancel's teardown kills the runner, so any failure IS the
/// teardown's outcome; a COMPLETED job (the cancel-after-done race) was
/// never stopped, has no teardown to witness, and already purged on its
/// success path — acking it would fabricate a stop and silently deflate the
/// complete-race rate Q19-iv measures.
/// CHROME HEALTH, once a second: start a due self-test, and mirror the
/// block and the last self-test into the status (one log line per change).
fn browser_health_tick(obs: &Observability) {
    use crate::browser_health as bh;
    bh::watch_session(Instant::now(), || !crate::mac_session::nobody_logged_in());
    if let Some(runtime) = bh::claim_due_check(Instant::now()) {
        match runtime {
            Some(runtime) => {
                tokio::spawn(async move {
                    let outcome = crate::runner::run_self_test(
                        &runtime.payload_dir,
                        runtime.browser.as_deref(),
                    )
                    .await;
                    tracing::info!(?outcome, "self-test finished");
                    bh::finish_check(&outcome, Instant::now(), std::time::SystemTime::now());
                });
            }
            // No payload known to test: lift the block and let the next job
            // be the test (a launch failure blocks again).
            None => bh::finish_check(
                &crate::runner::SelfTestOutcome::Unsupported(
                    "no runner package on this Mac yet".to_string(),
                ),
                Instant::now(),
                std::time::SystemTime::now(),
            ),
        }
    }
    let now_blocked = bh::blocked_reason();
    let last = bh::last_self_test();
    let mut changed = None;
    obs.update_status(|s| {
        if s.browser_unavailable != now_blocked {
            changed = Some((s.browser_unavailable.is_some(), now_blocked.clone()));
            s.browser_unavailable = now_blocked.clone();
        }
        if s.last_self_test != last {
            s.last_self_test = last.clone();
        }
    });
    match changed {
        Some((_, Some(reason))) if reason == bh::CHECKING_REASON => {}
        Some((_, Some(reason))) => obs.log(LogLine::warn(format!(
            "Not taking renders: Chrome can't start on this Mac ({reason})"
        ))),
        Some((true, None)) => obs.log(LogLine::info(
            "This Mac can render — taking jobs".to_string(),
        )),
        _ => {}
    }
}

fn cancel_ack_predicate(outcome: JobOutcome) -> bool {
    matches!(outcome, JobOutcome::Failed)
}

/// F4 CANCEL-ACK: build the acknowledgement frame for a teardown that just
/// completed. `teardown_ms` = cancel receipt → process-tree dead + purge done
/// (the witness measurement). A lease assigned without an attempt is acked
/// as attempt 1 — exactly what dispatch's `assignmentAttempt` assumes for
/// attempt-less leases.
fn cancel_ack_for(canceled: &CanceledJob) -> WorkerMessage {
    WorkerMessage::JobCanceledAck(JobCanceledAckMessage {
        tenant: canceled.tenant.clone(),
        job_id: canceled.job_id.clone(),
        attempt: canceled.attempt.unwrap_or(1),
        teardown_ms: Some(
            Instant::now()
                .duration_since(canceled.received_at)
                .as_millis() as u64,
        ),
    })
}

/// F4 CANCEL-ACK (at-least-once): queue an ack that could not be sent on a
/// live socket. Flushed after the next session's register frame; dispatch's
/// idempotent `(jobId, attempt)` predicate absorbs any duplicate. Bounded:
/// every entry requires a real prior jobAssign + cancel, so legitimate
/// traffic stays far below the cap — this only guards pathological peers.
fn queue_pending_cancel_ack(pending: &mut Vec<JobCanceledAckMessage>, canceled: &CanceledJob) {
    const MAX_PENDING_CANCEL_ACKS: usize = 32;
    if pending.len() >= MAX_PENDING_CANCEL_ACKS {
        tracing::warn!(
            job_id = %canceled.job_id,
            pending = pending.len(),
            "pending cancel-ack queue over cap — dropping this ack (the heartbeat job-count backstop covers the residue)"
        );
        return;
    }
    pending.push(match cancel_ack_for(canceled) {
        WorkerMessage::JobCanceledAck(ack) => ack,
        _ => unreachable!("cancel_ack_for builds a JobCanceledAck"),
    });
}

/// F4 CANCEL-ACK (disconnect-drain leg, hoisted to module scope so its gate
/// is directly pinnable — verify F-2): queue the ack for a dispatch-canceled
/// job whose teardown finished after the socket died (its terminal frame
/// goes unread, so it never reaches the live suppression branch). A panicked
/// task has an unproven teardown — `Err` (JoinError) never acks — and `Ok`
/// outcomes go through the SHARED cancel_ack_predicate, the same one the
/// live suppression site gates on. This drain predicate was previously a
/// second, unpinned implementation of the same decision: letting it ack
/// `Complete` left 156/156 tests green (verify R2).
fn queue_drained_cancel_ack(
    canceled: Option<CanceledJob>,
    outcome: Result<JobOutcome, tokio::task::JoinError>,
    pending_cancel_acks: &mut Vec<JobCanceledAckMessage>,
) {
    let Some(canceled) = canceled else {
        return;
    };
    let Ok(outcome) = outcome else {
        return;
    };
    if !cancel_ack_predicate(outcome) {
        return;
    }
    queue_pending_cancel_ack(pending_cancel_acks, &canceled);
}

/// Pure state machine for the quiet-idle handoff. `run_session` owns it in
/// the same event loop that owns `in_flight`, so an assignment cannot slip
/// between an external "looks idle" check and the socket close.
#[derive(Debug)]
struct AutoUpgradeGate {
    policy: Option<AutoUpgradePolicy>,
    target: Option<String>,
    idle_since: Option<Instant>,
    suppressed_until: Option<Instant>,
}

impl AutoUpgradeGate {
    fn new(policy: Option<AutoUpgradePolicy>) -> Self {
        Self::new_at(policy, Instant::now())
    }

    fn new_at(policy: Option<AutoUpgradePolicy>, now: Instant) -> Self {
        let suppressed_until = policy
            .as_ref()
            .and_then(|p| p.suppressed_for)
            .and_then(|duration| now.checked_add(duration));
        Self {
            policy,
            target: None,
            idle_since: None,
            suppressed_until,
        }
    }

    fn announce(&mut self, version: String) {
        // Dispatch may repeat the same notice. Only a NEW target resets the
        // accumulated idle window; repetition must not defer forever.
        if self.target.as_deref() != Some(version.as_str()) {
            self.target = Some(version);
            self.idle_since = None;
        }
    }

    fn mark_busy(&mut self) {
        self.idle_since = None;
    }

    fn observe(&mut self, enabled: bool, idle: bool, now: Instant) {
        let target_suppressed = self
            .policy
            .as_ref()
            .and_then(|p| p.suppressed_version.as_deref())
            == self.target.as_deref()
            && self.suppressed_until.is_some_and(|until| now < until);
        if self.policy.is_none() || self.target.is_none() || target_suppressed || !enabled || !idle
        {
            self.idle_since = None;
            return;
        }
        self.idle_since.get_or_insert(now);
    }

    fn ready(&self, now: Instant) -> Option<String> {
        let policy = self.policy.as_ref()?;
        let since = self.idle_since?;
        (now.saturating_duration_since(since) >= policy.quiet_period)
            .then(|| self.target.clone())?
    }
}

/// C-4 (audit T-15): does this terminal frame belong to the in-flight job?
/// Both the job id AND the attempt must match — dispatch requeues a failed
/// or refunded job as attempt+1 of the SAME job id, so a terminal frame for
/// attempt N (a draining teardown from an earlier cancel, or any late
/// frame) must never clear an in-flight attempt N+1: that would drop the
/// JoinHandle un-awaited (the strand packet 5 exists to prevent), show the
/// node idle while a render runs, and remove the busy rejection that
/// protects it. Attempt equality is `Option<u32>` equality: a frame WITHOUT
/// an attempt matches only an in-flight job WITHOUT an attempt.
/// The (job id, attempt) pair of a slot's job, for [`frame_is_for`].
fn pair_of(slot: &Option<InFlightJob>) -> Option<(&str, Option<u32>)> {
    slot.as_ref().map(|j| (j.job_id.as_str(), j.attempt))
}

fn frame_is_for(
    in_flight: Option<(&str, Option<u32>)>,
    job_id: &str,
    attempt: Option<u32>,
) -> bool {
    match in_flight {
        Some((in_flight_id, in_flight_attempt)) => {
            in_flight_id == job_id && in_flight_attempt == attempt
        }
        None => false,
    }
}

/// The largest memory budget this node accepts for one model task: half
/// the Mac's memory (an 8 GB Mac: 4096 MB, above the photo-to-splat task's
/// measured 3.1 GB peak), or `DECENT_LIGHT_MEMORY_MB`. The task's own
/// budget is then enforced by the memory guard (`task_job`).
fn light_memory_allowance_mb() -> u64 {
    if let Some(mb) = std::env::var("DECENT_LIGHT_MEMORY_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return mb;
    }
    crate::capabilities::physical_memory_bytes()
        .map(|b| b / (2 * 1024 * 1024))
        .unwrap_or(0)
}

/// What a heartbeat says about readiness; a change is sent at once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Readiness {
    /// Renders (unchanged meaning, and all an older dispatch reads).
    available: bool,
    not_ready_reason: Option<NotReadyReason>,
    /// Model tasks (0.1.0); `None` on a node without a light slot.
    light_available: Option<bool>,
}

impl Readiness {
    /// The dashboard pause is not echoed in heartbeats, but applies to both slots here.
    fn should_keep_awake(&self, dashboard_paused: bool) -> bool {
        !dashboard_paused && (self.available || self.light_available == Some(true))
    }
}

/// SLOTS (0.1.0): renders need the switches on, Chrome able to start and a
/// render slot; model tasks need the switches on and a light slot. A Mac at
/// the login window cannot render but can still run a model task (measured
/// on Mac-min-1, 2026-12-10). The dashboard switch is dispatch's own state.
fn readiness(obs: &Observability, slots: crate::protocol::Slots) -> Readiness {
    let locally_paused = obs.locally_paused();
    let not_ready_reason = crate::browser_health::not_ready_reason(locally_paused);
    Readiness {
        available: slots.render > 0 && not_ready_reason.is_none(),
        not_ready_reason,
        light_available: (slots.light > 0).then_some(!locally_paused),
    }
}

fn heartbeat_message(
    register: &RegisterMessage,
    current_job_count: u32,
    busy: SlotCounts,
    readiness: &Readiness,
) -> WorkerMessage {
    WorkerMessage::Heartbeat(HeartbeatMessage {
        tenant: register.tenant.clone(),
        current_job_count,
        // Paused here, or Chrome cannot start (CHROME HEALTH): either way
        // dispatch must not choose this node for a render.
        available: Some(readiness.available),
        // And why, so the Macs page can say it (2026-12-09).
        not_ready_reason: readiness.not_ready_reason,
        // Older nodes sent neither; a node without a light slot still
        // reports its busy render slot.
        busy: Some(busy),
        light_available: readiness.light_available,
    })
}

/// One connect-serve-disconnect session, ending in a [`Disconnect`].
///
/// All in-flight-job draining semantics live here and are unchanged from the
/// packet-5 era: whichever way the socket dies, the session does not return
/// until the render tree is dead and the workdir purged.
///
/// `run()` (below) calls this in a loop when `config.reconnect` is set.
/// Sleep detection (2026-12-08). `std::time::Instant` on macOS does not
/// advance while the Mac sleeps; the wall clock does. A wall-clock step
/// much larger than the monotonic step between two observations means the
/// machine was asleep in between.
pub(crate) mod sleep_watch {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime};

    /// A gap below this is clock noise or an NTP step, not sleep.
    pub(crate) const SLEEP_GAP: Duration = Duration::from_secs(30);

    static LAST: Mutex<Option<(Instant, SystemTime)>> = Mutex::new(None);
    /// A sleep that `touch()` saw and the next register has not reported yet.
    /// `touch()` records "now" as it detects the sleep, so without this the
    /// reconnect that the detection triggers would compare against that fresh
    /// mark and never say "sleep" (review finding on fde8c88).
    static UNREPORTED_SLEEP: AtomicBool = AtomicBool::new(false);

    /// Pure core: did the machine sleep between `then` and `now`?
    pub(crate) fn slept_between(then: (Instant, SystemTime), now: (Instant, SystemTime)) -> bool {
        let mono = now.0.saturating_duration_since(then.0);
        let wall = now.1.duration_since(then.1).unwrap_or(Duration::ZERO);
        wall.saturating_sub(mono) > SLEEP_GAP
    }

    /// Record "alive now"; true when the machine slept since the last touch.
    pub(crate) fn touch() -> bool {
        let now = (Instant::now(), SystemTime::now());
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let slept = last.is_some_and(|then| slept_between(then, now));
        *last = Some(now);
        if slept {
            UNREPORTED_SLEEP.store(true, Ordering::SeqCst);
        }
        slept
    }

    /// For the reconnect register: did the machine sleep since the last
    /// report? True when it slept since the last touch (the socket error won
    /// the race), or when a touch saw a sleep that no register has reported
    /// yet (the tick won). Consumes the unreported sleep.
    pub(crate) fn take_sleep_for_register() -> bool {
        let now = (Instant::now(), SystemTime::now());
        let since_touch = LAST
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|then| slept_between(then, now));
        let seen_by_touch = UNREPORTED_SLEEP.swap(false, Ordering::SeqCst);
        since_touch || seen_by_touch
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_sleep_seen_by_the_tick_reaches_exactly_one_register() {
            // The tick path: touch() saw the sleep and moved LAST to "now",
            // so only the unreported flag can carry it to the register.
            UNREPORTED_SLEEP.store(true, Ordering::SeqCst);
            assert!(take_sleep_for_register(), "the reconnect must say sleep");
            assert!(!take_sleep_for_register(), "and only once");
        }

        #[test]
        fn a_wall_clock_jump_beyond_the_monotonic_clock_is_sleep() {
            let i = Instant::now();
            let w = SystemTime::now();
            // 10 s awake: both clocks moved 10 s.
            assert!(!slept_between(
                (i, w),
                (i + Duration::from_secs(10), w + Duration::from_secs(10))
            ));
            // Asleep 40 min: monotonic 5 s, wall 40 min.
            assert!(slept_between(
                (i, w),
                (i + Duration::from_secs(5), w + Duration::from_secs(2400))
            ));
            // A 20 s NTP step forward is not sleep.
            assert!(!slept_between(
                (i, w),
                (i + Duration::from_secs(5), w + Duration::from_secs(25))
            ));
            // Wall clock stepped BACK: never sleep.
            assert!(!slept_between(
                (i, w + Duration::from_secs(100)),
                (i + Duration::from_secs(5), w)
            ));
        }
    }
}

// Eight inputs: the session's config and identity plus the four pieces of
// state that outlive one session (shutdown, sweep keys, cancel acks,
// keep-awake). Bundling them in a struct would only rename them.
#[allow(clippy::too_many_arguments)]
async fn run_session(
    config: &ConnectionConfig,
    request: &tokio_tungstenite::tungstenite::handshake::client::Request,
    register: &RegisterMessage,
    obs: &Observability,
    shutdown: &mut oneshot::Receiver<()>,
    protected_keys: &mut Vec<String>,
    pending_cancel_acks: &mut Vec<JobCanceledAckMessage>,
    keep_awake: &mut ReconnectKeepAwake,
) -> anyhow::Result<Disconnect> {
    // Initialize status snapshot with identity + dispatch URL.
    obs.update_status(|s| {
        s.connection = ConnectionState::Connecting;
        s.dispatch_url = Some(config.dispatch_url.clone());
        s.node_identity = Some(crate::status::NodeIdentity::from_register_fields(
            &register.chip,
            match register.platform {
                crate::protocol::Platform::Company => "company",
                crate::protocol::Platform::Community => "community",
            },
            &register.supervisor_version,
        ));
        s.allow_real_jobs = obs.allows_real_jobs();
        s.auto_upgrade_enabled = obs.auto_upgrade_enabled();
        s.last_error = None;
        // Optimistic: assume up to date until dispatch says otherwise. Cleared
        // on every connect so a freshly-upgraded node stops showing a stale
        // "update available" once it matches the latest.
        s.update_available = None;
    });

    // Initial-connect retry loop (mirrors spike-worker.ts MAX_CONNECT_ATTEMPTS).
    let mut attempts = 0u32;
    let ws = loop {
        attempts += 1;
        // Shutdown must be honoured while we are still trying to connect. With
        // `max_connect_attempts` retries this loop can run for many seconds, and
        // a node signalled during it (machine shutdown while dispatch is
        // unreachable) would otherwise be killed outright rather than exiting.
        // No job can be in flight yet, so there is nothing to purge — this is
        // about exiting cleanly instead of dying on the signal.
        let connect = tokio::select! {
            biased;
            _ = &mut *shutdown => {
                tracing::info!("shutdown signal received before connect — exiting");
                obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                return Ok(Disconnect::Shutdown);
            }
            result = connect_with_timeout(connect_async(request.clone()), CONNECT_TIMEOUT) => result,
        };
        match connect {
            Ok((ws, _resp)) => break ws,
            // PACKET 40 (audit-api-ux): an HTTP-level rejection (401/403)
            // is NOT "dispatch unreachable" — retrying it 15 times sends
            // the operator to debug their network when the token is bad or
            // revoked. Fail fast, name the real cause.
            Err(e) if is_auth_rejection(&e) => {
                let msg = format!(
                    "Dispatch rejected this node's credentials (HTTP {}): the worker token                      is invalid, expired, or revoked. Re-run `decent login` with a fresh                      token. (Retrying will not help.)",
                    rejection_status(&e)
                );
                tracing::error!(status = %rejection_status(&e), "auth rejected at connect");
                obs.update_status(|s| {
                    s.connection = ConnectionState::Disconnected;
                    s.last_error = Some(msg.clone());
                });
                obs.log(LogLine::error(&msg));
                return Err(e).context(msg);
            }
            Err(e) if attempts < config.max_connect_attempts => {
                tracing::info!(
                    attempt = attempts,
                    max = config.max_connect_attempts,
                    error = %e,
                    "dispatch not reachable yet — retrying"
                );
                obs.log(LogLine::warn(format!(
                    "Dispatch unreachable (attempt {}/{}), retrying…",
                    attempts, config.max_connect_attempts
                )));
                tokio::select! {
                    biased;
                    _ = &mut *shutdown => {
                        tracing::info!("shutdown signal received while retrying — exiting");
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        return Ok(Disconnect::Shutdown);
                    }
                    _ = tokio::time::sleep(config.connect_retry_delay) => {}
                }
            }
            Err(e) => {
                let msg = format!(
                    "Failed to connect to dispatch after {} attempts: {e}",
                    config.max_connect_attempts
                );
                obs.update_status(|s| {
                    s.connection = ConnectionState::Disconnected;
                    s.last_error = Some(msg.clone());
                });
                obs.log(LogLine::error(&msg));
                // Initial-connect failure stays a hard error: a node that
                // cannot reach dispatch AT ALL should surface exit 1 to
                // launchd/systemd, whose restart policy owns cold-start
                // retries. Reconnect-on-disconnect (run(), below) is about a
                // node that WAS connected.
                return Err(e).with_context(|| msg);
            }
        }
    };
    tracing::info!(url = %config.dispatch_url, "connected to dispatch");
    obs.update_status(|s| s.connection = ConnectionState::Connected);
    obs.log(LogLine::info("Connected to dispatch"));

    // Startup sweeps (ITEM 3, D-11): SIGKILL/power-loss killed a previous
    // supervisor before WorkDir::Drop could run, orphaning job workdirs
    // (customer content) under the temp dir. Once we are connected — and
    // before any job can be assigned — remove abandoned ones. The sweep's
    // own safety rule (pid-liveness for supervisor dirs, age gate for
    // runner dirs) is what keeps a live sibling supervisor's workdir safe.
    // Both sweeps are blocking directory I/O: they run on the blocking
    // pool, not the async runtime (D-11), and are awaited to completion so
    // the ordering guarantee — swept before the register frame is sent —
    // is unchanged.
    let swept = match tokio::task::spawn_blocking(crate::sweep::sweep_stale_workdirs).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(error = %e, "startup workdir sweep join failed");
            0
        }
    };
    if swept > 0 {
        obs.log(LogLine::info(format!(
            "Swept {swept} abandoned job workdir(s) left by a hard-killed supervisor"
        )));
    }

    // Cache LRU sweep (2.9, packet 17): enforce the size cap at startup,
    // before any jobAssign can arrive. On the FIRST connect nothing has been
    // seen, so the protected set is empty — but on a RECONNECT the caller
    // hands back the cache keys of the jobs this supervisor has already run
    // (D-10): an empty set here would let the sweep evict a payload/browser
    // this very node may be re-assigned the moment it re-registers (and, on
    // a machine with more than one supervisor sharing a worker root, one a
    // SIBLING is still using — the cache sweep has no pid-liveness rule of
    // its own; the protected set is the only thing standing between an LRU
    // pass and a live artifact). This is also the sweep that eventually
    // reclaims the pre-eviction residue (old test-* dirs and every
    // superseded payload/browser/bundle) on real nodes.
    let sweep_keys = protected_keys.clone();
    let sweep =
        tokio::task::spawn_blocking(move || crate::cache::sweep_node_caches(&sweep_keys)).await;
    match sweep {
        Ok(Ok(out)) if out.evicted > 0 || !protected_keys.is_empty() => {
            // Surface evictions on the status log (TUI log pane + daemon log)
            // — packet 20: an operator should see the cache being reclaimed
            // without reading tracing output. D-10: the protected count rides
            // along — after a job ran, a reconnect sweep reporting an EMPTY
            // protected set is exactly the bug this line exposes.
            obs.log(LogLine::info(format!(
                "Cache sweep: {} entries, {} -> {} bytes ({} evicted, {} protected)",
                out.entries,
                out.bytes_before,
                out.bytes_after,
                out.evicted,
                protected_keys.len()
            )));
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "startup cache sweep failed"),
        Err(e) => tracing::warn!(error = %e, "startup cache sweep join failed"),
    }

    let (mut sink, mut stream) = ws.split();

    let send = |msg: WorkerMessage| -> Utf8Bytes {
        let frame = serde_json::to_string(&msg).expect("worker messages always serialize");
        tracing::info!(frame = %frame, "→ send");
        Utf8Bytes::from(frame)
    };
    let emit = |obs: &Observability, frame: &WorkerMessage| match frame {
        WorkerMessage::JobProgress(p) => {
            obs.update_status(|s| {
                if let Some(task) = s.current_task.as_mut().filter(|t| t.id == p.job_id) {
                    task.progress = p.progress;
                } else if let Some(job) = &mut s.current_job {
                    job.progress = p.progress;
                }
            });
        }
        WorkerMessage::TaskComplete(c) => {
            obs.update_status(|s| {
                if s.current_task.as_ref().is_some_and(|t| t.id == c.job_id) {
                    s.current_task = None;
                }
                s.jobs_completed += 1;
            });
            obs.log(LogLine::info(format!(
                "Task {} complete: {} of {} items",
                c.job_id,
                c.metrics.items_done,
                c.items.len()
            )));
        }
        WorkerMessage::JobFailed(f)
            if obs
                .borrow_status()
                .current_task
                .as_ref()
                .is_some_and(|t| t.id == f.job_id) =>
        {
            obs.update_status(|s| {
                if s.current_task
                    .as_ref()
                    .is_some_and(|t| t.phase == JobPhase::Canceled)
                {
                    s.jobs_canceled += 1;
                } else {
                    s.jobs_failed += 1;
                }
                s.current_task = None;
            });
            obs.log(LogLine::warn(format!(
                "Task {} failed: {}",
                f.job_id, f.reason
            )));
        }
        WorkerMessage::JobComplete(c) => {
            obs.update_status(|s| {
                s.current_job = None;
                s.jobs_completed += 1;
            });
            obs.log(LogLine::info(format!("Job {} complete", c.job_id)));
        }
        WorkerMessage::JobFailed(f) => {
            obs.update_status(|s| {
                if let Some(job) = &s.current_job {
                    if job.id == f.job_id && job.phase != JobPhase::Canceled {
                        s.jobs_failed += 1;
                    } else if job.id == f.job_id && job.phase == JobPhase::Canceled {
                        s.jobs_canceled += 1;
                    }
                }
                s.current_job = None;
            });
            obs.log(LogLine::warn(format!(
                "Job {} failed: {}",
                f.job_id, f.reason
            )));
        }
        WorkerMessage::JobRejected(r) => {
            // CHROME HEALTH: the runner handed a started job back because
            // Chrome did not start. Refusals of jobs that never started
            // carry another job id (or none is current) and change nothing.
            let mut handed_back = false;
            let blocked = crate::browser_health::is_blocked();
            obs.update_status(|s| {
                if blocked && s.current_job.as_ref().is_some_and(|j| j.id == r.job_id) {
                    s.current_job = None;
                    handed_back = true;
                }
            });
            if handed_back {
                obs.log(LogLine::warn(format!(
                    "Job {} handed back to the farm: Chrome could not start on this Mac",
                    r.job_id
                )));
            }
        }
        _ => {}
    };

    // PACKET 37: a failed send is a DEAD SOCKET, not a session error to
    // propagate — `?` here skipped drain_in_flight_jobs (stranding a
    // mid-grace render tree) and bypassed the packet-23 reconnect design.
    // This is the register frame, before any job exists, so there is
    // nothing to drain yet — the reconnect path is what matters.
    if sink
        .send(Message::Text(send(WorkerMessage::Register(
            register.clone(),
        ))))
        .await
        .is_err()
    {
        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
        obs.log(LogLine::warn(
            "Register send failed — reconnecting".to_string(),
        ));
        return Ok(Disconnect::Abnormal);
    }

    obs.update_status(|s| s.connection = ConnectionState::Registered);
    // CHROME HEALTH: once per process, run the cached payload's self-test
    // (one test frame) before the first job, so a Mac that restarted with
    // nobody logged in steps aside here instead of failing its first job.
    // Not under test: the tests' fake payloads have no self-test (the
    // pieces are tested in browser_health and runner).
    #[cfg(not(test))]
    if let Some(runtime) = crate::runner::worker_root()
        .ok()
        .and_then(|root| crate::browser_health::find_cached_runtime(&root))
    {
        if crate::browser_health::begin_startup_check(runtime, Instant::now()) {
            obs.log(LogLine::info(
                "Checking that this Mac can render (one test frame)".to_string(),
            ));
        }
    }
    browser_health_tick(obs);
    // The dashboard switch is dispatch's state, not ours: every register
    // starts from "not paused by the dashboard", and a dispatch that holds
    // this device paused says so with `ping{available:false}` right after
    // the register. Otherwise a resume made while the node was offline would
    // never arrive and the node would stay paused until a restart.
    if obs.dashboard_paused() {
        obs.set_dashboard_paused(false);
    }
    let slots = register
        .capabilities
        .slots
        .unwrap_or(crate::protocol::Slots {
            render: 1,
            light: 0,
        });
    // Either slot can keep the Mac out of system sleep (mains power only).
    // Reconcile with the same readiness snapshot we send to dispatch.
    // The hold lives in `run_until_exit`, not here, so a
    // reconnect does NOT drop it: on 2026-12-10 a dispatch redeploy dropped
    // the old per-session guard, the idle Mac slept within seconds, and the
    // node stayed offline. A paused node lets the Mac sleep at once; a node
    // that cannot get back to dispatch lets it sleep after
    // KEEP_AWAKE_RECONNECT_GRACE.
    keep_awake.registered(readiness(obs, slots).should_keep_awake(obs.dashboard_paused()));
    let mut availability_tick = tokio::time::interval(Duration::from_secs(1));
    availability_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    sleep_watch::touch();
    obs.log(LogLine::info(format!(
        "Registered as {} ({:?})",
        register.chip, register.platform
    )));

    // F4 CANCEL-ACK (at-least-once flush): acks queued while the socket was
    // dead — a teardown that completed mid-disconnect, whose suppressed
    // terminal frame nobody read — go out right after the next live
    // register. WS is ordered, so dispatch sees them after this node
    // re-registered; the idempotent (jobId, attempt) predicate absorbs the
    // rare duplicate (a send that succeeded at the socket layer but was
    // lost to a dispatch crash mid-handling is backstopped by the heartbeat
    // job count, not re-sent forever).
    while let Some(ack) = pending_cancel_acks.first().cloned() {
        tracing::info!(job_id = %ack.job_id, attempt = ack.attempt, "flushing queued jobCanceledAck after register");
        if sink
            .send(Message::Text(send(WorkerMessage::JobCanceledAck(ack))))
            .await
            .is_err()
        {
            break; // socket died again mid-flush — retry on the next session
        }
        pending_cancel_acks.remove(0);
    }

    // First heartbeat one full interval after register, then periodic.
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + config.heartbeat_interval,
        config.heartbeat_interval,
    );
    // Short polling cadence, long eligibility window. The gate itself uses
    // the configured quiet period; 250ms merely bounds handoff latency and
    // keeps tests fast without adding another cross-task control channel.
    let mut auto_upgrade_tick = tokio::time::interval(Duration::from_millis(250));
    auto_upgrade_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut auto_upgrade_gate = AutoUpgradeGate::new(config.auto_upgrade.clone());
    let mut heartbeats_sent = 0u32;
    let (worker_tx, mut worker_rx) = tokio::sync::mpsc::unbounded_channel::<WorkerMessage>();
    let mut in_flight: Option<InFlightJob> = None;
    // SLOTS (0.1.0): the model task in the light slot, beside the render in
    // `in_flight`. Same record and the same completion guarantee: every
    // exit path cancels and awaits it (drain_in_flight_jobs).
    let mut in_flight_task: Option<InFlightJob> = None;
    obs.update_status(|s| s.slots = Some((slots.render, slots.light)));
    let task_limits = crate::task_job::TaskLimits::for_node(
        register
            .capabilities
            .gpu_compute
            .unwrap_or(crate::protocol::GpuCompute::None),
    );
    // F4: the dispatch-canceled jobs being torn down (tenant + pair + the
    // teardownMs zero point). A list since 0.1.0: a render and a task can
    // be canceled at once, and each terminal frame must find its record.
    // Same clearing semantics as before — see CanceledJob.
    let mut canceled_jobs: Vec<CanceledJob> = Vec::new();
    // What the last heartbeat said about readiness. A change is sent at
    // once (the 2026-12-10 logout witness: a node that blocked waited for
    // its next periodic heartbeat, and dispatch re-offered the job six
    // times in 13 s). Starts at what dispatch assumes after a register.
    let mut last_readiness = Readiness {
        available: true,
        not_ready_reason: None,
        light_available: (slots.light > 0).then_some(true),
    };
    // F4: the terminal-frame-suppressed cancel whose suppression branch is
    // currently executing — `canceled_job` is cleared BEFORE that branch
    // runs (the guard consumed it), so the record is handed over here for
    // the ack emission to read.
    let mut just_canceled: Option<CanceledJob> = None;

    // PACKET 5: a dispatch-canceled job whose terminate is still running.
    // The Cancel arm hands the job here instead of dropping its task handle —
    // `run()` awaits it on EVERY exit path so the TERM -> grace -> SIGKILL ->
    // browser-sweep -> purge sequence cannot be abandoned when the socket
    // dies mid-grace (dispatch redeploy / network blip).
    //
    // PACKET 37 (audit 5): a Vec, not a slot — assign→cancel→assign→cancel
    // used to OVERWRITE the first teardown and detach its handle. Bounded by
    // the busy-gate above (in_flight.is_some() rejects new assigns while a
    // job runs) plus the draining count below: at most a handful of
    // cancels per session can stack before the heartbeat advertises the
    // load. Hard cap for pathological peers: extra cancels beyond the cap
    // are still CANCELED and their handles awaited at drain — only the
    // per-cancel status bookkeeping is capped, never the completion
    // guarantee.
    let mut draining: Vec<InFlightJob> = Vec::new();
    // Purge failures already announced through obs.log (announce-once).
    let mut announced_purge_failures: Vec<std::path::PathBuf> = Vec::new();
    /// Teardowns are bounded by real job count; this cap only guards the
    /// Vec against a pathological cancel flood (each cancel requires a real
    /// prior jobAssign, so legitimate traffic stays far below it).
    const MAX_DRAINING_TEARDOWNS: usize = 16;

    // PACKET 5: teardown completion guarantee. Every exit path must cancel
    // the in-flight job AND await its task to completion before run() returns.
    // The terminate sequence (group TERM -> CANCEL_GRACE -> group KILL ->
    // pidfile sweep -> purge) runs inside the job task; returning while it is
    // mid-grace drops the future at its await point and strands a live render
    // tree. In start mode the process then exits, so a detached spawn cannot
    // save it — the await is the only completion guarantee. Bounded by
    // construction: TERM-grace(10s) + KILL + wait + sweep are all bounded.
    async fn drain_in_flight_jobs(
        in_flight: &mut Option<InFlightJob>,
        in_flight_task: &mut Option<InFlightJob>,
        draining: &mut Vec<InFlightJob>,
        pending_cancel_acks: &mut Vec<JobCanceledAckMessage>,
    ) {
        // Signal both slots first, so the render and the task tear down
        // side by side rather than one after the other.
        for job in [in_flight.as_mut(), in_flight_task.as_mut()]
            .into_iter()
            .flatten()
        {
            let _ = job.cancel.take().map(|tx| tx.send(()));
        }
        for job in [in_flight.take(), in_flight_task.take()]
            .into_iter()
            .flatten()
        {
            // The job already had its chance to report; the socket is gone.
            // F4: capture the ack context before the await moves the handle.
            let acked_job = drained_ack_context(&job);
            let outcome = job.handle.await;
            queue_drained_cancel_ack(acked_job, outcome, pending_cancel_acks);
        }
        // PACKET 37: await EVERY in-progress teardown (was a single slot —
        // a second cancel detached the first). Completion is guaranteed for
        // all of them; the Vec is bounded by MAX_DRAINING_TEARDOWNS.
        for job in draining.drain(..) {
            let acked_job = drained_ack_context(&job);
            let outcome = job.handle.await;
            queue_drained_cancel_ack(acked_job, outcome, pending_cancel_acks);
        }
    }

    /// F4 CANCEL-ACK (disconnect-drain leg): a dispatch-canceled job whose
    /// teardown finished after the socket died never reaches the suppression
    /// branch — its terminal frame goes unread — so the ack is recorded from
    /// the job record + the joined outcome instead. Only a job that ended
    /// FAILED while dispatch-canceled queues anything (a job acked on a live
    /// socket is no longer in `draining` — the suppression site joins and
    /// removes it); a COMPLETED job (cancel-after-done race) is not an ack
    /// (it was never stopped), and a panicked task has an unproven teardown.
    fn drained_ack_context(job: &InFlightJob) -> Option<CanceledJob> {
        let received_at = job.cancel_received_at?;
        Some(CanceledJob {
            tenant: job.tenant.clone(),
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            received_at,
        })
    }

    loop {
        // PACKET 37 (audit 12): count draining teardowns too — a node that
        // reports idle while still tearing down gets double-assigned by
        // dispatch. Dispatch treats this as a load signal only (its
        // assignPendingJobs already requeues on timeout), so a transient
        // nonzero count is safe; permanent idleness is impossible because
        // teardowns always complete (drain awaits them).
        let current_job_count = u32::from(in_flight.is_some())
            + u32::from(in_flight_task.is_some())
            + u32::try_from(draining.len()).unwrap_or(u32::MAX);
        let busy = SlotCounts {
            render: u32::from(in_flight.is_some()),
            light: u32::from(in_flight_task.is_some()),
        };
        // A readiness change goes out at once, ahead of anything else.
        {
            let now = readiness(obs, slots);
            keep_awake.reconcile(now.should_keep_awake(obs.dashboard_paused()));
            if now != last_readiness {
                let msg = heartbeat_message(register, current_job_count, busy, &now);
                if sink.send(Message::Text(send(msg))).await.is_err() {
                    obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                    drain_in_flight_jobs(
                        &mut in_flight,
                        &mut in_flight_task,
                        &mut draining,
                        pending_cancel_acks,
                    )
                    .await;
                    return Ok(Disconnect::Abnormal);
                }
                last_readiness = now;
            }
        }
        tokio::select! {
            // If the quiet-period timer and a jobAssign arrive together, close
            // first. No acceptance was sent, so dispatch simply retains/requeues
            // the job; choosing the frame first would start work at the exact
            // maintenance boundary.
            biased;
            // Graceful shutdown: cancel in-flight job, close socket, exit.
            _ = &mut *shutdown => {
                tracing::info!("shutdown signal received — closing connection");
                obs.log(LogLine::info("Shutting down connection…"));
                if in_flight.is_some() {
                    obs.update_status(|s| {
                        if let Some(j) = &mut s.current_job {
                            j.phase = JobPhase::Canceled;
                        }
                    });
                    obs.log(LogLine::warn(
                        "In-flight job canceled by shutdown — draining before exit".to_string(),
                    ));
                }
                sink.send(Message::Close(None)).await.ok();
                obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                obs.log(LogLine::info("Connection closed"));
                // Close the socket FIRST so dispatch can requeue immediately;
                // then finish killing what we started before returning.
                drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                return Ok(Disconnect::Shutdown);
            }
            _ = availability_tick.tick() => {
                if sleep_watch::touch() {
                    // The Mac slept while this socket looked open. Dispatch
                    // has marked the node offline meanwhile; reconnect so the
                    // fresh register says why and both sides resync.
                    tracing::info!("the Mac slept — reconnecting");
                    obs.log(LogLine::info("This Mac was asleep — reconnecting".to_string()));
                    sink.send(Message::Close(None)).await.ok();
                    obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                    drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                    return Ok(Disconnect::Abnormal);
                }
                browser_health_tick(obs);
            }
            _ = auto_upgrade_tick.tick(), if config.auto_upgrade.is_some() => {
                let idle = in_flight.is_none()
                    && in_flight_task.is_none()
                    && draining.iter().all(|job| job.handle.is_finished());
                let now = Instant::now();
                auto_upgrade_gate.observe(obs.auto_upgrade_enabled(), idle, now);
                if let Some(version) = auto_upgrade_gate.ready(now) {
                    tracing::info!(%version, "auto-upgrade quiet period reached — closing idle connection");
                    obs.log(LogLine::info(format!(
                        "Auto-upgrade to {version}: idle window reached — disconnecting safely"
                    )));
                    sink.send(Message::Close(None)).await.ok();
                    obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                    // `idle` proved no live job; completed cancel teardowns may
                    // still have owned handles in the Vec, so join them before
                    // handing package-manager work to the caller.
                    drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                    return Ok(Disconnect::AutoUpgrade(version));
                }
            }
            _ = heartbeat.tick() => {
                // PACKET 37 (audit 4): surface un-purged workdirs to the
                // OPERATOR (TUI log pane + daemon log via obs.log), not just
                // tracing. Announced once per path until it clears.
                {
                    let outstanding = crate::purge::outstanding_purge_failures();
                    for failure in &outstanding {
                        if !announced_purge_failures.contains(&failure.path) {
                            announced_purge_failures.push(failure.path.clone());
                            obs.log(LogLine::error(format!(
                                "PURGE INCOMPLETE: {} still holds render content ({}, {} attempts) — the sweep will retry",
                                failure.path.display(),
                                failure.error,
                                failure.attempts
                            )));
                            obs.update_status(|s| {
                                s.jobs_purge_pending = outstanding.len() as u32;
                            });
                        }
                    }
                    if outstanding.is_empty() && !announced_purge_failures.is_empty() {
                        announced_purge_failures.clear();
                        obs.update_status(|s| s.jobs_purge_pending = 0);
                        obs.log(LogLine::info(
                            "All previously failed purges have been reclaimed".to_string(),
                        ));
                    }
                }
                // One read: `available` and the reason must agree (a heartbeat saying
                // "not available" without a reason would show the Mac as ready).
                let now = readiness(obs, slots);
                let msg = heartbeat_message(register, current_job_count, busy, &now);
                last_readiness = now;
                if sink.send(Message::Text(send(msg))).await.is_err() {
                    // PACKET 5: the socket died with a job still in flight —
                    // cancel and drain it BEFORE returning, or the render tree
                    // is stranded live on the operator machine.
                    obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                    drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                    return Ok(Disconnect::Abnormal);
                }
                heartbeats_sent += 1;
                if let Some(limit) = config.heartbeat_limit {
                    if heartbeats_sent >= limit {
                        tracing::info!(heartbeats = heartbeats_sent, "heartbeat limit reached — closing cleanly");
                        obs.log(LogLine::info("Heartbeat limit reached — closing"));
                        sink.send(Message::Close(None)).await.ok();
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                        return Ok(Disconnect::HeartbeatLimit);
                    }
                }
            }
            Some(msg) = worker_rx.recv() => {
                // C-4: terminal frames carry (job_id, attempt); the attempt
                // rides along so the guard below can match the pair.
                let terminal = match &msg {
                    WorkerMessage::JobComplete(c) => {
                        Some((c.job_id.as_str(), c.attempt))
                    }
                    WorkerMessage::JobFailed(f) => Some((f.job_id.as_str(), f.attempt)),
                    WorkerMessage::TaskComplete(c) => Some((c.job_id.as_str(), c.attempt)),
                    // CHROME HEALTH: run_job hands a started job back with
                    // jobRejected. Only that one is terminal: the loop's own
                    // refusals are for jobs that never became in-flight,
                    // and the block is set before the frame is sent.
                    WorkerMessage::JobRejected(r)
                        if crate::browser_health::is_blocked()
                            && frame_is_for(
                                in_flight.as_ref().map(|j| (j.job_id.as_str(), j.attempt)),
                                r.job_id.as_str(),
                                r.attempt,
                            ) =>
                    {
                        Some((r.job_id.as_str(), r.attempt))
                    }
                    _ => None,
                };
                // A terminal frame for a job dispatch already canceled is the
                // expected outcome of that cancel, not news — dispatch has
                // already marked the job canceled and refunded it. This holds
                // for BOTH terminal shapes:
                //
                // - jobFailed: the runner was killed mid-render.
                // - jobComplete: the runner finished its work (and, since the
                //   runner-core cancel guard, uploaded nothing) but dispatch
                //   canceled the job before the completion was reported. A
                //   completion racing in after cancel must not reach dispatch
                //   either — it would reference an output that was never
                //   settled (dispatch's settle update is scoped to assigned/
                //   rendering) and confuse the job's terminal state.
                //
                // The workdir purge happened in the runner regardless.
                let is_canceled = |id: &str, attempt: Option<u32>| {
                    canceled_jobs
                        .iter()
                        .any(|c| frame_is_for(Some(c.pair()), id, attempt))
                };
                let suppress_after_cancel = match &msg {
                    WorkerMessage::JobFailed(f) => is_canceled(f.job_id.as_str(), f.attempt),
                    WorkerMessage::JobComplete(c) => is_canceled(c.job_id.as_str(), c.attempt),
                    WorkerMessage::TaskComplete(c) => is_canceled(c.job_id.as_str(), c.attempt),
                    // A hand-back racing a cancel is the cancel's outcome.
                    WorkerMessage::JobRejected(r) => is_canceled(r.job_id.as_str(), r.attempt),
                    _ => false,
                };
                if let Some((id, attempt)) = terminal {
                    let render_ended = frame_is_for(pair_of(&in_flight), id, attempt);
                    let task_ended = !render_ended && frame_is_for(pair_of(&in_flight_task), id, attempt);
                    if render_ended || task_ended {
                        // Cache sweep (2.9): the job's artifacts were just
                        // used — protect them, evict older LRU entries down
                        // to the cap. Runs here, at termination, never on a
                        // timer during a render (packet 9's interference
                        // budget). D-11: blocking I/O — run it on the
                        // blocking pool and await the result (the terminal
                        // frame was already sent; the next heartbeat tick
                        // can wait). D-10: the keys are also REMEMBERED (in
                        // the caller's set) so the next reconnect's startup
                        // sweep protects them too.
                        // SLOTS: the job still running in the other slot
                        // is using its artifacts right now; protect them too.
                        let (ended, other) = if render_ended {
                            (&in_flight, &in_flight_task)
                        } else {
                            (&in_flight_task, &in_flight)
                        };
                        *protected_keys =
                            ended.as_ref().map(|j| j.cache_keys.clone()).unwrap_or_default();
                        let mut sweep_keys = protected_keys.clone();
                        if let Some(other) = other {
                            sweep_keys.extend(other.cache_keys.iter().cloned());
                        }
                        let sweep = tokio::task::spawn_blocking(move || {
                            crate::cache::sweep_node_caches(&sweep_keys)
                        })
                        .await;
                        match sweep {
                            Ok(Ok(out)) if out.evicted > 0 => {
                                // Surface evictions on the status log (TUI log
                                // pane + daemon log) — packet 20: an operator
                                // should see the cache being reclaimed without
                                // reading tracing output.
                                obs.log(LogLine::info(format!(
                                    "Cache sweep: {} entries, {} -> {} bytes ({} evicted)",
                                    out.entries, out.bytes_before, out.bytes_after, out.evicted
                                )));
                            }
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "cache sweep after job failed")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "cache sweep after job join failed")
                            }
                        }
                        if render_ended {
                            in_flight = None;
                        } else {
                            // Same as a render: the terminal frame is the
                            // task's last act, so nothing is left to await.
                            in_flight_task = None;
                        }
                    }
                    if let Some(index) = canceled_jobs
                        .iter()
                        .position(|canceled| frame_is_for(Some(canceled.pair()), id, attempt))
                    {
                        // F4: hand the record to the suppression branch below
                        // (which emits the cancel-ack) instead of dropping it.
                        just_canceled = Some(canceled_jobs.remove(index));
                    }
                }
                if suppress_after_cancel {
                    let (job_id, what, outcome) = match &msg {
                        WorkerMessage::JobFailed(f) => {
                            (f.job_id.as_str(), "jobFailed", JobOutcome::Failed)
                        }
                        WorkerMessage::JobComplete(c) => {
                            (c.job_id.as_str(), "jobComplete", JobOutcome::Complete)
                        }
                        WorkerMessage::JobRejected(r) => {
                            (r.job_id.as_str(), "jobRejected", JobOutcome::Failed)
                        }
                        WorkerMessage::TaskComplete(c) => {
                            (c.job_id.as_str(), "taskComplete", JobOutcome::Complete)
                        }
                        _ => unreachable!("suppress_after_cancel only set for terminal frames"),
                    };
                    tracing::info!(
                        job_id = job_id,
                        "render terminal frame after cancel — suppressing {what}"
                    );
                    // C-4: the status pane clears only when nothing is in
                    // flight. If dispatch already re-assigned this job id
                    // as the next attempt, `current_job` IS that attempt —
                    // the suppressed frame belongs to the torn-down one.
                    let idle = in_flight.is_none();
                    let task_idle = in_flight_task.is_none();
                    obs.update_status(|s| {
                        s.jobs_canceled += 1;
                        if idle && s.current_job.as_ref().is_some_and(|j| j.id == job_id) {
                            s.current_job = None;
                        }
                        if task_idle && s.current_task.as_ref().is_some_and(|j| j.id == job_id) {
                            s.current_task = None;
                        }
                    });
                    obs.log(LogLine::info(format!(
                        "Job {job_id} render terminal frame after cancel — not reporting {what}"
                    )));
                    // F4 CANCEL-ACK WITNESS — the emission site. IN ADDITION to
                    // the suppression above (which stays exactly as it was):
                    // dispatch learns the cancel's teardown completed, with
                    // the measured teardown time. Sent only when the
                    // suppressed terminal is a FAILURE — the cancel stopped a
                    // running render. A suppressed COMPLETION (the
                    // cancel-after-done race) is NOT acked: the job was never
                    // stopped, it has no teardown to witness, and it already
                    // purged on its success path.
                    //
                    // Ordering — the whole point of the witness: the frame
                    // above arrives only after run_job finished teardown +
                    // purge (it is the task's last act), and the join below
                    // makes "after the job task is joined" literal. NEVER
                    // move this to the cancel-frame arm: "cancel accepted" is
                    // not "job stopped" (FARM-1 §1-C / astra §B).
                    //
                    // The gate is the SHARED cancel_ack_predicate — the same
                    // one the disconnect-drain queues through (verify F-2:
                    // the drain's copy of this decision was once a second,
                    // unpinned implementation).
                    if cancel_ack_predicate(outcome) {
                        if let Some(canceled) = just_canceled.take() {
                            // Join the teardown task (belt-and-braces: the
                            // terminal frame proves teardown ran; the join
                            // proves the TASK ended), then take the entry OUT
                            // of draining — its completion guarantee is now
                            // discharged HERE and a JoinHandle may only be
                            // awaited once (drain would re-poll it). The
                            // over-cap path (packet 37) awaited the handle
                            // inline at cancel time, so a miss here means
                            // teardown already completed — proceed either way.
                            if let Some(index) = draining.iter().position(|j| {
                                j.job_id == canceled.job_id && j.attempt == canceled.attempt
                            }) {
                                let entry = draining.remove(index);
                                let _ = entry.handle.await;
                            }
                            tracing::info!(
                                job_id = %canceled.job_id,
                                attempt = canceled.attempt.unwrap_or(1),
                                "teardown complete after cancel — sending jobCanceledAck"
                            );
                            obs.log(LogLine::info(format!(
                                "Job {} teardown complete — acknowledging cancel",
                                canceled.job_id
                            )));
                            let ack = cancel_ack_for(&canceled);
                            if sink.send(Message::Text(send(ack))).await.is_err() {
                                // Socket died between the suppressed terminal
                                // and the ack — queue for the next session's
                                // post-register flush (at-least-once).
                                queue_pending_cancel_ack(pending_cancel_acks, &canceled);
                            }
                        }
                    }
                } else {
                    // A frame that changes readiness (the Chrome hand-back
                    // blocks the node) goes out AFTER the heartbeat that
                    // says so: dispatch requeues on the rejection, and must
                    // already know not to offer the job here again.
                    let now = readiness(obs, slots);
                    if now != last_readiness {
                        let count = u32::from(in_flight.is_some())
                            + u32::from(in_flight_task.is_some())
                            + u32::try_from(draining.len()).unwrap_or(u32::MAX);
                        let busy = SlotCounts {
                            render: u32::from(in_flight.is_some()),
                            light: u32::from(in_flight_task.is_some()),
                        };
                        if sink.send(Message::Text(send(heartbeat_message(register, count, busy, &now)))).await.is_err() {
                            obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                            drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                            return Ok(Disconnect::Abnormal);
                        }
                        last_readiness = now;
                    }
                    emit(obs, &msg);
                    if sink.send(Message::Text(send(msg))).await.is_err() {
                        // PACKET 5: drain before returning — see heartbeat arm.
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                        return Ok(Disconnect::Abnormal);
                    }
                }
            }
            frame = stream.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ServerMessage>(text.as_str()) {
                            Ok(msg) => {
                                log_server_message(&msg, obs.allows_real_jobs());
                                match msg {
                                    ServerMessage::JobAssign(assign) => {
                                        if slots.render == 0 {
                                            tracing::warn!(job_id = %assign.job_id, "refusing jobAssign: light-only node");
                                            obs.log(LogLine::warn(format!(
                                                "Job {} assigned but refused — this Mac takes model tasks only",
                                                assign.job_id
                                            )));
                                            let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                tenant: assign.tenant.clone(),
                                                job_id: assign.job_id.clone(),
                                                attempt: assign.attempt,
                                                reason: RejectReason::NotAccepting,
                                            }));
                                            continue;
                                        }
                                        if !obs.is_available() {
                                            // Paused here or on the dashboard; dispatch
                                            // may not have seen the switch yet.
                                            let why = if crate::browser_health::is_blocked() {
                                                "Chrome can't start on this Mac"
                                            } else {
                                                "this node is paused"
                                            };
                                            tracing::warn!(job_id = %assign.job_id, why, "refusing jobAssign");
                                            obs.log(LogLine::warn(format!(
                                                "Job {} assigned but refused — {why}",
                                                assign.job_id
                                            )));
                                            let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                tenant: assign.tenant.clone(),
                                                job_id: assign.job_id.clone(),
                                                attempt: assign.attempt,
                                                reason: RejectReason::NotAccepting,
                                            }));
                                            continue;
                                        }
                                        if !obs.allows_real_jobs() {
                                            tracing::warn!(job_id = %assign.job_id, "refusing jobAssign; allow_real_jobs is OFF");
                                            obs.log(LogLine::warn(format!(
                                                "Job {} assigned but refused — \"Accept real jobs\" is OFF",
                                                assign.job_id
                                            )));
                                            // Tell dispatch, or the job sits assigned until it is
                                            // hard-failed ~10 minutes later.
                                            let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                tenant: assign.tenant.clone(),
                                                job_id: assign.job_id.clone(),
                                                attempt: assign.attempt,
                                                reason: RejectReason::NotAccepting,
                                            }));
                                            continue;
                                        }
                                        if in_flight.is_some() {
                                            tracing::warn!(job_id = %assign.job_id, "refusing jobAssign while busy");
                                            let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                tenant: assign.tenant.clone(),
                                                job_id: assign.job_id.clone(),
                                                attempt: assign.attempt,
                                                reason: RejectReason::Busy,
                                            }));
                                            continue;
                                        }
                                        // Reset synchronously in the same event-loop arm.
                                        // A very short job can start and finish between the
                                        // 250ms maintenance ticks; polling alone would miss it
                                        // and falsely count the interval as continuously idle.
                                        auto_upgrade_gate.mark_busy();
                                        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                                        let job_id_owned = assign.job_id.clone();
                                        let tier = format!("{:?}", assign.kind).to_lowercase();
                                        obs.update_status(|s| {
                                            s.current_job = Some(JobStatus {
                                                id: assign.job_id.clone(),
                                                tier,
                                                progress: 0.0,
                                                phase: JobPhase::Downloading,
                                            });
                                        });
                                        obs.log(LogLine::info(format!("Job {} assigned — accepting", assign.job_id)));
                                        // PACKET 37: a failed jobAccepted send is
                                        // a dead socket mid-session. `?` here
                                        // returned straight out of run_session
                                        // WITHOUT draining — and a job may already
                                        // be running below, mid-TERM-grace; the
                                        // dropped handle strands the render tree
                                        // (the exact defect packet 5 fixed for
                                        // every OTHER send site). Same treatment:
                                        // drain, then reconnect.
                                        if sink.send(Message::Text(send(WorkerMessage::JobAccepted(JobAcceptedMessage {
                                            tenant: assign.tenant.clone(),
                                            job_id: assign.job_id.clone(),
                                            attempt: assign.attempt,
                                        })))).await.is_err() {
                                            obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                                            obs.log(LogLine::warn(
                                                "jobAccepted send failed — draining and reconnecting".to_string(),
                                            ));
                                            // No in-flight job yet on THIS path (the
                                            // spawn is below), but drain anyway for
                                            // uniformity and safety against reorders.
                                            drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                                            return Ok(Disconnect::Abnormal);
                                        }
                                        // Transition to rendering phase once the runner starts.
                                        obs.update_status(|s| {
                                            if let Some(job) = &mut s.current_job {
                                                job.phase = JobPhase::Rendering;
                                            }
                                        });
                                        let assign_snapshot = assign.clone();
                                        let handle = tokio::spawn(run_job(
                                            *assign,
                                            cancel_rx,
                                            worker_tx.clone(),
                                            crate::runner::max_job_wall_time(),
                                            crate::runner::max_workdir_bytes(),
                                        ));
                                        // PACKET 5: keep the JoinHandle — every exit path awaits it.
                                        in_flight = Some(InFlightJob {
                                            job_id: job_id_owned,
                                            tenant: assign_snapshot.tenant.clone(),
                                            attempt: assign_snapshot.attempt,
                                            cancel: Some(cancel_tx),
                                            cancel_received_at: None,
                                            cache_keys: crate::runner::cache_keys_for(&assign_snapshot),
                                            handle,
                                        });
                                    }
                                    ServerMessage::Cancel(cancel)
                                        if in_flight.as_ref().map(|j| j.job_id.as_str())
                                            == Some(cancel.job_id.as_str())
                                            || in_flight_task.as_ref().map(|j| j.job_id.as_str())
                                                == Some(cancel.job_id.as_str()) =>
                                    {
                                        let is_task = in_flight.as_ref().map(|j| j.job_id.as_str())
                                            != Some(cancel.job_id.as_str());
                                        let taken = if is_task { in_flight_task.take() } else { in_flight.take() };
                                        if let Some(mut job) = taken {
                                            // C-4 + F4: record the cancel being torn
                                            // down — tenant + (job, attempt) pair +
                                            // the RECEIPT instant (the zero point
                                            // of the ack's teardownMs). `CancelMessage`
                                            // carries no attempt on the wire, so the
                                            // attempt comes from the in-flight
                                            // record; only THAT attempt's terminal
                                            // frame is the cancel's expected outcome.
                                            // The ACK itself is NOT sent here — only
                                            // after the job task is joined (the
                                            // suppression branch / the drain path).
                                            let record = CanceledJob {
                                                tenant: job.tenant.clone(),
                                                job_id: job.job_id.clone(),
                                                attempt: job.attempt,
                                                received_at: Instant::now(),
                                            };
                                            job.cancel_received_at = Some(record.received_at);
                                            // Bounded like `draining`: one record per
                                            // live teardown; the oldest goes first.
                                            if canceled_jobs.len() >= MAX_DRAINING_TEARDOWNS {
                                                canceled_jobs.remove(0);
                                            }
                                            canceled_jobs.push(record);
                                            obs.update_status(|s| {
                                                let current = if is_task { &mut s.current_task } else { &mut s.current_job };
                                                if let Some(j) = current {
                                                    j.phase = JobPhase::Canceled;
                                                }
                                            });
                                            let _ = job.cancel.take().map(|tx| tx.send(()));
                                            obs.log(LogLine::warn(format!("Job {} canceled by dispatch", cancel.job_id)));
                                            // PACKET 37 (4c): canceled jobs need the
                                            // post-job cache sweep too — in_flight is
                                            // None from here on, so the terminal-frame
                                            // path below would never run it. Run it
                                            // NOW with this job's cache keys protected
                                            // (same shape as the terminal-frame sweep).
                                            // D-10: remembered for the next reconnect
                                            // sweep as well. D-11: on the blocking pool.
                                            {
                                                *protected_keys = job.cache_keys.clone();
                                                let mut sweep_keys = protected_keys.clone();
                                                // SLOTS: the other slot's job is still
                                                // running on its artifacts; protect them.
                                                let other = if is_task { &in_flight } else { &in_flight_task };
                                                if let Some(other) = other {
                                                    sweep_keys.extend(other.cache_keys.iter().cloned());
                                                }
                                                let sweep = tokio::task::spawn_blocking(
                                                    move || crate::cache::sweep_node_caches(&sweep_keys),
                                                )
                                                .await;
                                                match sweep {
                                                    Ok(Ok(out)) if out.evicted > 0 => {
                                                        obs.log(LogLine::info(format!(
                                                            "Cache sweep: {} entries, {} -> {} bytes ({} evicted)",
                                                            out.entries, out.bytes_before, out.bytes_after, out.evicted
                                                        )));
                                                    }
                                                    Ok(Ok(_)) => {}
                                                    Ok(Err(e)) => tracing::warn!(
                                                        error = %e,
                                                        "cache sweep after cancel failed"
                                                    ),
                                                    Err(e) => tracing::warn!(
                                                        error = %e,
                                                        "cache sweep after cancel join failed"
                                                    ),
                                                }
                                            }
                                            // PACKET 5 + 37: keep ownership of the task. The
                                            // terminate sequence runs INSIDE this task;
                                            // dropping the handle here would orphan it
                                            // mid-grace if the socket dies next. Pushed to
                                            // the Vec (was a single slot that a second
                                            // cancel would overwrite — audit 5).
                                            if draining.len() < MAX_DRAINING_TEARDOWNS {
                                                draining.push(job);
                                            } else {
                                                // Over the cap (pathological peer): still
                                                // await the handle — just inline here, the
                                                // completion guarantee is never skipped.
                                                tracing::warn!(
                                                    job_id = %cancel.job_id,
                                                    draining = draining.len(),
                                                    "draining teardowns over cap — awaiting inline"
                                                );
                                                let _ = job.handle.await;
                                            }
                                        }
                                    }
                                    ServerMessage::Cancel(_) => {}
                                    // SLOTS (0.1.0): a model task runs in the light
                                    // slot, beside a render. Chrome health does not
                                    // matter to it; the switches, the slot and its
                                    // memory budget do. Every refusal is a
                                    // jobRejected, so dispatch requeues at once
                                    // instead of waiting out a lease.
                                    ServerMessage::TaskAssign(task) => {
                                        let refusal = if slots.light == 0 {
                                            Some((RejectReason::NotAccepting, "this node takes no model tasks"))
                                        } else if obs.locally_paused() || obs.dashboard_paused() {
                                            Some((RejectReason::NotAccepting, "this node is paused"))
                                        } else if !obs.allows_real_jobs() {
                                            Some((RejectReason::NotAccepting, "\"Accept real jobs\" is OFF"))
                                        } else if u64::from(task.budget.memory_mb) > light_memory_allowance_mb() {
                                            Some((RejectReason::NotAccepting, "its memory budget is over what this Mac allows a task"))
                                        } else if in_flight_task.is_some() {
                                            Some((RejectReason::Busy, "the light slot is busy"))
                                        } else {
                                            None
                                        };
                                        if let Some((reason, why)) = refusal {
                                            tracing::warn!(job_id = %task.job_id, task = %task.task, why, "refusing taskAssign");
                                            obs.log(LogLine::warn(format!(
                                                "Task {} ({}) offered but refused — {why}",
                                                task.job_id, task.task
                                            )));
                                            let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                tenant: task.tenant.clone(),
                                                job_id: task.job_id.clone(),
                                                attempt: task.attempt,
                                                reason,
                                            }));
                                            continue;
                                        }
                                        // Verify before acceptance, even on a warm cache. The platform
                                        // comes from this node, never from the assignment.
                                        let verified = match crate::task_trust::VerifiedTask::verify(task, task_limits.gpu_compute) {
                                            Ok(verified) => verified,
                                            Err(task) => {
                                                tracing::warn!(job_id = %task.job_id, "missing or untrusted task signature");
                                                obs.log(LogLine::warn(format!("Task {} refused: missing or untrusted publisher signature", task.job_id)));
                                                let _ = worker_tx.send(WorkerMessage::JobRejected(JobRejectedMessage {
                                                    tenant: task.tenant,
                                                    job_id: task.job_id,
                                                    attempt: task.attempt,
                                                    reason: RejectReason::NotAccepting,
                                                }));
                                                continue;
                                            }
                                        };
                                        let task = verified.assignment();
                                        auto_upgrade_gate.mark_busy();
                                        obs.update_status(|s| {
                                            s.current_task = Some(JobStatus {
                                                id: task.job_id.clone(),
                                                tier: task.task.clone(),
                                                progress: 0.0,
                                                phase: JobPhase::Rendering,
                                            });
                                        });
                                        obs.log(LogLine::info(format!(
                                            "Task {} ({}, {} items) assigned — accepting",
                                            task.job_id,
                                            task.task,
                                            task.items.len()
                                        )));
                                        if sink.send(Message::Text(send(WorkerMessage::JobAccepted(JobAcceptedMessage {
                                            tenant: task.tenant.clone(),
                                            job_id: task.job_id.clone(),
                                            attempt: task.attempt,
                                        })))).await.is_err() {
                                            obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                                            drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                                            return Ok(Disconnect::Abnormal);
                                        }
                                        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                                        let record = InFlightJob {
                                            job_id: task.job_id.clone(),
                                            tenant: task.tenant.clone(),
                                            attempt: task.attempt,
                                            cancel: Some(cancel_tx),
                                            cancel_received_at: None,
                                            cache_keys: crate::task_job::cache_keys_for(task),
                                            handle: tokio::spawn(crate::task_job::run_task(
                                                verified,
                                                cancel_rx,
                                                worker_tx.clone(),
                                                task_limits.clone(),
                                            )),
                                        };
                                        in_flight_task = Some(record);
                                    }
                                    ServerMessage::Ping(p) => {
                                        if let Some(available) = p.available {
                                            if obs.dashboard_paused() == available {
                                                obs.log(LogLine::info(if available {
                                                    "Resumed from the dashboard".to_string()
                                                } else {
                                                    "Paused from the dashboard".to_string()
                                                }));
                                            }
                                            obs.set_dashboard_paused(!available);
                                        }
                                    }
                                    ServerMessage::UpdateAvailable(u) => {
                                        let version = u.supervisor_version.clone();
                                        obs.update_status(|s| {
                                            s.update_available = Some(version.clone());
                                        });
                                        auto_upgrade_gate.announce(version);
                                    }
                                }
                            }
                            Err(e) => log_unparseable_server_frame(&e, &text),
                        }
                    }
                    Some(Ok(Message::Close(close))) => {
                        // W3.5: if dispatch closed with an "upgrade-required"
                        // reason, surface it prominently and exit cleanly
                        // (no silent retry/hang). Otherwise log + disconnect.
                        if let Some(frame) = &close {
                            let reason: &str = frame.reason.as_ref();
                            if reason.starts_with("upgrade-required") {
                                tracing::warn!(%reason, "dispatch rejected connection (upgrade required)");
                                eprintln!("\nUPGRADE REQUIRED — {reason}");
                                eprintln!("Upgrade decent and restart.\n");
                                obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                                // PACKET 5 FOLLOW-UP: this branch is an eighth
                                // exit path and it held a live job too. It is
                                // reached exactly when dispatch redeploys with
                                // a raised minimum protocol version and closes
                                // live connections — i.e. while nodes are
                                // mid-render. Worse than the generic close: it
                                // exits deliberately without retry, so in
                                // `start` mode the process dies and takes the
                                // runtime with it, leaving a wedged runner and
                                // a daemonized Chrome with nothing left to
                                // escalate. Drain before giving up.
                                drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                                return Ok(Disconnect::UpgradeRequired);
                            }
                            tracing::info!(%reason, "socket closed by server");
                        } else {
                            tracing::info!("socket closed by server");
                        }
                        obs.log(LogLine::info("Socket closed by server"));
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        // PACKET 5: the tree we started still needs killing
                        // before this task returns — mid-grace drop strands it.
                        drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                        return Ok(Disconnect::Clean);
                    }
                    // tungstenite answers Ping frames automatically.
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        let msg = format!("WebSocket error: {e}");
                        obs.update_status(|s| {
                            s.connection = ConnectionState::Disconnected;
                            s.last_error = Some(msg.clone());
                        });
                        obs.log(LogLine::error(&msg));
                        drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                        // PACKET 23: this is the fly-deploy shape —
                        // "peer closed connection without sending TLS
                        // close_notify", RST, EOF mid-frame. Session over,
                        // run() reconnects.
                        return Ok(Disconnect::Abnormal);
                    }
                    None => {
                        tracing::info!("socket stream ended");
                        obs.log(LogLine::info("Socket stream ended"));
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        drain_in_flight_jobs(&mut in_flight, &mut in_flight_task, &mut draining, pending_cancel_acks).await;
                        return Ok(Disconnect::Clean);
                    }
                }
            }
        }
    }
}

/// PACKET 28: jittered exponential backoff for the disconnect→reconnect
/// loop (packet 23's OWED hardening; flat 1s reconnect = thundering herd
/// when a dispatch redeploy disconnects the whole fleet at once).
///
/// Schedule: attempt n targets `min(max, base·2^(n−1))`; the actual delay
/// is uniformly random in [0, target] — FULL jitter (AWS "Exponential
/// Backoff and Jitter", full-jitter variant). Full rather than equal
/// jitter deliberately: a fleet reconnecting after a simultaneous
/// redeploy needs the retries SPREAD across the whole window [0, target],
/// not clustered near target the way equal jitter's [target/2, target]
/// does — the herd is densest at the low end right after a restart, and
/// full jitter thins it maximally. Cost: full jitter occasionally
/// reconnects near 0s; that is fine — dispatch accepting a connection is
/// the success signal, and the next failure re-enters the curve.
///
/// RNG: a xorshift64 seeded from the system clock (no `rand` dependency
/// for one uniform draw; xorshift64 is a well-studied fast PRNG with a
/// 2^64−1 period, plenty for reconnect timing). Tests inject a canned
/// `f64` source for determinism — no pigeonhole `nanos % n` jitter.
///
/// Reset rule: a session that stayed connected ≥ `max` is healthy, so the
/// next disconnect starts a FRESH exponential cycle (a node that held for
/// a full cap-window before dying is not in a crash loop).
struct ReconnectBackoff {
    base: Duration,
    max: Duration,
    /// Consecutive reconnect attempts without a healthy session.
    attempt: u32,
    /// Uniform source in [0, 1); production seeds xorshift64 from
    /// SystemTime; tests inject a canned value.
    rng: Box<dyn FnMut() -> f64 + Send>,
}

impl ReconnectBackoff {
    fn new(base: Duration, max: Duration) -> Self {
        let seed = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15)
            | 1; // xorshift64 state must be nonzero
        let mut state = seed;
        ReconnectBackoff {
            base,
            max,
            attempt: 0,
            rng: Box::new(move || {
                // xorshift64*
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                ((state.wrapping_mul(0x2545F4914F6CDD1D)) >> 11) as f64 / (1u64 << 53) as f64
            }),
        }
    }

    #[cfg(test)]
    fn with_canned_rng(
        base: Duration,
        max: Duration,
        canned: impl FnMut() -> f64 + Send + 'static,
    ) -> Self {
        ReconnectBackoff {
            base,
            max,
            attempt: 0,
            rng: Box::new(canned),
        }
    }

    /// The exponential target for the upcoming attempt (pre-jitter),
    /// capped at `max`.
    fn target(&self) -> Duration {
        // base·2^(attempt) — saturating so a pathological attempt count
        // cannot overflow (and the cap binds first anyway).
        // Duration::saturating_mul takes u32; cap the shift so the
        // factor fits (2^32 ≈ 4.3e9 × any sane base already exceeds the
        // 60s cap long before attempt 32).
        let shift = self.attempt.min(31);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let grown = self.base.saturating_mul(factor);
        grown.min(self.max)
    }

    /// Next delay: full jitter in [0, target], target ≤ max. The attempt
    /// counter advances here (this call IS the retry).
    fn next_delay(&mut self) -> Duration {
        let target = self.target();
        self.attempt = self.attempt.saturating_add(1);
        let u = (self.rng)().clamp(0.0, 1.0);
        target.mul_f64(u)
    }

    /// Record how long the last session stayed connected; ≥ max resets
    /// the curve (healthy node → fresh exponential next time).
    fn session_lasted(&mut self, connected_for: Duration) {
        if connected_for >= self.max {
            self.attempt = 0;
        }
    }
}

/// Upper bound on one dispatch connect (TCP, TLS and the WebSocket
/// handshake). `connect_async` has no timeout of its own: on 2026-12-10 a
/// connect started just before the Mac slept never returned after it woke,
/// and the node sat in "Connecting" with no log line until it was
/// restarted. A timed-out attempt counts as one failed attempt and is
/// retried like any unreachable dispatch.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a node that lost dispatch keeps the Mac awake while it tries to
/// get back. Long enough to ride out a dispatch redeploy or a short network
/// drop; short enough that an outage does not hold a Mac awake for hours.
pub(crate) const KEEP_AWAKE_RECONNECT_GRACE: Duration = Duration::from_secs(10 * 60);

/// Runs one connect attempt under `limit`; a timeout becomes an IO
/// `TimedOut` error so the caller's retry path handles it unchanged.
pub(crate) async fn connect_with_timeout<T>(
    connect: impl std::future::Future<Output = Result<T, tokio_tungstenite::tungstenite::Error>>,
    limit: Duration,
) -> Result<T, tokio_tungstenite::tungstenite::Error> {
    match tokio::time::timeout(limit, connect).await {
        Ok(result) => result,
        Err(_) => Err(tokio_tungstenite::tungstenite::Error::Io(
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("connect to dispatch timed out after {}s", limit.as_secs()),
            ),
        )),
    }
}

/// The while-available keep-awake, owned across sessions by
/// [`run_until_exit`]. Generic over the guard so the policy is testable
/// without spawning caffeinate.
#[derive(Debug)]
pub(crate) struct KeepAwakeHold<G> {
    guard: Option<G>,
    disconnected_since: Option<std::time::Instant>,
    acquire: fn() -> G,
}

pub(crate) type ReconnectKeepAwake = KeepAwakeHold<crate::keepawake::AvailableKeepAwake>;

impl Default for ReconnectKeepAwake {
    fn default() -> Self {
        Self::new(crate::keepawake::AvailableKeepAwake::acquire)
    }
}

impl<G> KeepAwakeHold<G> {
    pub(crate) fn new(acquire: fn() -> G) -> Self {
        Self {
            guard: None,
            disconnected_since: None,
            acquire,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_held(&self) -> bool {
        self.guard.is_some()
    }

    /// A session registered: the node is back, the grace clock stops.
    pub(crate) fn registered(&mut self, available: bool) {
        self.disconnected_since = None;
        self.reconcile(available);
    }

    /// Hold while available, release while paused.
    pub(crate) fn reconcile(&mut self, available: bool) {
        match (available, self.guard.is_some()) {
            (true, false) => self.guard = Some((self.acquire)()),
            (false, true) => self.guard = None,
            _ => {}
        }
    }

    /// A session ended and the node will reconnect: keep holding until the
    /// node has been away from dispatch for longer than `grace`.
    pub(crate) fn disconnected(&mut self, now: std::time::Instant, grace: Duration) {
        let since = *self.disconnected_since.get_or_insert(now);
        if self.guard.is_some() && now.saturating_duration_since(since) >= grace {
            tracing::info!(
                grace_s = grace.as_secs(),
                "dispatch unreachable for the whole grace period — letting the Mac sleep"
            );
            self.guard = None;
        }
    }
}

/// PACKET 23: the process-level entry point callers use.
///
/// Wraps [`run_session`] in the reconnect loop: any non-terminal
/// disconnect (abnormal TLS abort, RST, clean close, stream end) sleeps
/// `connect_retry_delay` and starts a fresh session, reusing the SAME
/// initial-connect attempt budget each cycle (a disconnect means the node
/// was reachable before; the budget resets because a redeployed dispatch
/// is expected back within seconds, not to be counted against a 15-attempt
/// cold-start allowance). Shutdown, heartbeat-limit and upgrade-required
/// end the run; `Err` from a session's initial connect (dispatch fully
/// unreachable for `max_connect_attempts`) ends it too, preserving the
/// exit-1 contract launchd/systemd restart policies rely on.
pub async fn run(
    config: &ConnectionConfig,
    register: &RegisterMessage,
    obs: &Observability,
    shutdown: oneshot::Receiver<()>,
) -> anyhow::Result<()> {
    run_until_exit(config, register, obs, shutdown)
        .await
        .map(|_| ())
}

/// Variant of [`run`] for process owners that need to act on a terminal
/// lifecycle handoff (currently the installed CLI daemon's auto-upgrader).
/// Existing embedders keep the historical `run() -> Result<()>` API.
pub async fn run_until_exit(
    config: &ConnectionConfig,
    register: &RegisterMessage,
    obs: &Observability,
    mut shutdown: oneshot::Receiver<()>,
) -> anyhow::Result<ConnectionExit> {
    let request = config.handshake_request()?;

    // Initialize status snapshot with identity + dispatch URL.
    obs.update_status(|s| {
        s.connection = ConnectionState::Connecting;
        s.dispatch_url = Some(config.dispatch_url.clone());
        s.node_identity = Some(crate::status::NodeIdentity::from_register_fields(
            &register.chip,
            match register.platform {
                crate::protocol::Platform::Company => "company",
                crate::protocol::Platform::Community => "community",
            },
            &register.supervisor_version,
        ));
        s.allow_real_jobs = obs.allows_real_jobs();
        s.auto_upgrade_enabled = obs.auto_upgrade_enabled();
        s.last_error = None;
        // Optimistic: assume up to date until dispatch says otherwise. Cleared
        // on every connect so a freshly-upgraded node stops showing a stale
        // "update available" once it matches the latest.
        s.update_available = None;
    });

    // PACKET 28: jittered exponential backoff replaces the flat
    // connect_retry_delay here (packet 23's OWED: a dispatch redeploy
    // disconnects the whole fleet at once; flat 1s reconnects = thundering
    // herd). The initial-connect retry loop INSIDE a session keeps the
    // flat delay — launchd/systemd own cold-start cadence.
    let mut backoff =
        ReconnectBackoff::new(config.reconnect_backoff_base, config.reconnect_backoff_max);

    // D-10: the cache keys of the jobs this supervisor has seen, remembered
    // ACROSS sessions. The startup sweep of every (re)connect protects them
    // instead of sweeping blind; empty until the first job's terminal/cancel
    // sweep fills it.
    let mut last_protected: Vec<String> = Vec::new();

    // F4 CANCEL-ACK (at-least-once): cancel acks that could not be sent on a
    // live socket survive the session here and flush after the next
    // register. They do NOT survive a process exit (shutdown/heartbeat
    // limit): a restarting node's fresh sweep is the backstop for those.
    let mut pending_cancel_acks: Vec<JobCanceledAckMessage> = Vec::new();

    // The while-available keep-awake, held ACROSS reconnects (see
    // ReconnectKeepAwake). Dropped on every return from here.
    let mut keep_awake = ReconnectKeepAwake::default();

    loop {
        let session_start = std::time::Instant::now();
        // A reconnect after sleep says so in its register (2026-12-08).
        let mut this_register = register.clone();
        if sleep_watch::take_sleep_for_register() {
            this_register.last_offline_reason = Some(crate::protocol::OfflineReason::Sleep);
        }
        match run_session(
            config,
            &request,
            &this_register,
            obs,
            &mut shutdown,
            &mut last_protected,
            &mut pending_cancel_acks,
            &mut keep_awake,
        )
        .await
        {
            Ok(Disconnect::Shutdown) => return Ok(ConnectionExit::Shutdown),
            Ok(Disconnect::HeartbeatLimit) => return Ok(ConnectionExit::HeartbeatLimit),
            Ok(Disconnect::UpgradeRequired) => return Ok(ConnectionExit::UpgradeRequired),
            Ok(Disconnect::AutoUpgrade(version)) => {
                return Ok(ConnectionExit::AutoUpgrade { version });
            }
            Ok(disconnect @ (Disconnect::Abnormal | Disconnect::Clean)) => {
                if !config.reconnect {
                    return Ok(ConnectionExit::Disconnected);
                }
                // A session that held ≥ the cap-window was healthy: start
                // a fresh exponential cycle. A short one keeps climbing.
                backoff.session_lasted(session_start.elapsed());
                keep_awake.disconnected(std::time::Instant::now(), KEEP_AWAKE_RECONNECT_GRACE);
                let retry_delay = backoff.next_delay();
                tracing::warn!(
                    reason = ?disconnect,
                    retry_delay_ms = retry_delay.as_millis(),
                    backoff_attempt = backoff.attempt,
                    "disconnected from dispatch — reconnecting"
                );
                obs.log(LogLine::warn("Dispatch disconnected — reconnecting…"));
                obs.update_status(|s| s.connection = ConnectionState::Reconnecting);
                tokio::select! {
                    biased;
                    _ = &mut shutdown => {
                        tracing::info!("shutdown signal during reconnect backoff — exiting");
                        obs.update_status(|s| s.connection = ConnectionState::Disconnected);
                        return Ok(ConnectionExit::Shutdown);
                    }
                    _ = tokio::time::sleep(retry_delay) => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// The whole-frame log for a server frame that failed to parse. A malformed
/// jobAssign may still carry per-attempt delivery grants (driffs SDK-A2), so
/// neither half of the line prints raw input:
/// - the text is redacted first ([`crate::protocol::redact_frame_for_log`]);
/// - the parser error is logged by its shape only (category, line, column).
///   serde_json's message quotes the input it rejected (`invalid type:
///   string "<value>"`, `unknown variant "<value>"`), so a delivery of the
///   wrong shape would carry the grant into the message. Scrubbing known
///   substrings cannot work here: the value is the secret, and the key can be
///   spelled through a JSON escape that a substring match never sees.
fn log_unparseable_server_frame(error: &serde_json::Error, text: &str) {
    tracing::warn!(
        error_kind = ?error.classify(),
        line = error.line(),
        column = error.column(),
        frame = %crate::protocol::redact_frame_for_log(text),
        "unparseable frame from server"
    );
}

fn log_server_message(msg: &ServerMessage, allow_real_jobs: bool) {
    match msg {
        ServerMessage::JobAssign(assign) => {
            if allow_real_jobs {
                tracing::info!(
                    job_id = %assign.job_id,
                    kind = ?assign.kind,
                    frames = assign.duration_frames,
                    "← jobAssign — accepting real job"
                );
            } else {
                tracing::warn!(
                    job_id = %assign.job_id,
                    kind = ?assign.kind,
                    frames = assign.duration_frames,
                    "← jobAssign — real jobs disabled; NOT accepting"
                );
            }
        }
        ServerMessage::Ping(_) => tracing::debug!("← ping"),
        ServerMessage::Cancel(c) => tracing::info!(job_id = %c.job_id, "← cancel"),
        ServerMessage::TaskAssign(t) => tracing::info!(
            job_id = %t.job_id,
            task = %t.task,
            items = t.items.len(),
            "← taskAssign"
        ),
        ServerMessage::UpdateAvailable(u) => tracing::info!(
            supervisor = %u.supervisor_version,
            payload = %u.payload_version,
            "← updateAvailable"
        ),
    }
}

#[cfg(test)]
mod tests;
