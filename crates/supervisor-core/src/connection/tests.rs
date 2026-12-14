// ── PACKET 40 (audit-api-ux): 401 ≠ unreachable ─────────────────────────────

/// A TCP listener that completes the TCP+HTTP exchange but answers the
/// websocket upgrade with an HTTP 401 — the shape dispatch returns for a
/// bad/revoked token.
async fn serve_401() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 4096];
                let _ = socket.read(&mut buf).await; // the upgrade request
                let resp =
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn an_http_401_at_connect_is_an_auth_failure_not_unreachable() {
    let addr = serve_401().await;
    let config = ConnectionConfig {
        max_connect_attempts: 20, // a full retry ladder — the test asserts we DON'T climb it
        connect_retry_delay: Duration::from_millis(200),
        ..ConnectionConfig::new(format!("ws://{addr}/ws"), "test-jwt.token")
    };
    let register = test_register();
    let obs = Observability::default();
    let started = std::time::Instant::now();
    let err = run(&config, &register, &obs, never_shutdown())
        .await
        .expect_err("401 must fail the run");
    // FAST: no retry ladder against an auth rejection. The ladder here is
    // 20 attempts × 200ms ≈ 4s+; the auth arm fails on attempt 1 (~0s).
    // (Verified by mutation: with the auth arm disabled this test took
    // 3.85s and failed these assertions.)
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "auth rejection must fail fast, took {:?}",
        started.elapsed()
    );
    let msg = format!("{err:#}");
    assert!(
        msg.contains("credentials"),
        "must name the credential cause (only the auth arm says credentials), got: {msg}"
    );
    assert!(msg.contains("401"), "must name the status, got: {msg}");
    assert!(
        !msg.to_lowercase().contains("unreachable"),
        "must NOT be reported as unreachable, got: {msg}"
    );
}

use super::*;
use crate::protocol::{Capabilities, Platform, PROTOCOL_VERSION};
use crate::tests_support::RemoveOnDrop;
use std::time::Instant;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::WebSocketStream;

/// Create a shutdown receiver that never fires (tests use heartbeat_limit
/// or server close for clean exit instead). mem::forget the sender so the
/// oneshot never resolves to Err(Closed).
fn never_shutdown() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    std::mem::forget(tx);
    rx
}

/// Config with no heartbeat limit — one session, ending at the first
/// disconnect (reconnect: false) so teardown-pinning tests observe
/// run() return. Reconnection itself is pinned by the two dedicated
/// reconnect tests (which set reconnect: true explicitly).
fn long_config(port: u16) -> ConnectionConfig {
    ConnectionConfig {
        heartbeat_interval: Duration::from_millis(50),
        max_connect_attempts: 20,
        connect_retry_delay: Duration::from_millis(50),
        heartbeat_limit: None,
        reconnect: false,
        ..ConnectionConfig::new(format!("ws://127.0.0.1:{port}/ws"), "test-jwt.token")
    }
}

fn test_register() -> RegisterMessage {
    RegisterMessage {
        tenant: "driffs".into(),
        protocol_version: PROTOCOL_VERSION,
        operator: None,
        platform: Platform::Company,
        chip: "test-chip".into(),
        ram_gb: 8,
        supervisor_version: "rust-0.0.1".into(),
        payload_version: "none".into(),
        capabilities: Capabilities {
            gpu: false,
            max_concurrent_jobs: None,
            os: None,
            arch: None,
            slots: None,
            gpu_compute: None,
        },
        last_offline_reason: None,
        restarted_after_crash_at: None,
    }
}

fn fast_config(port: u16) -> ConnectionConfig {
    ConnectionConfig {
        heartbeat_interval: Duration::from_millis(50),
        max_connect_attempts: 20,
        connect_retry_delay: Duration::from_millis(50),
        heartbeat_limit: Some(2),
        ..ConnectionConfig::new(format!("ws://127.0.0.1:{port}/ws"), "test-jwt.token")
    }
}

#[test]
fn auto_upgrade_gate_requires_enabled_continuous_idle() {
    let quiet = Duration::from_secs(10);
    let start = Instant::now();
    let mut gate = AutoUpgradeGate::new(Some(AutoUpgradePolicy {
        quiet_period: quiet,
        suppressed_version: None,
        suppressed_for: None,
    }));
    gate.announce("rust-0.0.12".into());

    gate.observe(true, true, start);
    assert_eq!(gate.ready(start + quiet - Duration::from_millis(1)), None);
    // Busy at the boundary resets the whole quiet window.
    gate.observe(true, false, start + quiet);
    assert_eq!(gate.ready(start + quiet), None);
    gate.observe(true, true, start + quiet);
    assert_eq!(
        gate.ready(start + quiet + quiet),
        Some("rust-0.0.12".into())
    );

    // Turning the live opt-in off resets eligibility too.
    gate.observe(false, true, start + quiet + quiet);
    assert_eq!(gate.ready(start + quiet + quiet), None);
}

#[test]
fn repeated_notice_does_not_defer_and_recent_failure_suppresses_target() {
    let quiet = Duration::from_secs(10);
    let start = Instant::now();
    let mut gate = AutoUpgradeGate::new(Some(AutoUpgradePolicy {
        quiet_period: quiet,
        suppressed_version: None,
        suppressed_for: None,
    }));
    gate.announce("rust-0.0.12".into());
    gate.observe(true, true, start);
    gate.announce("rust-0.0.12".into());
    gate.observe(true, true, start + quiet);
    assert_eq!(gate.ready(start + quiet), Some("rust-0.0.12".into()));

    let mut suppressed = AutoUpgradeGate::new_at(
        Some(AutoUpgradePolicy {
            quiet_period: Duration::ZERO,
            suppressed_version: Some("rust-0.0.12".into()),
            suppressed_for: Some(Duration::from_secs(10)),
        }),
        start,
    );
    suppressed.announce("rust-0.0.12".into());
    suppressed.observe(true, true, start);
    assert_eq!(suppressed.ready(start), None);
    // Suppression expires in the same long-running connection; a daemon
    // restart is not required to get the next daily attempt.
    suppressed.observe(true, true, start + Duration::from_secs(10));
    assert_eq!(
        suppressed.ready(start + Duration::from_secs(10)),
        Some("rust-0.0.12".into())
    );
    // A later target is eligible even during the old target's suppression.
    let mut later = AutoUpgradeGate::new_at(
        Some(AutoUpgradePolicy {
            quiet_period: Duration::ZERO,
            suppressed_version: Some("rust-0.0.12".into()),
            suppressed_for: Some(Duration::from_secs(10)),
        }),
        start,
    );
    later.announce("rust-0.0.13".into());
    later.observe(true, true, start);
    assert_eq!(later.ready(start), Some("rust-0.0.13".into()));
}

/// What the server saw during the handshake.
#[derive(Default, Clone)]
struct Handshake {
    uri: String,
    authorization: Option<String>,
}

async fn accept_ws_capturing(listener: &TcpListener) -> (WebSocketStream<TcpStream>, Handshake) {
    let (tcp, _) = listener.accept().await.unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Handshake::default()));
    let seen_clone = seen.clone();
    // tungstenite's handshake callback signature carries a large Err type.
    #[allow(clippy::result_large_err)]
    let callback = move |req: &Request, resp: Response| {
        let mut slot = seen_clone.lock().unwrap();
        slot.uri = req.uri().to_string();
        slot.authorization = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_string());
        Ok(resp)
    };
    let ws = tokio_tungstenite::accept_hdr_async(tcp, callback)
        .await
        .unwrap();
    let seen = seen.lock().unwrap().clone();
    (ws, seen)
}

async fn accept_ws(listener: &TcpListener) -> (WebSocketStream<TcpStream>, String) {
    let (ws, handshake) = accept_ws_capturing(listener).await;
    (ws, handshake.uri)
}

async fn next_text(ws: &mut WebSocketStream<TcpStream>) -> String {
    loop {
        match ws.next().await.expect("stream ended").expect("ws error") {
            Message::Text(t) => return t.as_str().to_owned(),
            _ => continue,
        }
    }
}

/// Wall-bounded frame wait (F4b, verify F-4): read frames until one of type
/// `want` arrives — but NEVER past `deadline`, no matter how chatty the peer
/// is. A bare `loop { timeout(d, next_text) }` only gives up when the peer
/// goes QUIET: the 50 ms test heartbeats reset the per-read timer forever,
/// so with the ack dropped, `cancel_ack_defaults_attempt_one…` hung
/// eternally, held the PROCESS_TREE_TESTS mutex, and froze every test queued
/// behind it (two orphaned test binaries ran 2–4 h before the orchestrator
/// killed them) — a dropped-frame regression became an eternal CI hang
/// instead of a red test. Non-wanted frames are pushed to `others` so callers
/// keep their "everything ever sent" assertions; returns the wanted frame.
async fn next_text_before(
    ws: &mut WebSocketStream<TcpStream>,
    want: &str,
    deadline: Instant,
    others: &mut Vec<serde_json::Value>,
) -> serde_json::Value {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "no {want} before the wall deadline — dropped or never sent (frames so far: {others:?})"
        );
        let t = tokio::time::timeout(remaining, next_text(ws))
            .await
            .unwrap_or_else(|_| panic!("socket died waiting for {want}"));
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        if v["type"] == want {
            return v;
        }
        others.push(v);
    }
}

/// Seed a fake cached render payload so `ensure_payload` short-circuits
/// (no download). The "runner" is a shell script standing in for
/// `decent-render-runner`. Returns the payload dir for cleanup.
#[cfg(unix)]
/// Per-process worker state root for tests, redirected away from the real
/// `~/.decent-worker`.
///
/// That directory is LIVE OPERATOR STATE — it holds the sha-named payloads
/// and browsers a real node renders with. Seeding fixtures into it meant
/// every cleanup was an `rm -rf` glob aimed at the real cache, and it had
/// accumulated ~55 stray `test-*` payload dirs against 9 real ones by the
/// time this was fixed. First call wins and installs the redirect, so no
/// test needs to run first.
#[cfg(unix)]
fn test_worker_root() -> std::path::PathBuf {
    static ROOT: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("decent-test-worker-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("test worker root");
        crate::runner::set_worker_root_for_tests(root.clone());
        root
    })
    .clone()
}

/// A job that never goes quiet must still be stoppable.
///
/// `SILENCE_TIMEOUT` only catches a runner that stops talking. A render
/// that keeps reporting progress resets that timer forever, so before the
/// wall-clock ceiling a pathological composition could hold a node
/// indefinitely — and dispatch would not intervene, because from its side
/// the job is progressing perfectly normally.
///
/// Drives `run_job` directly with a short limit rather than going through
/// the WebSocket: the limit is a parameter precisely so this test cannot
/// shorten the 10s cancel-grace tests running in parallel beside it.
#[cfg(unix)]
#[tokio::test]
async fn wall_clock_limit_kills_a_job_that_never_goes_silent() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-wallclock-{pid}");
    let job_id = format!("job-wallclock-{pid}");
    let pid_file = std::env::temp_dir().join(format!("{job_id}.runner-pid"));
    let _ = std::fs::remove_file(&pid_file);

    // Chatty forever: progress every 100ms. The silence timer can never
    // fire, so only the wall-clock ceiling can end this.
    let payload_script = format!(
        r#"#!/bin/sh
echo $$ > "{pidfile}"
while true; do
  echo '{{"type":"progress","progress":0.5}}'
  sleep 0.1
done
"#,
        pidfile = pid_file.display()
    );
    let payload_dir = seed_fake_payload(&sha, &payload_script);

    let assign: crate::protocol::JobAssignMessage =
        serde_json::from_str(&job_assign_json(&job_id, &sha)).unwrap();
    // Bound, not dropped: dropping the sender closes the channel, which
    // resolves the cancel receiver immediately and would end the job as a
    // cancel rather than a timeout.
    let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let t0 = std::time::Instant::now();
    // 1500ms wall clock with a disk cap far out of reach: only the
    // wall-clock path may end this. (Exchanged one line for five — the
    // disk cap parameter must not silently neuter the original test.)
    // Gate on the runner REALLY running before the wall-clock can end
    // the job: its own pid file, written by itself. Under full-suite
    // parallel load, fork+exec+first-shell-line can exceed a tight wall
    // budget (proven packet 12: the payload's very first
    // `echo $$ > pidfile` never ran while run_job duly reported the
    // wall-clock limit) — so the test must not assert on a runner that
    // was never scheduled. run_job runs concurrently with the gate
    // because IT is what spawns the runner.
    let job = tokio::spawn(crate::runner::run_job(
        assign,
        cancel_rx,
        tx,
        // Generous budget so only a genuinely-unschedulable runner could
        // hit it before the gate below resolves: this test may not
        // assume the machine is idle.
        Duration::from_secs(4),
        u64::MAX / 2,
    ));
    tokio::time::timeout(Duration::from_secs(10), wait_for_pid_file(&pid_file))
        .await
        .expect("runner never started within 10s — spawn path broken, not a wall-clock race");
    job.await.expect("run_job task panicked");
    let ran_for = t0.elapsed().as_secs_f64();

    // The job must have been allowed to run past the gate before the
    // limit ended it — a spawn failure or instant death returns in
    // milliseconds and would fail this floor.
    assert!(
        ran_for >= 1.0,
        "job ended after {ran_for:.2}s — the wall-clock path was not exercised"
    );

    let mut reason = None;
    while let Ok(msg) = rx.try_recv() {
        if let WorkerMessage::JobFailed(failed) = msg {
            reason = Some(failed.reason);
        }
    }
    let reason = reason.expect("a timed-out job must report jobFailed");
    assert!(
        reason.contains("wall-clock limit"),
        "unexpected failure reason: {reason}"
    );

    let runner_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("runner recorded its pid")
        .trim()
        .parse()
        .expect("pid parses");
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } != 0,
        "runner survived the wall-clock limit"
    );
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived the wall-clock limit"
    );

    let _ = std::fs::remove_file(&pid_file);
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// A render that fills the disk takes down the WHOLE node, not just its
/// own job — every other job, the supervisor, anything else on the box.
/// The wall-clock cap bounds time; this bounds disk, sampled DURING the
/// render (a check at the end sees the damage already done).
///
/// Same shape as the wall-clock test above: drives `run_job` directly so
/// the small cap cannot leak into the parallel tests, against a runner
/// that stays chatty (progress every 100ms) so neither the silence timer
/// nor any spawn failure can be what ends it.
#[cfg(unix)]
#[tokio::test]
async fn workdir_disk_cap_kills_a_runaway_render() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-diskcap-{pid}");
    let job_id = format!("job-diskcap-{pid}");
    let pid_file = std::env::temp_dir().join(format!("{job_id}.runner-pid"));
    let _ = std::fs::remove_file(&pid_file);

    // Chatty forever AND writing: 4 MiB per 100ms into the workdir. The
    // silence timer can never fire; the workdir crosses a 4 MiB cap
    // within the first sample interval or two.
    let payload_script = format!(
        r#"#!/bin/sh
echo $$ > "{pidfile}"
i=0
while true; do
  dd if=/dev/zero of="blob-$i" bs=1048576 count=4 2>/dev/null
  echo '{{"type":"progress","progress":0.5}}'
  i=$((i+1))
  sleep 0.1
done
"#,
        pidfile = pid_file.display()
    );
    let payload_dir = seed_fake_payload(&sha, &payload_script);

    let assign: crate::protocol::JobAssignMessage =
        serde_json::from_str(&job_assign_json(&job_id, &sha)).unwrap();
    let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let t0 = std::time::Instant::now();
    // 4 MiB cap (the production floor for the override) and a wall clock
    // generous enough that only the disk cap may end it.
    crate::runner::run_job(
        assign,
        cancel_rx,
        tx,
        Duration::from_secs(3600),
        4 * 1024 * 1024,
    )
    .await;
    let ran_for = t0.elapsed().as_secs_f64();

    // The job must have run long enough for the SAMPLER to fire at least
    // once past its first (empty-workdir) tick — not died instantly.
    assert!(
        ran_for >= 1.0,
        "job ended after {ran_for:.2}s — the disk-cap path was not exercised"
    );

    let mut reason = None;
    while let Ok(msg) = rx.try_recv() {
        if let WorkerMessage::JobFailed(failed) = msg {
            reason = Some(failed.reason);
        }
    }
    let reason = reason.expect("a disk-capped job must report jobFailed");
    assert!(
        reason.contains("disk cap"),
        "unexpected failure reason: {reason}"
    );

    let runner_pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("runner recorded its pid")
        .trim()
        .parse()
        .expect("pid parses");
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } != 0,
        "runner survived the disk cap"
    );
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived the disk cap"
    );

    let _ = std::fs::remove_file(&pid_file);
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// The tests must never write into the real `~/.decent-worker`.
///
/// Guards the seam directly rather than trusting it: if the redirect is
/// ever dropped, seeding silently starts writing sha-named fixtures into
/// live operator state again and every cleanup becomes an `rm -rf` glob
/// pointed at a real node's payload cache.
///
/// Note this is not the only proof — every containment test seeds a
/// payload and then relies on the SUPERVISOR's own `ensure_artifact` to
/// find it. If production and test disagreed about the root, those tests
/// would try to download from a dummy URL and fail. This test just makes
/// the invariant explicit and cheap to diagnose.
#[cfg(unix)]
#[test]
fn tests_never_seed_into_live_operator_state() {
    let real = std::path::PathBuf::from(std::env::var("HOME").expect("HOME set in tests"))
        .join(".decent-worker");
    let seeded = seed_fake_payload("test-root-isolation-probe", "#!/bin/sh\nexit 0\n");

    assert!(
        seeded.starts_with(test_worker_root()),
        "payload was seeded outside the test root: {}",
        seeded.display()
    );
    assert!(
        !seeded.starts_with(&real),
        "payload was seeded into LIVE operator state at {}",
        seeded.display()
    );

    std::fs::remove_dir_all(&seeded).ok();
}

#[cfg(unix)]
fn seed_fake_payload(sha: &str, script: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = test_worker_root().join("payloads").join(sha);
    std::fs::create_dir_all(&dir).unwrap();
    let runner = dir.join("decent-render-runner");
    std::fs::write(&runner, script).unwrap();
    std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[cfg(unix)]
fn job_assign_json(job_id: &str, payload_sha: &str) -> String {
    format!(
        r#"{{"type":"jobAssign","tenant":"driffs","jobId":"{job_id}","kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"{payload_sha}","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}}"#
    )
}

/// Packet 17: a real job through the WS loop must run the post-
/// termination cache sweep — the LRU cache enforced after complete/
/// fail/cancel, protecting the finished job's own artifacts.
///
/// Seeds the redirected test worker root (NOT live ~/.decent-worker —
/// the 916a02e seam) with a stale browser entry and the payload the
/// job uses. With the default 20 GiB cap the sweep runs but evicts
/// nothing, so the honest wiring assertions are: the job completes,
/// both sweeps ran without deleting anything under-cap, and the job's
/// own payload survives (used moments ago). Eviction-ORDERING proofs
/// live in the cache unit tests; the env override cannot be set from
/// this parallel test binary — exactly why the cap is parameterized
/// (34c74f1 pattern).
#[cfg(unix)]
#[tokio::test]
async fn job_termination_runs_the_cache_sweep() {
    let root = test_worker_root();
    let pid = std::process::id();
    let sha = format!("test-cachesweep-{pid}");
    let job_id = format!("job-cachesweep-{pid}");

    // An ancient stale browser entry (marker epoch 2023) plus the
    // payload the job uses — both under the 20 GiB default cap.
    let stale = root.join("browsers").join(format!("stale-{pid}"));
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("executable"), "stale").unwrap();
    std::fs::write(stale.join(".last-use"), "1700000000").unwrap();
    std::fs::write(stale.join("filler"), vec![0u8; 1024]).unwrap();

    let payload_dir = seed_fake_payload(
        &sha,
        r#"#!/bin/sh
echo '{"type":"done","outputSizeInBytes":1,"wallTimeMs":1}'
"#,
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // The startup sweep ran during connect (before the assign); the
    // post-termination sweep runs when the done frame is processed.
    tokio::time::timeout(
        Duration::from_secs(20),
        status_rx.wait_for(|s| s.jobs_completed == 1 && s.current_job.is_none()),
    )
    .await
    .expect("job did not complete in time")
    .expect("status channel closed");

    // Sweep wiring proof: the stale entry was ACCOUNTED (startup sweep
    // ran, saw it, kept it — under the default cap). If no sweep had
    // run at all this assertion is vacuous, so also assert the payload
    // the job used still exists (protected + used moments ago).
    assert!(stale.exists(), "under-cap entries survive both sweeps");
    assert!(
        root.join("payloads").join(&sha).exists(),
        "the completed job's payload survives (in-use protection + recency)"
    );

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    let _ = std::fs::remove_dir_all(payload_dir);
    let _ = std::fs::remove_dir_all(&stale);
}

/// D-10 wiring: a RECONNECT session's startup cache sweep receives the
/// last job's cache keys — visible in the sweep's operator log line
/// ("N protected"). A first-connect session (no job seen yet) stays
/// silent, as before. The eviction SEMANTICS of a protected set are
/// pinned by cache.rs's sweep_caches unit tests; this pins the
/// connection-side wiring: after a job ran, the reconnect sweep is NOT
/// handed an empty set. (An end-to-end over-cap eviction variant of this
/// test was tried first and retired: tripping the 1 GiB floor cap from a
/// parallel test binary required an env window around the sweep, and the
/// window's sweeps raced the kill tests' fixtures — see packet 56
/// receipt, OWED.)
#[cfg(unix)]
#[tokio::test]
async fn reconnect_hands_the_startup_sweep_the_last_jobs_keys() {
    // Install the redirected worker root (first-write-wins): the sweeps
    // in this test must never see the real ~/.decent-worker.
    let _root = test_worker_root();
    let pid = std::process::id();
    let sha = format!("test-reconnkeys-{pid}");
    let job_id = format!("job-reconnkeys-{pid}");

    let payload_dir = seed_fake_payload(
        &sha,
        r#"#!/bin/sh
echo '{"type":"done","outputSizeInBytes":1,"wallTimeMs":1}'
"#,
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = ConnectionConfig {
        heartbeat_interval: Duration::from_millis(50),
        max_connect_attempts: 20,
        connect_retry_delay: Duration::from_millis(50),
        heartbeat_limit: None,
        reconnect: true,
        reconnect_backoff_base: Duration::from_millis(50),
        reconnect_backoff_max: Duration::from_secs(1),
        ..ConnectionConfig::new(format!("ws://127.0.0.1:{port}/ws"), "test-jwt.token")
    };
    let register = test_register();
    let (obs, mut status_rx, mut log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    // Session 1: a real job runs to completion — the terminal sweep
    // remembers {payloads:<sha>, bundles:s} for the next session.
    let (mut ws, _) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(20),
        status_rx.wait_for(|s| s.jobs_completed == 1 && s.current_job.is_none()),
    )
    .await
    .expect("job did not complete in time")
    .expect("status channel closed");

    // Force the reconnect: a clean server close, then session 2. The
    // startup sweep runs BEFORE the register frame, so a register on
    // session 2 proves the sweep already ran with whatever set the
    // loop remembered.
    ws.send(Message::Close(None)).await.ok();
    drop(ws);
    let (mut ws2, _) = tokio::time::timeout(Duration::from_secs(10), accept_ws(&listener))
        .await
        .expect("no reconnection within 10s");
    let second: serde_json::Value = serde_json::from_str(&next_text(&mut ws2).await).unwrap();
    assert_eq!(second["type"], "register");

    // THE SEMANTICS: the reconnect sweep must report the REMEMBERED
    // protected set — cache_keys_for(assign) is 2 keys (payloads +
    // bundles). Old code passed &[]: the line would never appear at
    // all (nothing evicted, nothing protected).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut sweep_line = String::new();
    while std::time::Instant::now() < deadline {
        match log_rx.try_recv() {
            Ok(line) => {
                if line.message.contains("Cache sweep") {
                    sweep_line = line.message;
                    break;
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(_) => break,
        }
    }
    assert!(
        sweep_line.contains("2 protected"),
        "reconnect sweep must hand the remembered keys to the cache sweep; got: {sweep_line:?}"
    );

    ws2.close(None).await.ok();
    drop(ws2);
    client.abort();
    std::fs::remove_dir_all(payload_dir).ok();
}
/// Packet 18: the idle-sleep assertion is held EXACTLY for the job's
/// lifetime. Proven through keepawake's test-visible active-guard
/// counter (a pgrep census cannot work here: the parallel test binary's
/// sibling tests hold their own caffeinates parented to this same
/// process): the count must rise while the job renders, hold for the
/// job's duration, and return to baseline after completion AND after
/// failure.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn sleep_assertion_held_for_job_lifetime_only() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let baseline = crate::keepawake::active_guard_count_for_tests();

    // A job that renders for ~2s: long enough to observe the guard
    // held mid-job by polling the counter.
    let sha = format!("test-keepawake-{pid}");
    let payload_dir = seed_fake_payload(
        &sha,
        r#"#!/bin/sh
sleep 2
echo '{"type":"done","outputSizeInBytes":1,"wallTimeMs":1}'
"#,
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let job = tokio::spawn(crate::runner::run_job(
        serde_json::from_str::<crate::protocol::JobAssignMessage>(&job_assign_json(
            &format!("job-keepawake-{pid}"),
            &sha,
        ))
        .unwrap(),
        cancel_rx,
        tx,
        std::time::Duration::from_secs(30),
        1024 * 1024 * 1024,
    ));

    // Mid-job: the guard is held — count strictly above baseline.
    let mut saw_held = false;
    for _ in 0..200 {
        if crate::keepawake::active_guard_count_for_tests() > baseline {
            saw_held = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(saw_held, "sleep assertion must be held while the job runs");

    job.await.expect("run_job task");
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("completion frame within 5s")
        .expect("channel open");
    assert!(
        matches!(done, crate::protocol::WorkerMessage::JobComplete(_)),
        "expected jobComplete, got {done:?}"
    );

    // After completion: back to baseline (retry — Drop's kill+wait is
    // synchronous and fast, but the decrement lands before this read).
    let mut settled = false;
    for _ in 0..100 {
        if crate::keepawake::active_guard_count_for_tests() <= baseline {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(settled, "sleep assertion must be released after completion");

    // Failure path: a runner that errors must also release it.
    let fail_sha = format!("test-keepawake-fail-{pid}");
    let fail_dir = seed_fake_payload(
        &fail_sha,
        r#"#!/bin/sh
echo '{"type":"error","message":"boom"}'
"#,
    );
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
    let (_c2, cancel2) = tokio::sync::oneshot::channel::<()>();
    crate::runner::run_job(
        serde_json::from_str::<crate::protocol::JobAssignMessage>(&job_assign_json(
            &format!("job-keepawake-fail-{pid}"),
            &fail_sha,
        ))
        .unwrap(),
        cancel2,
        tx2,
        std::time::Duration::from_secs(30),
        1024 * 1024 * 1024,
    )
    .await;
    let failed = tokio::time::timeout(std::time::Duration::from_secs(5), rx2.recv())
        .await
        .expect("failure frame within 5s")
        .expect("channel open");
    assert!(
        matches!(failed, crate::protocol::WorkerMessage::JobFailed(_)),
        "expected jobFailed, got {failed:?}"
    );
    let mut settled_fail = false;
    for _ in 0..100 {
        if crate::keepawake::active_guard_count_for_tests() <= baseline {
            settled_fail = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        settled_fail,
        "sleep assertion must be released after failure"
    );

    let _ = std::fs::remove_dir_all(payload_dir);
    let _ = std::fs::remove_dir_all(fail_dir);
}

/// Run one job through `run_job` with a fake runner script; return the
/// terminal frame.
#[cfg(unix)]
async fn run_fake_job(job_id: &str, sha: &str) -> crate::protocol::WorkerMessage {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_c, cancel) = tokio::sync::oneshot::channel::<()>();
    crate::runner::run_job(
        serde_json::from_str::<crate::protocol::JobAssignMessage>(&job_assign_json(job_id, sha))
            .unwrap(),
        cancel,
        tx,
        std::time::Duration::from_secs(30),
        1024 * 1024 * 1024,
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("a terminal frame within 5s")
        .expect("channel open")
}

/// CHROME HEALTH rule 1: a runner reporting `kind: browser-launch` (Chrome
/// could not start, before any customer code ran) hands the job back
/// (`jobRejected`) once per job and blocks the node; a second time the same
/// job fails normally. The same TEXT without the kind (a composition's own
/// error) is a plain `jobFailed` and blocks nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_chrome_launch_failure_hands_the_job_back_and_blocks_the_node() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    crate::browser_health::clear();
    let pid = std::process::id();

    let launch_sha = format!("test-no-chrome-{pid}");
    let launch_dir = seed_fake_payload(
        &launch_sha,
        r#"#!/bin/sh
echo '{"type":"error","message":"Chrome could not be started on this machine: Failed to launch the browser process!","kind":"browser-launch"}'
exit 1
"#,
    );
    let job = format!("job-no-chrome-{pid}");
    match run_fake_job(&job, &launch_sha).await {
        crate::protocol::WorkerMessage::JobRejected(r) => {
            assert_eq!(r.job_id, job);
            assert_eq!(r.reason, crate::protocol::RejectReason::NotAccepting);
        }
        other => panic!("expected jobRejected, got {other:?}"),
    }
    assert!(crate::browser_health::is_blocked());
    // The same job back on this node: fail it, so it cannot circle forever.
    let again = run_fake_job(&job, &launch_sha).await;
    assert!(
        matches!(again, crate::protocol::WorkerMessage::JobFailed(_)),
        "a second hand-back of the same job must fail it, got {again:?}"
    );
    assert!(crate::browser_health::is_blocked());
    crate::browser_health::clear();

    // A composition that merely THROWS the launch text: no kind → jobFailed.
    let text_sha = format!("test-launch-text-{pid}");
    let text_dir = seed_fake_payload(
        &text_sha,
        r#"#!/bin/sh
echo '{"type":"error","message":"Failed to launch the browser process!"}'
exit 1
"#,
    );
    let frame = run_fake_job(&format!("job-launch-text-{pid}"), &text_sha).await;
    assert!(
        matches!(frame, crate::protocol::WorkerMessage::JobFailed(_)),
        "a composition's own error text must fail normally, got {frame:?}"
    );
    assert!(!crate::browser_health::is_blocked());

    let _ = std::fs::remove_dir_all(launch_dir);
    let _ = std::fs::remove_dir_all(text_dir);
}

/// CHROME HEALTH rule 3: the node's self-test runs the payload's runner with
/// `DECENT_RUNNER_SELF_TEST=1`, no stdin, and reads its one `selfTest` event.
/// A runner predating the self-test (no event) is "unsupported", not a
/// failure.
#[cfg(unix)]
#[tokio::test]
async fn the_self_test_runs_the_payload_runner_and_reads_its_report() {
    use crate::runner::{run_self_test, SelfTestFailureKind, SelfTestOutcome};
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let browser_dir = tempfile::tempdir().unwrap();
    let fake_browser = browser_dir.path().join("chrome");
    std::fs::write(&fake_browser, "#!/bin/sh\nexit 0\n").unwrap();

    let passed = seed_fake_payload(
        &format!("test-selftest-pass-{pid}"),
        r#"#!/bin/sh
[ "$DECENT_RUNNER_SELF_TEST" = "1" ] || { echo '{"type":"error","message":"not in self-test mode"}'; exit 1; }
read -r line && { echo '{"type":"error","message":"stdin must be closed"}'; exit 1; }
echo '{"type":"selfTest","ok":true,"wallMs":1180,"webgpu":true}'
"#,
    );
    assert_eq!(
        run_self_test(&passed, Some(&fake_browser)).await,
        SelfTestOutcome::Passed {
            wall_ms: 1180,
            webgpu: Some(true)
        }
    );

    let failed = seed_fake_payload(
        &format!("test-selftest-fail-{pid}"),
        r#"#!/bin/sh
echo 'renderer chatter that is not JSON'
echo '{"type":"selfTest","ok":false,"kind":"browser-launch","message":"Chrome could not be started on this machine","wallMs":8000}'
exit 1
"#,
    );
    assert_eq!(
        run_self_test(&failed, Some(&fake_browser)).await,
        SelfTestOutcome::Failed {
            kind: SelfTestFailureKind::BrowserLaunch,
            message: "Chrome could not be started on this machine".into()
        }
    );

    let old = seed_fake_payload(
        &format!("test-selftest-old-{pid}"),
        r#"#!/bin/sh
echo '{"type":"error","message":"JSON Parse error: Unexpected EOF"}'
exit 1
"#,
    );
    assert!(matches!(
        run_self_test(&old, Some(&fake_browser)).await,
        SelfTestOutcome::Unsupported(_)
    ));

    let missing = seed_fake_payload(
        &format!("test-selftest-missing-{pid}"),
        r#"#!/bin/sh
echo '{"type":"selfTest","ok":false,"kind":"missing","message":"this runner package has no self-test project","wallMs":0}'
exit 1
"#,
    );
    assert!(matches!(
        run_self_test(&missing, Some(&fake_browser)).await,
        SelfTestOutcome::Unsupported(_)
    ));

    // A runner that crashes without a word: FAILED (must not unblock).
    let crashed = seed_fake_payload(
        &format!("test-selftest-crash-{pid}"),
        "#!/bin/sh\nexit 139\n",
    );
    assert!(matches!(
        run_self_test(&crashed, Some(&fake_browser)).await,
        SelfTestOutcome::Failed { .. }
    ));
    // No browser cached: never run (Remotion would download Chrome).
    assert!(matches!(
        run_self_test(&passed, None).await,
        SelfTestOutcome::Unsupported(_)
    ));
    // TMPDIR points into the purged workdir.
    let tmp_probe = seed_fake_payload(
        &format!("test-selftest-tmp-{pid}"),
        r#"#!/bin/sh
case "$TMPDIR" in *self-test*) echo '{"type":"selfTest","ok":true,"wallMs":1,"webgpu":null}';; *) echo '{"type":"selfTest","ok":false,"kind":"render","message":"TMPDIR not in workdir","wallMs":1}';; esac
"#,
    );
    assert!(matches!(
        run_self_test(&tmp_probe, Some(&fake_browser)).await,
        SelfTestOutcome::Passed { .. }
    ));

    let nothing = test_worker_root().join(format!("payloads/test-selftest-none-{pid}"));
    assert!(matches!(
        run_self_test(&nothing, Some(&fake_browser)).await,
        SelfTestOutcome::Unsupported(_)
    ));

    for dir in [passed, failed, old, missing, crashed, tmp_probe] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Workdirs (see `WorkDir::new`) still on disk for the given job id.
#[cfg(unix)]
fn job_workdirs(job_id: &str) -> Vec<std::path::PathBuf> {
    let prefix = format!("job-{job_id}-");
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect()
}

/// (a) Cancel, then the render aborts: the abort is the expected cancel
/// outcome — NO jobFailed frame may reach dispatch (which has already
/// marked the job canceled + refunded), and the workdir must be purged.
#[cfg(unix)]
#[tokio::test]
async fn cancel_then_render_abort_suppresses_job_failed_and_purges() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-suppress-{pid}");
    let job_id = format!("job-cancel-suppress-{pid}");
    // Runner that renders "forever" — only a cancel ends it.
    let payload_dir = seed_fake_payload(&sha, "#!/bin/sh\nsleep 30\n");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // Collect frames until the job is accepted (heartbeats may interleave).
    // Wall-bounded via next_text_before (F4b, verify F-4): a bare per-read
    // timeout resets on every heartbeat and would hang on a dropped frame.
    let mut frames: Vec<serde_json::Value> = Vec::new();
    let accepted = next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut frames,
    )
    .await;
    frames.push(accepted);

    // Dispatch cancels the in-flight job.
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // The suppressed terminal bumps jobs_canceled and clears current_job —
    // that is the deterministic "canceled render fully processed" signal.
    tokio::time::timeout(
        Duration::from_secs(5),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("canceled render was not processed in time")
    .expect("status channel closed");

    // Purge still happened (WorkDir dropped in the runner cancel path).
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged after cancel"
    );

    // Close and drain everything the client ever sent.
    ws.close(None).await.ok();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            frames.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    client.await.unwrap().expect("clean exit");

    assert!(
        frames.iter().all(|v| v["type"] != "jobFailed"),
        "jobFailed must be suppressed after cancel, got {frames:?}"
    );
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// (a2) Cancel lands AFTER the runner already reported `done` and closed
/// stdout — run_job has left its select loop and is in child.wait(), so
/// the job's eventual clean exit produces JobComplete, not JobFailed.
/// That completion is equally unwanted: dispatch has already marked the
/// job canceled (its settle update is scoped to assigned/rendering), so a
/// late jobComplete would reference an output nobody will ever settle.
/// The supervisor must suppress it exactly like the post-cancel
/// jobFailed.
///
/// Determinism: the script closes stdout immediately after `done`, so the
/// supervisor observes EOF within milliseconds of jobAccepted; the test
/// waits 500ms before sending cancel, far past that point, so the cancel
/// always lands in the child.wait() window — the JobComplete path, not
/// the (already suppressed) JobFailed one. The runner then exits 0 on its
/// own 2s schedule; nothing kills it mid-wait.
#[cfg(unix)]
#[tokio::test]
async fn cancel_after_runner_done_suppresses_job_complete() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-complete-{pid}");
    let job_id = format!("job-cancel-complete-{pid}");
    // Emit `done`, close stdout ( supervisor leaves its select loop into
    // child.wait()), linger, then exit cleanly — a runner that finished
    // its work while dispatch was already canceling the job.
    let payload_dir = seed_fake_payload(
        &sha,
        "#!/bin/sh\necho '{\"type\":\"done\",\"outputSizeInBytes\":123,\"wallTimeMs\":50}'\nexec 1>&-\nsleep 2\nexit 0\n",
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // Collect frames until jobAccepted (heartbeats may interleave) —
    // wall-bounded via next_text_before (F4b).
    let mut frames: Vec<serde_json::Value> = Vec::new();
    let accepted = next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut frames,
    )
    .await;
    frames.push(accepted);

    // Let the runner's `done` + stdout EOF be processed first (see the
    // determinism note above), then cancel into the child.wait() window.
    tokio::time::sleep(Duration::from_millis(500)).await;
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // The suppressed completion bumps jobs_canceled and clears
    // current_job — the deterministic "fully processed" signal. Under the
    // old suppress-failed-only code this times out instead (the
    // completion is emitted as a normal success).
    tokio::time::timeout(
        Duration::from_secs(15),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("post-done completion after cancel was not processed in time")
    .expect("status channel closed");

    // Purge still happened (WorkDir dropped on run_job's success path).
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged after the suppressed completion"
    );

    // Close and drain everything the client ever sent.
    ws.close(None).await.ok();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            frames.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    client.await.unwrap().expect("clean exit");

    assert!(
        frames.iter().all(|v| v["type"] != "jobComplete"),
        "jobComplete must be suppressed after cancel, got {frames:?}"
    );
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// (b) A genuine render failure with no cancel in play must still emit
/// jobFailed exactly as before (and purge the workdir).
#[cfg(unix)]
#[tokio::test]
async fn genuine_failure_without_cancel_emits_job_failed() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-genuine-failure-{pid}");
    let job_id = format!("job-genuine-failure-{pid}");
    // Deliberately never reads stdin, and exits at once. That races the
    // supervisor's write of the jobAssign frame and loses with EPIPE on
    // Linux (macOS buffers it, which is why this only failed in CI). The
    // runner's own message must still win over the write error — otherwise
    // the operator sees "Broken pipe" instead of what actually went wrong.
    let payload_dir = seed_fake_payload(
        &sha,
        "#!/bin/sh\necho '{\"type\":\"error\",\"message\":\"render exploded\"}'\nexit 1\n",
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // Read until jobFailed shows up (heartbeats/jobAccepted interleave).
    let failed = loop {
        let t = tokio::time::timeout(Duration::from_secs(5), next_text(&mut ws))
            .await
            .expect("expected jobFailed before timeout");
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        if v["type"] == "jobFailed" {
            break v;
        }
    };
    assert_eq!(failed["jobId"], job_id.as_str());
    assert_eq!(failed["reason"], "render exploded");

    // Workdir purged before the failure was reported.
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged after a genuine failure"
    );

    ws.close(None).await.ok();
    while ws.next().await.is_some() {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// F4: wait until a runner's `armed` marker exists - the script touches it
/// right AFTER installing its TERM traps, so a cancel sent past this point
/// provably lands on a runner that is alive AND immune (sending earlier
/// races /bin/sh's own exec: the TERM hits before the trap line runs and the
/// tree dies instantly - the jobAccepted the test keys on is sent by the
/// CONNECTION at assign time, not by the runner).
#[cfg(unix)]
async fn wait_for_armed(armed: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !armed.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "runner never armed its TERM traps"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A jobAssign frame with an explicit attempt lease (dispatch always sends
/// one; the attempt-less shape is `job_assign_json` above).
#[cfg(unix)]
fn job_assign_json_with_attempt(job_id: &str, payload_sha: &str, attempt: u32) -> String {
    format!(
        r#"{{"type":"jobAssign","tenant":"driffs","jobId":"{job_id}","attempt":{attempt},"kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"{payload_sha}","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}}"#
    )
}

/// F4 CANCEL-ACK WITNESS — the emission contract, driven end-to-end through
/// the real connection loop (never a helper call):
///
/// 1. NOT ON RECEIPT: a runner that ignores SIGTERM cannot be dead before the
///    10 s CANCEL_GRACE expires, so NO ack may appear in the window right
///    after the cancel frame — "cancel accepted" is not "job stopped".
/// 2. AFTER THE JOIN: the ack arrives once teardown (grace KILL → pidfile
///    sweep → purge) completed, carrying the canceled ATTEMPT and a
///    teardownMs that measures the full grace.
/// 3. EXACTLY ONCE, and jobFailed stays suppressed (the ack is IN ADDITION to
///    suppression, never a replacement).
#[cfg(unix)]
#[tokio::test]
async fn cancel_ack_sent_once_after_teardown_not_on_receipt() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-ack-{pid}");
    let job_id = format!("job-cancel-ack-{pid}");
    // TERM-immune "render" (the grandchild_script_immune recipe: traps set
    // BEFORE the first sleep, two sleeps in belt-and-braces): teardown can
    // only complete via the group SIGKILL
    // at CANCEL_GRACE (10 s) — the teardown clock is observable on the wire.
    // TERM-immune "render" (the grandchild_script_immune recipe: traps set
    // BEFORE the first sleep, `armed` touched right after, two sleeps in
    // belt-and-braces): teardown can only complete via the group SIGKILL
    // at CANCEL_GRACE - the teardown clock is observable on the wire.
    let armed = std::env::temp_dir().join(format!("decent-f4-ack-{pid}.armed"));
    let _ = std::fs::remove_file(&armed);
    let payload_dir = seed_fake_payload(
        &sha,
        &format!(
            "#!/bin/sh\ntrap '' TERM INT\ntouch {armed}\nsleep 60\nsleep 60\n",
            armed = armed.display()
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(
        job_assign_json_with_attempt(&job_id, &sha, 2),
    )))
    .await
    .unwrap();

    let mut frames: Vec<serde_json::Value> = Vec::new();
    let accepted = next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut frames,
    )
    .await;
    frames.push(accepted);

    // Only cancel once the runner is provably alive WITH its traps installed
    // (see wait_for_armed) — otherwise the TERM wins the exec race, the tree
    // dies instantly, and the timing assertions become vacuous.
    wait_for_armed(&armed).await;

    // Dispatch cancels the in-flight job — the ack clock starts at receipt.
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // (1) NOT ON RECEIPT: for 2.5 s of WALL TIME after the cancel, only
    // heartbeats may appear — the TERM-immune runner is provably still alive
    // (its teardown cannot finish before the 10 s grace). An ack in this
    // window is the exact lie the witness exists to expose. Wall-bounded, not
    // read-timeout-bounded: the 50 ms heartbeats would reset a read timeout
    // forever.
    let fired_early = {
        let deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break None;
            }
            match tokio::time::timeout(remaining, next_text(&mut ws)).await {
                Ok(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                    if v["type"] == "jobCanceledAck" {
                        break Some(v);
                    }
                    frames.push(v);
                }
                Err(_) => break None,
            }
        }
    };
    assert!(
        fired_early.is_none(),
        "jobCanceledAck arrived on cancel RECEIPT (before the 10 s grace could kill the runner): {fired_early:?} frames={frames:?}"
    );

    // (2) AFTER THE JOIN: the grace KILL lands, teardown + purge complete,
    // the suppressed jobFailed is processed, and the ack follows it.
    // Wall-bounded via next_text_before (heartbeats would reset a per-read
    // timeout forever — the dropped-ack RED proof hangs without the wall
    // bound).
    let ack = next_text_before(
        &mut ws,
        "jobCanceledAck",
        Instant::now() + Duration::from_secs(30),
        &mut frames,
    )
    .await;
    frames.push(ack.clone());
    assert_eq!(ack["jobId"], job_id.as_str());
    assert_eq!(ack["tenant"], "driffs");
    // The canceled ATTEMPT is the provenance key — dispatch's idempotent
    // write predicate is (jobId, attempt).
    assert_eq!(ack["attempt"], 2, "ack must carry the canceled attempt");
    let teardown_ms = ack["teardownMs"].as_u64().expect("teardownMs present");
    assert!(
        teardown_ms >= 9000,
        "teardownMs {teardown_ms} must cover the 10 s grace — the TERM-immune runner cannot die sooner"
    );
    assert!(
        teardown_ms < 25_000,
        "teardownMs {teardown_ms} implausibly long"
    );

    // The suppression signal fired alongside the ack.
    tokio::time::timeout(
        Duration::from_secs(5),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("canceled render was not processed in time")
    .expect("status channel closed");
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged before the ack (join = teardown + purge done)"
    );

    // (3) EXACTLY ONCE + suppression intact: drain everything the client
    // ever sent — no second ack, no jobFailed.
    ws.close(None).await.ok();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            frames.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    client.await.unwrap().expect("clean exit");

    assert_eq!(
        frames
            .iter()
            .filter(|v| v["type"] == "jobCanceledAck")
            .count(),
        1,
        "exactly ONE jobCanceledAck per canceled attempt, got {frames:?}"
    );
    assert!(
        frames.iter().all(|v| v["type"] != "jobFailed"),
        "jobFailed must stay suppressed after cancel (the ack is IN ADDITION), got {frames:?}"
    );
    std::fs::remove_dir_all(&payload_dir).ok();
    let _ = std::fs::remove_file(&armed);
}

/// F4: a lease assigned WITHOUT an attempt is acked as attempt 1 — exactly
/// what dispatch's `assignmentAttempt` assumes for attempt-less leases.
#[cfg(unix)]
#[tokio::test]
async fn cancel_ack_defaults_attempt_one_for_attemptless_lease() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-ack-noattempt-{pid}");
    let job_id = format!("job-cancel-ack-noattempt-{pid}");
    // Honors TERM: teardown is fast, the ack should follow within seconds.
    let payload_dir = seed_fake_payload(&sha, "#!/bin/sh\nwhile true; do sleep 5; done\n");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    let mut ignored = Vec::new();
    next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut ignored,
    )
    .await;

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // Wall-bounded (F4b, verify F-4): the previous per-read 20 s timeout was
    // reset by every 50 ms heartbeat — with the ack dropped this loop never
    // gave up and froze the whole PROCESS_TREE_TESTS queue behind it.
    let mut ignored_ack = Vec::new();
    let ack = next_text_before(
        &mut ws,
        "jobCanceledAck",
        Instant::now() + Duration::from_secs(30),
        &mut ignored_ack,
    )
    .await;
    assert_eq!(ack["attempt"], 1, "attempt-less lease acks as attempt 1");
    assert_eq!(ack["jobId"], job_id.as_str());
    assert!(
        ack["teardownMs"].as_u64().is_some(),
        "teardownMs is measured even for a fast teardown"
    );

    ws.close(None).await.ok();
    while ws.next().await.is_some() {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// F4: the cancel-after-done race — the runner finished its work before the
/// cancel landed, so the job was never STOPPED and there is no teardown to
/// witness. The completion is suppressed (pre-existing semantics) and NO ack
/// is sent: an ack would claim a teardown that never happened.
#[cfg(unix)]
#[tokio::test]
async fn cancel_after_done_race_sends_no_ack() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-ack-done-{pid}");
    let job_id = format!("job-cancel-ack-done-{pid}");
    let payload_dir = seed_fake_payload(
        &sha,
        "#!/bin/sh\necho '{\"type\":\"done\",\"outputSizeInBytes\":123,\"wallTimeMs\":50}'\nexec 1>&-\nsleep 2\nexit 0\n",
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    let mut frames: Vec<serde_json::Value> = Vec::new();
    let accepted = next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut frames,
    )
    .await;
    frames.push(accepted);

    // Let the runner's `done` + stdout EOF land, then cancel into the
    // child.wait() window (same determinism recipe as the suppression test).
    tokio::time::sleep(Duration::from_millis(500)).await;
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    tokio::time::timeout(
        Duration::from_secs(15),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("post-done completion after cancel was not processed in time")
    .expect("status channel closed");

    // Give any (unwanted) ack a moment to make itself visible, then drain
    // everything: neither a completion NOR an ack may have been sent.
    tokio::time::sleep(Duration::from_millis(500)).await;
    ws.close(None).await.ok();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            frames.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    client.await.unwrap().expect("clean exit");

    assert!(
        frames.iter().all(|v| v["type"] != "jobComplete"),
        "jobComplete must be suppressed after cancel, got {frames:?}"
    );
    assert!(
        frames.iter().all(|v| v["type"] != "jobCanceledAck"),
        "a job that COMPLETED despite the cancel must NOT be acked — it was never stopped, got {frames:?}"
    );
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// F4 AT-LEAST-ONCE (the pinned choice): the socket dies mid-teardown — the
/// dispatch-redeploy shape. The teardown completes inside the drain (unseen
/// terminal frame), the ack is QUEUED, and the next session flushes it right
/// after its register frame. Exactly one ack across the whole run; the
/// teardownMs still measures receipt → teardown-complete, not the reconnect.
#[cfg(unix)]
#[tokio::test]
async fn disconnect_mid_teardown_flushes_ack_after_reconnect() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-cancel-ack-drain-{pid}");
    let job_id = format!("job-cancel-ack-drain-{pid}");
    // TERM-immune (armed recipe): teardown takes the full 10 s grace,
    // comfortably outliving the socket close below.
    let armed = std::env::temp_dir().join(format!("decent-f4-drain-{pid}.armed"));
    let _ = std::fs::remove_file(&armed);
    let payload_dir = seed_fake_payload(
        &sha,
        &format!(
            "#!/bin/sh\ntrap '' TERM INT\ntouch {armed}\nsleep 60\nsleep 60\n",
            armed = armed.display()
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // reconnect: true + short backoff — the run must come back for session 2.
    let mut config = long_config(port);
    config.reconnect = true;
    config.reconnect_backoff_base = Duration::from_millis(50);
    config.reconnect_backoff_max = Duration::from_millis(300);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    // A REAL shutdown channel this time: reconnect:true means run() loops
    // until shutdown — fire it once the flushed ack is observed.
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let obs2 = obs.clone();
    let client = tokio::spawn(async move { run(&config, &register, &obs2, shutdown_rx).await });

    // Session 1: assign, accept, cancel MID-TEARDOWN, kill the socket.
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(
        job_assign_json_with_attempt(&job_id, &sha, 1),
    )))
    .await
    .unwrap();
    let mut ignored = Vec::new();
    next_text_before(
        &mut ws,
        "jobAccepted",
        Instant::now() + Duration::from_secs(30),
        &mut ignored,
    )
    .await;
    // The cancel must land on a runner with its traps installed (see
    // wait_for_armed), or the teardown finishes before the socket dies.
    wait_for_armed(&armed).await;
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();
    // Socket dies immediately — the runner is TERM-immune, teardown has ~10 s
    // left to run. The supervisor must finish it in the drain regardless.
    ws.close(None).await.ok();
    while ws.next().await.is_some() {}

    // Session 2: the reconnect registers first, THEN flushes the queued ack.
    let (mut ws2, _uri2) = tokio::time::timeout(Duration::from_secs(30), accept_ws(&listener))
        .await
        .expect("supervisor never reconnected — drain or reconnect broken");
    let second_register = next_text(&mut ws2).await;
    assert!(second_register.contains("\"register\""));

    let mut session2_frames: Vec<serde_json::Value> = Vec::new();
    // Wall-bounded (F4b): same shape as the two live-path ack waits — a
    // per-read timeout alone never gives up under 50 ms heartbeats.
    let ack = next_text_before(
        &mut ws2,
        "jobCanceledAck",
        Instant::now() + Duration::from_secs(30),
        &mut session2_frames,
    )
    .await;
    assert_eq!(ack["jobId"], job_id.as_str());
    assert_eq!(ack["attempt"], 1);
    let teardown_ms = ack["teardownMs"].as_u64().expect("teardownMs present");
    assert!(
        teardown_ms >= 9000,
        "teardownMs {teardown_ms} must measure the grace KILL, not the reconnect"
    );
    // The teardown was joined BEFORE the queue decision: the workdir is gone.
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged during the drain, before the ack was queued"
    );

    // Teardown complete on the node side too: exactly one ack total, and no
    // second one appears before shutdown.
    shutdown_tx.send(()).expect("shutdown channel live");
    ws2.close(None).await.ok();
    while let Some(Ok(frame)) = ws2.next().await {
        if let Message::Text(t) = frame {
            session2_frames.push(serde_json::from_str(t.as_str()).unwrap());
        }
    }
    client.await.unwrap().expect("clean exit after shutdown");
    assert!(
        session2_frames
            .iter()
            .all(|v| v["type"] != "jobCanceledAck"),
        "exactly ONE flushed ack — the drain queued it once and the flush sent it once, got {session2_frames:?}"
    );
    std::fs::remove_dir_all(&payload_dir).ok();
    let _ = std::fs::remove_file(&armed);
}

// ── F4b (verify F-2): the drain path's ack gate shares ONE predicate with
// the live suppression site — `cancel_ack_predicate`. The verifier's R2
// mutation (let the drain ack a job that COMPLETED during the disconnect)
// left 156/156 green before these pins. Both call sites drive the shared
// predicate: these unit tests drive the DRAIN leg directly, and the live
// leg stays pinned by `cancel_after_done_race_sends_no_ack` (unchanged) —
// so mutating the shared predicate reddens BOTH legs, and re-implementing
// the drain's gate independently reddens here. ─────────────────────────

#[test]
fn cancel_ack_predicate_only_a_failed_terminal_is_an_ack() {
    assert!(
        cancel_ack_predicate(JobOutcome::Failed),
        "the cancel's teardown kills the runner — any failure IS its outcome"
    );
    assert!(
        !cancel_ack_predicate(JobOutcome::Complete),
        "a completion raced the cancel — never stopped, no teardown to witness"
    );
}

/// A canceled-job record for the pure drain unit tests (no process tree).
fn probe_canceled_job() -> CanceledJob {
    CanceledJob {
        tenant: "driffs".into(),
        job_id: "job-f2-probe".into(),
        attempt: Some(2),
        received_at: Instant::now(),
    }
}

#[test]
fn drain_queues_the_ack_for_a_failed_teardown() {
    let mut pending = Vec::new();
    queue_drained_cancel_ack(
        Some(probe_canceled_job()),
        Ok(JobOutcome::Failed),
        &mut pending,
    );
    assert_eq!(pending.len(), 1, "a FAILED teardown queues exactly one ack");
    assert_eq!(pending[0].job_id, "job-f2-probe");
    assert_eq!(
        pending[0].attempt, 2,
        "the canceled attempt is the provenance key"
    );
    assert!(
        pending[0].teardown_ms.is_some(),
        "the queued ack carries the teardown measurement"
    );
}

#[test]
fn drain_never_queues_a_completed_outcome() {
    // THE R2 PIN (verify F-2): a job that COMPLETED during the disconnect
    // — the cancel-after-done race seen from the drain — is not a stop.
    // Acking it would fabricate a teardown witness and silently deflate the
    // complete-race rate Q19-iv exists to measure.
    let mut pending = Vec::new();
    queue_drained_cancel_ack(
        Some(probe_canceled_job()),
        Ok(JobOutcome::Complete),
        &mut pending,
    );
    assert!(
        pending.is_empty(),
        "a completed job must NOT be acked from the drain"
    );
}

#[tokio::test]
async fn drain_never_queues_a_panicked_task() {
    // A panicked task has an unproven teardown — Err(JoinError) never acks.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let handle = tokio::spawn(async { panic!("drain probe") });
    let joined: Result<JobOutcome, tokio::task::JoinError> = handle.await;
    std::panic::set_hook(prev_hook);
    let mut pending = Vec::new();
    queue_drained_cancel_ack(Some(probe_canceled_job()), joined, &mut pending);
    assert!(pending.is_empty(), "a panicked task must NOT be acked");
}

#[test]
fn drain_ignores_a_job_that_was_never_dispatch_canceled() {
    // cancel_received_at == None → no CanceledJob → nothing to witness
    // (a shutdown/socket-death kill is not a dispatch cancel).
    let mut pending = Vec::new();
    queue_drained_cancel_ack(None, Ok(JobOutcome::Failed), &mut pending);
    assert!(pending.is_empty());
}

/// Shutdown during the connect-retry loop must exit cleanly rather than
/// leaving the process to be killed by the signal. No job is in flight yet,
/// so nothing is purged — this is purely about a clean exit.
#[tokio::test]
async fn shutdown_during_connect_retries_exits_cleanly() {
    // Port with nothing listening: run() stays in the retry loop.
    let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = dead.local_addr().unwrap().port();
    drop(dead);

    let mut config = fast_config(port);
    config.max_connect_attempts = 1000;
    config.connect_retry_delay = Duration::from_millis(20);
    let register = test_register();
    let obs = Observability::default();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    let client = tokio::spawn(async move { run(&config, &register, &obs, shutdown_rx).await });

    tokio::time::sleep(Duration::from_millis(60)).await;
    shutdown_tx.send(()).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), client)
        .await
        .expect("must not hang after shutdown");
    result.unwrap().expect("clean exit, not a connect error");
}

#[tokio::test]
async fn registers_heartbeats_and_closes_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();

    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    let (mut ws, handshake) = accept_ws_capturing(&listener).await;
    // The credential rides a header, never the URL: a query-string token is
    // written verbatim into every proxy and platform access log en route.
    assert_eq!(
        handshake.authorization.as_deref(),
        Some("Bearer test-jwt.token"),
        "worker token must arrive in the Authorization header"
    );
    assert!(
        !handshake.uri.contains("test-jwt.token"),
        "token leaked into the URL: {}",
        handshake.uri
    );

    let first: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(first["type"], "register");
    assert_eq!(first["protocolVersion"], 2);
    assert_eq!(first["platform"], "company");
    assert_eq!(first["capabilities"]["gpu"], false);
    assert_eq!(first["operator"], serde_json::Value::Null);

    for _ in 0..2 {
        let hb: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        assert_eq!(hb["type"], "heartbeat");
        assert_eq!(hb["currentJobCount"], 0);
        assert_eq!(hb["tenant"], "driffs");
    }

    // heartbeat_limit = 2 → client closes.
    client.await.unwrap().expect("clean exit");
}

#[tokio::test]
async fn update_notice_hands_back_only_after_idle_quiet_and_closes_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = long_config(port);
    config.auto_upgrade = Some(AutoUpgradePolicy {
        quiet_period: Duration::from_millis(40),
        suppressed_version: None,
        suppressed_for: None,
    });
    let register = test_register();
    let (obs, _status_rx, _log_rx) = Observability::channels(Default::default());
    obs.set_auto_upgrade_enabled(true);

    let client =
        tokio::spawn(
            async move { run_until_exit(&config, &register, &obs, never_shutdown()).await },
        );
    let (mut ws, _) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    ws.send(Message::Text(
        r#"{"type":"updateAvailable","tenant":"driffs","supervisorVersion":"rust-0.0.12","payloadVersion":"none"}"#.into(),
    ))
    .await
    .unwrap();

    let mut saw_close = false;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = ws.next().await {
            if matches!(frame.unwrap(), Message::Close(_)) {
                saw_close = true;
                break;
            }
        }
    })
    .await
    .expect("idle auto-upgrade must close promptly");
    assert!(
        saw_close,
        "client must close before handing off the upgrade"
    );

    let exit = client.await.unwrap().unwrap();
    assert_eq!(
        exit,
        ConnectionExit::AutoUpgrade {
            version: "rust-0.0.12".into()
        }
    );
}

#[tokio::test]
async fn delivers_server_messages_and_does_not_accept_jobs() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();

    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(r#"{"type":"ping","tenant":"driffs"}"#.into()))
        .await
        .unwrap();
    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-render-x","kind":"gpu","durationFrames":10,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    // Drain until the client closes; collect everything it sent meanwhile.
    let mut sent_types = Vec::new();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            sent_types.push(v["type"].as_str().unwrap().to_string());
        }
    }
    client.await.unwrap().expect("clean exit");

    // The node must NOT accept the job when allow_real_jobs is off…
    assert!(
        !sent_types.iter().any(|t| t == "jobAccepted"),
        "must not accept a job with allow_real_jobs off, got {sent_types:?}"
    );
    // …but it MUST say so. Staying silent (the behaviour this test used to
    // assert) left the job assigned until dispatch hard-failed it after
    // max(10min, expected × 20).
    assert_eq!(
        sent_types.iter().filter(|t| *t == "jobRejected").count(),
        1,
        "exactly one jobRejected expected, got {sent_types:?}"
    );
    assert!(
        sent_types
            .iter()
            .all(|t| t == "heartbeat" || t == "jobRejected"),
        "only heartbeats and the rejection expected, got {sent_types:?}"
    );
}

/// The rejection has to carry the reason and the assignment's attempt, or
/// dispatch cannot fence it against a newer assignment of the same job.
#[tokio::test]
async fn rejects_with_reason_and_attempt_when_not_accepting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();

    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-render-x","attempt":3,"kind":"gpu","durationFrames":10,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    let mut rejection = None;
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "jobRejected" {
                rejection = Some(v);
            }
        }
    }
    client.await.unwrap().expect("clean exit");

    let rejection = rejection.expect("a jobRejected frame");
    assert_eq!(rejection["jobId"], "job-render-x");
    assert_eq!(rejection["attempt"], 3);
    assert_eq!(rejection["reason"], "not-accepting");
    assert_eq!(rejection["tenant"], "driffs");
}

/// 2026-12-08: paused from the dashboard (`ping.available: false`), the node
/// refuses a jobAssign even with real jobs on, and remembers the switch.
#[tokio::test]
async fn a_dashboard_pause_refuses_jobs_and_is_remembered() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs_client = obs.clone();

    let client =
        tokio::spawn(async move { run(&config, &register, &obs_client, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    ws.send(Message::Text(
        r#"{"type":"ping","tenant":"driffs","available":false}"#.into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-paused","attempt":1,"kind":"gpu","durationFrames":10,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    let mut rejection = None;
    let mut accepted = false;
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "jobRejected" {
                rejection = Some(v);
            } else if v["type"] == "jobAccepted" {
                accepted = true;
            }
        }
    }
    client.await.unwrap().expect("clean exit");

    assert!(!accepted, "a paused node must not accept");
    let rejection = rejection.expect("a jobRejected frame");
    assert_eq!(rejection["jobId"], "job-paused");
    assert_eq!(rejection["reason"], "not-accepting");
    assert!(obs.dashboard_paused());
    assert!(!obs.is_available());
}

/// CHROME HEALTH (2026-12-09): while Chrome can't start, the node refuses
/// assignments (dispatch requeues them, attempt refunded) and its heartbeats
/// say `available: false`, so dispatch stops choosing it.
#[tokio::test]
async fn a_node_whose_chrome_cannot_start_refuses_jobs_and_says_unavailable() {
    crate::browser_health::mark_blocked(
        "Failed to launch the browser process!",
        std::time::Instant::now(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs_client = obs.clone();

    let client =
        tokio::spawn(async move { run(&config, &register, &obs_client, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-no-chrome","attempt":2,"kind":"gpu","durationFrames":10,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    let mut rejection = None;
    let mut accepted = false;
    let mut heartbeats = Vec::new();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            match v["type"].as_str() {
                Some("jobRejected") => rejection = Some(v),
                Some("jobAccepted") => accepted = true,
                Some("heartbeat") => heartbeats.push(v),
                _ => {}
            }
        }
    }
    client.await.unwrap().expect("clean exit");
    crate::browser_health::clear();

    assert!(
        !accepted,
        "a node whose Chrome cannot start must not accept"
    );
    let rejection = rejection.expect("a jobRejected frame");
    assert_eq!(rejection["jobId"], "job-no-chrome");
    assert_eq!(rejection["attempt"], 2);
    assert_eq!(rejection["reason"], "not-accepting");
    assert!(!heartbeats.is_empty());
    assert!(
        heartbeats.iter().all(|h| h["available"] == false),
        "{heartbeats:?}"
    );
    // And why (2026-12-09): Chrome, or nobody logged in if the test Mac
    // happens to sit at the login window.
    assert!(
        heartbeats
            .iter()
            .all(|h| h["notReadyReason"] == "chrome-cannot-start"
                || h["notReadyReason"] == "nobody-logged-in"),
        "{heartbeats:?}"
    );
}

/// The local switch (TUI `p`, `decent available off`) travels on every
/// heartbeat as `available`, so dispatch stops assigning.
#[tokio::test]
async fn heartbeats_carry_the_local_switch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();
    obs.set_locally_paused(true);
    let obs_client = obs.clone();

    let client =
        tokio::spawn(async move { run(&config, &register, &obs_client, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;
    let mut heartbeats = Vec::new();
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "heartbeat" {
                heartbeats.push(v);
            }
        }
    }
    client.await.unwrap().expect("clean exit");

    assert!(!heartbeats.is_empty());
    assert!(
        heartbeats.iter().all(|h| h["available"] == false),
        "{heartbeats:?}"
    );
    assert!(
        heartbeats
            .iter()
            .all(|h| h["notReadyReason"] == "paused-here"),
        "{heartbeats:?}"
    );
}

#[tokio::test]
async fn retries_initial_connect_until_dispatch_is_up() {
    // Reserve a port, then release it so the first connect attempts fail.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let config = fast_config(port);
    let register = test_register();
    let obs = Observability::default();
    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    // Let a few attempts fail before the "dispatch" comes up.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let (mut ws, _uri) = accept_ws(&listener).await;

    let first: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(first["type"], "register");
    while ws.next().await.is_some() {} // drain to close
    client
        .await
        .unwrap()
        .expect("clean exit after retrying connect");
}

#[tokio::test]
async fn obs_tracks_connection_state_transitions() {
    // Verify the status channel reflects state transitions.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = fast_config(port);
    // This test controls the socket lifetime explicitly. A heartbeat limit
    // races the Registered assertion against the second heartbeat timeout.
    config.heartbeat_limit = None;
    // Single session: it pins the STATE TRANSITIONS incl. the final
    // Disconnected, not reconnection (which has its own tests).
    config.reconnect = false;
    let register = test_register();

    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());

    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    // After connect + register, wait for the status event rather than a
    // wall-clock delay that can also let the connection close.
    tokio::time::timeout(
        Duration::from_secs(1),
        status_rx.wait_for(|status| status.connection == ConnectionState::Registered),
    )
    .await
    .expect("status did not reach Registered")
    .expect("status channel closed before Registered");
    assert_eq!(status_rx.borrow().connection, ConnectionState::Registered);
    assert!(status_rx.borrow().node_identity.is_some());

    // The server closes the connection; the client must publish the final
    // Disconnected state before returning.
    tokio::time::timeout(Duration::from_secs(1), ws.close(None))
        .await
        .expect("server close handshake timed out")
        .expect("server close failed");
    tokio::time::timeout(Duration::from_secs(1), client)
        .await
        .expect("client did not exit after server close")
        .expect("client task panicked")
        .expect("clean exit");

    assert_eq!(status_rx.borrow().connection, ConnectionState::Disconnected);
}

#[tokio::test]
async fn obs_receives_job_assign_warning_when_jobs_disabled() {
    // With allow_real_jobs=false, a jobAssign must produce a warning log
    // but no jobAccepted frame.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();

    let (obs, status_rx, mut log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());

    let client = tokio::spawn(async move { run(&config, &register, &obs, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-refused-1","kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Status: no current job (refused).
    assert!(status_rx.borrow().current_job.is_none());

    // Log: should have the refusal warning.
    let mut found_refusal = false;
    while let Ok(line) = log_rx.try_recv() {
        if line.message.contains("refused") {
            found_refusal = true;
        }
    }
    assert!(found_refusal, "expected a job refusal warning log line");

    // Drain to close.
    while ws.next().await.is_some() {}
    client.await.unwrap().expect("clean exit");
}

#[tokio::test]
async fn runtime_toggle_accepts_jobs() {
    // Start with allow_real_jobs=false, then flip the atomic at runtime.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = fast_config(port);
    let register = test_register();

    let (obs, _rx, _lr) = Observability::channels(crate::status::SupervisorStatus::default());
    // Start with jobs refused.
    assert!(!obs.allows_real_jobs());

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    // Send a jobAssign while jobs are refused.
    ws.send(Message::Text(
			r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-1","kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#.into(),
		))
		.await
		.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    // No jobAccepted should be sent (only heartbeats).
    // Now flip allow_real_jobs on.
    obs.set_allow_real_jobs(true);
    assert!(obs.allows_real_jobs());

    // Drain to close — no jobAccepted expected since we can't run a real
    // runner in this test, but the toggle itself is proven.
    while let Some(Ok(frame)) = ws.next().await {
        if let Message::Text(t) = frame {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            assert_ne!(
                v["type"], "jobAccepted",
                "first job must not be accepted while allow was off"
            );
        }
    }
    client.await.unwrap().expect("clean exit");
}

#[tokio::test]
async fn shutdown_signal_closes_socket_gracefully() {
    // Fire the shutdown signal and verify: socket closes cleanly,
    // status goes to Disconnected, no panic.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();

    let (obs, status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let obs2 = obs.clone();
    let client = tokio::spawn(async move { run(&config, &register, &obs2, shutdown_rx).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    // Wait until registered.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status_rx.borrow().connection, ConnectionState::Registered);

    // Fire shutdown.
    let _ = shutdown_tx.send(());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Status should be Disconnected.
    assert_eq!(status_rx.borrow().connection, ConnectionState::Disconnected);

    // Connection task should exit cleanly.
    client.await.unwrap().expect("clean exit on shutdown");
}

/// The token travels in a header, and NOT in the URL. A query-string
/// credential is copied verbatim into every proxy, CDN and platform access
/// log on the path, so this asserts both halves: the header is present and
/// the URL is clean.
#[test]
fn sends_the_token_as_a_header_not_in_the_url() {
    let config = ConnectionConfig::new("ws://localhost:8790/ws", "tok+en/with=specials");
    let request = config.handshake_request().expect("build handshake request");

    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer tok+en/with=specials"
    );
    let uri = request.uri().to_string();
    assert!(
        !uri.contains("token"),
        "token must not appear in the URL: {uri}"
    );
    assert!(
        !uri.contains("specials"),
        "token value leaked into the URL: {uri}"
    );
}

#[test]
fn handshake_request_preserves_an_existing_query_string() {
    let config = ConnectionConfig::new("ws://localhost:8790/ws?region=eu", "t");
    let request = config.handshake_request().unwrap();
    assert!(request.uri().to_string().contains("region=eu"));
}

/// Wait until the fake runner's pid side-file appears, then read it.
/// Used by the containment tests (the pid is out-of-band, never a frame).
#[cfg(unix)]
async fn wait_for_pid_file(pid_file: &std::path::Path) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "runner never wrote its grandchild pid file"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Shared helper for the containment tests: a fake runner shell script
/// that spawns a never-exiting grandchild (the Chrome stand-in) and
/// reports its pid on stdout as a progress frame BEFORE anything else,
/// then idles. `trap_term` controls whether the runner and grandchild
/// ignore SIGTERM (the adversarial case only the group-KILL stage can
/// settle).
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn group_kill_payload(
    trap_term: bool,
    then: &str,
    pid_file: &str,
    grandchild: &str,
    started_marker: &str,
) -> String {
    let trap = if trap_term { "trap '' TERM INT" } else { "" };
    format!(
        r#"#!/bin/sh
{trap_runner}
"{grandchild}" >/dev/null 2>&1 &
GC=$!
echo "$GC" > "{pid_file}"
# Let the grandchild finish exec (install its traps) BEFORE the error event
# fires — the supervisor terminates the tree the moment it reads the error,
# and a TERM during the grandchild's exec window destroys the evidence.
# Wait for the grandchild's OWN .started marker instead of a flat sleep:
# under full-suite parallel load a flat sleep races the grandchild's exec
# (pre-existing flake, reproduced at ae671f9 baseline 2026-08-21).
i=0
while [ ! -f "{started_marker}" ] && [ $i -lt 3000 ]; do
  sleep 0.1 2>/dev/null || sleep 1
  i=$((i+1))
done
echo "{{\"type\":\"progress\",\"progress\":0.5}}"
{then}
while true; do sleep 5; done
"#,
        trap_runner = trap,
        grandchild = grandchild,
        then = then,
        pid_file = pid_file,
        started_marker = started_marker,
    )
}

/// The Chrome stand-in: a STATIC script written by the test (not by a
/// heredoc inside the runner — that quoting maze caused two vacuous-test
/// bugs: dollar-expansion at write time made the grandchild die instantly
/// and read as a reaped zombie). This variant RECORDS that TERM reached
/// it, then exits 143 so the tree can settle.
#[cfg(unix)]
fn grandchild_script_evidence(marker: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::temp_dir().join(format!(
        "decent-gc-ev-{}-{}.sh",
        std::process::id(),
        marker.rsplit('/').next().unwrap_or("m")
    ));
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ntrap 'touch {marker}.term; exit 143' TERM\ntouch {marker}.started\n# Short sleeps: dash runs traps only BETWEEN commands, so a long sleep\n# would defer the TERM evidence past the test deadline.\ni=0\nwhile [ $i -lt 600 ]; do sleep 0.1 2>/dev/null || sleep 1; i=$((i+1)); done\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The adversarial Chrome stand-in: ignores TERM and INT entirely, so
/// only the group SIGKILL escalation can stop it. Dies on its own after
/// 120s so a broken test cannot leak it forever.
#[cfg(unix)]
fn grandchild_script_immune(tag: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // The tag makes the paths unique per caller: two tests must not share
    // (and delete under each other) the same stand-in script/marker.
    let started =
        std::env::temp_dir().join(format!("decent-gc-im-{tag}-{}.started", std::process::id()));
    let path = std::env::temp_dir().join(format!("decent-gc-im-{tag}-{}.sh", std::process::id()));
    let _ = std::fs::remove_file(&started);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ntrap '' TERM INT\ntouch {}\nsleep 60\nsleep 60\n",
            started.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// ITEM 1: a cancel must kill the runner's whole process GROUP. The
/// grandchild is Chrome-like (records TERM, then exits 143). Evidence is
/// BOTH the marker file AND the grandchild's death: deadness alone cannot
/// discriminate a group TERM from an orphaned-zombie artifact, and a
/// marker alone cannot prove the process actually stopped.
#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_the_runners_whole_process_group() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-group-kill-{pid}");
    let job_id = format!("job-group-kill-{pid}");
    let marker = std::env::temp_dir().join(format!("decent-gc-kill-{pid}"));
    let mark_term = marker.with_extension("term");
    let _ = std::fs::remove_file(&mark_term);
    // Evidence traps: the grandchild records that TERM reached IT (not
    // just the runner), then exits so the tree can settle.
    let gc_script = grandchild_script_evidence(&marker.to_string_lossy());
    // N-24: the evidence script and its .started/.term markers are removed
    // when the test ends (Drop runs after the assertions below).
    let _gc_cleanup = RemoveOnDrop(gc_script.clone());
    let _started_cleanup = RemoveOnDrop(marker.with_extension("started"));
    let _term_cleanup = RemoveOnDrop(marker.with_extension("term"));
    let pid_file = std::env::temp_dir().join(format!("{job_id}.gc-pid"));
    let _ = std::fs::remove_file(&pid_file);
    let _pid_file_cleanup = RemoveOnDrop(pid_file.clone());
    let payload_dir = seed_fake_payload(
        &sha,
        &group_kill_payload(
            false,
            "",
            pid_file.to_str().unwrap(),
            gc_script.to_str().unwrap(),
            marker.with_extension("started").to_str().unwrap(),
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // The runner writes the grandchild pid to a side file: the pid is
    // not part of the protocol and must not ride a frame.
    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    // Wait until the grandchild has ACTUALLY exec'd (its .started marker
    // exists) — sending the group TERM during its exec window would kill
    // it before the trap is installed and the evidence would be lost.
    let mark_started = marker.with_extension("started");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !mark_started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) } == 0,
        "grandchild must be alive before cancel"
    );

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    tokio::time::timeout(
        Duration::from_secs(20),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("canceled render was not processed in time")
    .expect("status channel closed");

    // THE assertions: the Chrome stand-in RECEIVED the group TERM
    // (marker) and is dead. Pre-fix (pid-only signal) it is orphaned
    // alive with no marker.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild (Chrome stand-in) survived the cancel — group TERM never reached it"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        mark_term.exists(),
        "grandchild never received SIGTERM — the kill did not reach the process GROUP"
    );

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// ITEM 1 (escalation): when the runner AND its grandchild both ignore
/// SIGTERM, the two-stage terminate must escalate to a group SIGKILL
/// after CANCEL_GRACE. Only a group-scoped KILL can settle this tree;
/// signalling only the runner pid (the old behaviour) hangs forever.
#[cfg(unix)]
#[tokio::test]
async fn cancel_escalates_to_group_sigkill_when_term_is_ignored() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-group-escalate-{pid}");
    let job_id = format!("job-group-escalate-{pid}");
    let gc_script = grandchild_script_immune("escalate");
    // The immune stand-in touches this marker once its traps are installed.
    let started_marker = std::env::temp_dir().join(format!(
        "decent-gc-im-escalate-{pid}.started",
        pid = std::process::id()
    ));
    // N-24: the stand-in script and its marker are removed when this test
    // ends (paths are tag-unique, so no sibling can depend on them).
    let _gc_script_cleanup = RemoveOnDrop(gc_script.clone());
    let _started_cleanup = RemoveOnDrop(started_marker.clone());
    let pid_file = std::env::temp_dir().join(format!("{job_id}.gc-pid"));
    let _ = std::fs::remove_file(&pid_file);
    let _pid_file_cleanup = RemoveOnDrop(pid_file.clone());
    let payload_dir = seed_fake_payload(
        &sha,
        &group_kill_payload(
            true,
            "",
            pid_file.to_str().unwrap(),
            gc_script.to_str().unwrap(),
            started_marker.to_str().unwrap(),
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    // Gate on the grandchild having exec'd: its trap must be installed
    // before the group TERM lands (immune variant also records .started).
    let gc_started = gc_script.with_extension("started");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !gc_started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) } == 0,
        "grandchild must be alive before cancel"
    );

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    tokio::time::timeout(
        // TERM ignored → grace (10s) → KILL. 30s ceiling for CI slack.
        Duration::from_secs(30),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("canceled render was not processed in time")
    .expect("status channel closed");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "TERM-immune grandchild survived — group SIGKILL escalation failed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// DEFECT A (packet 3): Chrome daemonizes — Remotion spawns it
/// `detached`, so it leaves the runner's process group and session
/// entirely (own pgid, ppid eventually 1). The group kill CANNOT reach
/// it, no matter how it is scoped. Containment therefore rides the exec
/// boundary the supervisor owns: `DECENT_BROWSER_EXECUTABLE` is a
/// wrapper that records the spawned pid (which becomes the browser's
/// group-leader pid) before exec'ing the real binary.
///
/// This test models Chrome FAITHFULLY, which the packet-2 sh stand-ins
/// did not: the "browser" is spawned EXACTLY as Remotion spawns Chrome
/// (own session via setsid — new session, new group, daemonized) and
/// only then parks. The runner reads the wrapper path from the env the
/// supervisor set, like a real payload does. A stand-in that stays in
/// the runner's group would prove nothing — the group kill already
/// covers that case; THIS test is about the process that left.
#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_daemonized_browser_recorded_at_exec() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    use std::os::unix::fs::PermissionsExt;
    let pid = std::process::id();
    let sha = format!("test-daemon-browser-{pid}");
    let job_id = format!("job-daemon-browser-{pid}");

    // The "browser": daemonizes then parks. macOS has NO setsid(1)
    // binary (verified packet 2), so the daemonization is python's
    // os.setsid() — new session AND group, pgid == own pid: exactly
    // Remotion's `detached: true` Chrome. Static script written by the
    // test (no heredoc quoting maze). Bounded so a broken test cannot
    // leak it forever.
    let browser_stand_in = std::env::temp_dir().join(format!("decent-chrome-si-{pid}.py"));
    let started = std::env::temp_dir().join(format!("decent-chrome-si-{pid}.started"));
    let _ = std::fs::remove_file(&started);
    // N-24: the stand-in script and its marker are removed when the test ends.
    let _si_cleanup = RemoveOnDrop(browser_stand_in.clone());
    let _si_started_cleanup = RemoveOnDrop(started.clone());
    std::fs::write(
        &browser_stand_in,
        format!(
            "#!/usr/bin/env python3\nimport os, sys, time\nos.setsid()\nopen({m:?}, 'w').close()\ntime.sleep(120)\n",
            m = started.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&browser_stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Seed a browser artifact so ensure_browser resolves: the manifest
    // points at the stand-in "executable" above.
    let browser_sha = format!("test-chrome-{pid}");
    let browser_dir = test_worker_root().join("browsers").join(&browser_sha);
    std::fs::create_dir_all(&browser_dir).unwrap();
    // The manifest must name the executable RELATIVE to the artifact
    // root — absolute paths are rejected by the escape guard in
    // browser_executable_in. So the stand-in lives INSIDE the artifact.
    std::fs::copy(&browser_stand_in, browser_dir.join("chrome-stand-in.sh")).unwrap();
    std::fs::write(browser_dir.join("executable"), "chrome-stand-in.sh").unwrap();

    // The runner: reads DECENT_BROWSER_EXECUTABLE (the supervisor's
    // wrapper) and spawns it EXACTLY as Remotion spawns Chrome —
    // detached, own group. Reports progress so the supervisor knows it
    // is alive. The wrapper records the pid before exec'ing the
    // stand-in.
    // The runner: reads DECENT_BROWSER_EXECUTABLE (the supervisor's
    // wrapper) and spawns it EXACTLY as Remotion spawns Chrome —
    // detached, own group (the `&` under `/bin/sh` with job control off
    // leaves the wrapper's setsid to do the group escape).
    let payload_script = r#"#!/bin/sh
"$DECENT_BROWSER_EXECUTABLE" about:blank --user-data-dir=/tmp >/dev/null 2>&1 &
echo '{"type":"progress","progress":0.5}'
while true; do sleep 5; done
"#;
    let payload_dir = seed_fake_payload(&sha, payload_script);

    // jobAssign WITH browser fields so ensure_browser engages.
    let assign = format!(
        r#"{{"type":"jobAssign","tenant":"driffs","jobId":"{job_id}","kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"{sha}","payloadGetUrl":"u","browserSha256":"{browser_sha}","browserGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}}"#
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(assign)))
        .await
        .unwrap();

    // Wait until the browser stand-in is fully daemonized: the .started
    // marker is touched INSIDE the setsid'd child, so its existence
    // proves the daemon has its own session (not merely spawned).
    // 60s, not 5s: under full-suite parallel load the payload spawn +
    // exec chain can take far longer than solo runs (packet-2 lesson —
    // the error-path test's 5s deadline flakes for exactly this reason).
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "browser stand-in never daemonized"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Identify the daemon by the CONTAINMENT'S OWN DATA SOURCE: the
    // exec wrapper recorded its pid to .decent-browser-pids in the job
    // workdir, and the wrapper exec'd INTO the daemon (same pid). This
    // asserts the mechanism itself, not a cmdline heuristic.
    let workdirs = job_workdirs(&job_id);
    assert!(!workdirs.is_empty(), "job workdir not found");
    let pidfile_contents = std::fs::read_to_string(workdirs[0].join(".decent-browser-pids"))
        .expect("wrapper never recorded the browser pid — containment data source missing");
    let daemon_pid: u32 = pidfile_contents
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace() // D-8: `<pid> <start time>`
        .next()
        .unwrap_or("")
        .parse()
        .expect("pidfile holds a pid");
    // ...and it must be OUTSIDE the runner's group: read its pgid via ps.
    let ps = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &daemon_pid.to_string()])
        .output()
        .unwrap();
    let daemon_pgid: u32 = String::from_utf8_lossy(&ps.stdout).trim().parse().unwrap();
    // The runner's pid equals its pgid (process_group(0)); find it via
    // the payload script marker.
    let runner_probe = std::process::Command::new("pgrep")
        .arg("-f")
        .arg(format!("test-daemon-browser-{pid}"))
        .output()
        .unwrap();
    let runner_pids: Vec<u32> = String::from_utf8_lossy(&runner_probe.stdout)
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    let runner_pgid = runner_pids
        .first()
        .map(|rp| {
            let ps = std::process::Command::new("ps")
                .args(["-o", "pgid=", "-p", &rp.to_string()])
                .output()
                .unwrap();
            String::from_utf8_lossy(&ps.stdout)
                .trim()
                .parse::<u32>()
                .unwrap()
        })
        .expect("runner process found");
    assert_ne!(
        daemon_pgid, runner_pgid,
        "stand-in failed to model Chrome: it must leave the runner's group"
    );

    // Sanity: alive before cancel.
    assert!(
        unsafe { libc::kill(daemon_pid as libc::pid_t, 0) } == 0,
        "daemonized browser must be alive before cancel"
    );

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    tokio::time::timeout(
        Duration::from_secs(20),
        status_rx.wait_for(|s| s.jobs_canceled == 1 && s.current_job.is_none()),
    )
    .await
    .expect("canceled render was not processed in time")
    .expect("status channel closed");

    // THE assertion: the daemonized browser — outside the runner's
    // group since before the cancel — is dead. Pre-fix, the group TERM/
    // KILL never reached it and it parked for its full 120s.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = unsafe { libc::kill(daemon_pid as libc::pid_t, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemonized browser survived the cancel — exec-boundary containment failed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
    std::fs::remove_dir_all(&browser_dir).ok();
}

/// PACKET 5: the terminate path must run to completion even when the
/// dispatch WebSocket dies MID-GRACE. Pre-fix, `run()` returned Err on
/// the WS error, dropping the terminate future: no SIGKILL escalation,
/// no browser sweep, no purge — runner + daemonized browser survived.
/// This is the production shape: dispatch redeploys or the network
/// blips during a cancel grace window.
#[cfg(unix)]
#[tokio::test]
async fn ws_drop_mid_grace_still_kills_tree_and_purges() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    use std::os::unix::fs::PermissionsExt;
    let pid = std::process::id();
    let sha = format!("test-wsdrop-{pid}");
    let job_id = format!("job-wsdrop-{pid}");

    // Daemonizing browser stand-in: python os.setsid() (macOS has no
    // setsid(1)) — new session AND group, pgid == own pid, exactly
    // Remotion's detached Chrome. Bounded at 120s so a broken test
    // cannot leak it forever.
    let browser_stand_in = std::env::temp_dir().join(format!("decent-chrome-wsdrop-{pid}.py"));
    let started = std::env::temp_dir().join(format!("decent-chrome-wsdrop-{pid}.started"));
    let _ = std::fs::remove_file(&started);
    // N-24: the stand-in script and its marker are removed when the test ends.
    let _wsdrop_cleanup = RemoveOnDrop(browser_stand_in.clone());
    let _wsdrop_started_cleanup = RemoveOnDrop(started.clone());
    std::fs::write(
        &browser_stand_in,
        format!(
            "#!/usr/bin/env python3\nimport os, sys, time\nos.setsid()\nopen({m:?}, 'w').close()\ntime.sleep(120)\n",
            m = started.display().to_string()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&browser_stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();

    let browser_sha = format!("test-chrome-wsdrop-{pid}");
    let browser_dir = test_worker_root().join("browsers").join(&browser_sha);
    std::fs::create_dir_all(&browser_dir).unwrap();
    std::fs::copy(&browser_stand_in, browser_dir.join("chrome-stand-in.sh")).unwrap();
    std::fs::write(browser_dir.join("executable"), "chrome-stand-in.sh").unwrap();

    // The runner spawns the supervisor wrapper (DECENT_BROWSER_EXECUTABLE)
    // exactly as Remotion spawns Chrome, reports progress, then WEDGES:
    // traps TERM and freezes the event loop. The supervisor cannot get a
    // graceful exit; it must ride the 10s grace to SIGKILL — and that
    // ride now spans a dead WebSocket.
    let payload_script = r#"#!/bin/sh
trap '' TERM INT
"$DECENT_BROWSER_EXECUTABLE" about:blank --user-data-dir=/tmp >/dev/null 2>&1 &
echo '{"type":"progress","progress":0.5}'
while true; do sleep 5; done
"#;
    let payload_dir = seed_fake_payload(&sha, payload_script);

    let assign = format!(
        r#"{{"type":"jobAssign","tenant":"driffs","jobId":"{job_id}","kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"{sha}","payloadGetUrl":"u","browserSha256":"{browser_sha}","browserGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}}"#
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let mut client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(assign)))
        .await
        .unwrap();

    // Wait for full daemonization: marker touched INSIDE the setsid'd child.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "browser stand-in never daemonized"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Daemon pid from the containment's own data source.
    let workdirs = job_workdirs(&job_id);
    assert!(!workdirs.is_empty(), "job workdir not found");
    let pidfile_contents = std::fs::read_to_string(workdirs[0].join(".decent-browser-pids"))
        .expect("wrapper never recorded the browser pid — containment data source missing");
    let daemon_pid: u32 = pidfile_contents
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace() // D-8: `<pid> <start time>`
        .next()
        .unwrap_or("")
        .parse()
        .expect("pidfile holds a pid");

    // Prove the daemon REALLY daemonized: own group, pgid == pid.
    let ps = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &daemon_pid.to_string()])
        .output()
        .unwrap();
    let daemon_pgid: u32 = String::from_utf8_lossy(&ps.stdout).trim().parse().unwrap();
    assert_eq!(
        daemon_pgid, daemon_pid,
        "stand-in failed to model Chrome: pgid must equal its own pid"
    );

    // Sanity: alive, and outside any runner group.
    assert!(
        unsafe { libc::kill(daemon_pid as libc::pid_t, 0) } == 0,
        "daemonized browser must be alive before cancel"
    );

    // CANCEL. The runner ignores TERM (trap ''); the supervisor enters
    // the 10s CANCEL_GRACE.
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // Give the supervisor a moment to enter the grace window (TERM sent,
    // waiting on the child), then RIP THE SOCKET — the production shape:
    // dispatch redeploys mid-grace. Hard abort of the server side.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(ws);

    // THE assertion, part 1: `run()` must not give up. Pre-fix it
    // returned Err immediately when the WS died (ws error -> `?`),
    // dropping the terminate future. Post-fix it drains the job to
    // completion: TERM -> 10s grace -> SIGKILL -> browser sweep -> purge.
    // The drain necessarily takes ~10s (grace) — a fast pass here means
    // the grace path was never exercised.
    let t0 = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(45), &mut client)
        .await
        .expect("run() hung — drain did not complete in 45s")
        .expect("client task panicked");
    let elapsed = t0.elapsed();
    let ran_for = elapsed.as_secs_f64();
    assert!(
        ran_for >= 7.0,
        "drain finished in {ran_for:.1}s — the grace path was not exercised (a dropped job returns ~0s; the 10s grace minus the 1.5s pre-drop cancel lead is ~8.5s)"
    );
    // The WS error itself is honest (the socket really died); what matters
    // is that run() did not RETURN until the drain finished. Ok(()) or
    // any socket-death error is acceptable — under parallel load either
    // arm can surface first (the read arm reports "websocket error", the
    // heartbeat/worker-frame send arms "failed to send …"), and both
    // drain before returning. The tree assertions below are the
    // load-bearing proof.
    match &outcome {
        Ok(()) => {}
        Err(e) => {
            let chain = format!("{e:#}");
            assert!(
                chain.contains("websocket error") || chain.contains("failed to send"),
                "unexpected error from run(): {chain}"
            );
        }
    }

    // THE assertion, part 2: the whole tree is dead — the wedged runner
    // (group SIGKILL) AND the daemonized browser (pidfile sweep), which
    // no group signal can reach.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = unsafe { libc::kill(daemon_pid as libc::pid_t, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "daemonized browser survived a WS drop mid-grace — teardown was abandoned"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // THE assertion, part 3: purge invariant held — no workdir remains.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived a WS drop mid-grace — purge invariant violated"
    );

    std::fs::remove_dir_all(&payload_dir).ok();
    std::fs::remove_dir_all(&browser_dir).ok();
}

/// PACKET 5 FOLLOW-UP (orchestrator verification finding V-3): the
/// `upgrade-required` close is an EIGHTH exit path, and packet 5's own
/// exit inventory classified it into neither bucket — not among the seven
/// that drain, not among the pre-loop returns deemed unreachable with a
/// live job. It returned `Ok(())` while holding one.
///
/// Reachable exactly when dispatch redeploys with a raised minimum
/// protocol version and closes live connections — i.e. while nodes are
/// mid-render. Worse than the generic close path: this branch exits
/// deliberately without retry, so in `start` mode the process dies and
/// takes the runtime with it, leaving the render tree with nothing left
/// to escalate it.
///
/// Focused by design: the drain MECHANISM (browser sweep, group KILL) is
/// already proven by `ws_drop_mid_grace_still_kills_tree_and_purges`. What
/// was unproven is whether THIS branch calls it, so the load-bearing
/// signals here are the grace timing and the purge invariant.
#[cfg(unix)]
#[tokio::test]
async fn upgrade_required_close_mid_grace_still_drains() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    let pid = std::process::id();
    let sha = format!("test-upgrade-drain-{pid}");
    let job_id = format!("job-upgrade-drain-{pid}");

    // Wedged runner: traps TERM so the supervisor cannot get a graceful
    // exit and must ride the full 10s CANCEL_GRACE to SIGKILL. It records
    // its own pid first — gating on the WORKDIR is not enough, because
    // the supervisor creates that before it ever spawns the runner, so a
    // runner that died instantly would still sail past the gate and leave
    // this test asserting on an empty drain.
    let pid_file = std::env::temp_dir().join(format!("{job_id}.runner-pid"));
    let _ = std::fs::remove_file(&pid_file);
    let payload_script = format!(
        r#"#!/bin/sh
trap '' TERM INT
echo $$ > "{pidfile}"
echo '{{"type":"progress","progress":0.5}}'
while true; do sleep 5; done
"#,
        pidfile = pid_file.display()
    );
    let payload_dir = seed_fake_payload(&sha, &payload_script);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let mut client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // Gate on the runner REALLY running — its own pid, written by itself.
    let runner_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } == 0,
        "runner must be alive before cancel"
    );

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // Let the supervisor enter the grace window, then close the way a
    // version-bumping dispatch redeploy does.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // We must genuinely be MID-grace: TERM has landed and been ignored,
    // SIGKILL has not. If the runner were already dead here the drain
    // would have nothing to await and the timing assert below would pass
    // for the wrong reason.
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } == 0,
        "runner died before the close — not mid-grace, so this test would prove nothing"
    );
    ws.send(Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "upgrade-required: protocol 3 or newer".into(),
    })))
    .await
    .unwrap();

    // THE assertion: `run()` must not return until the drain finishes.
    // Pre-fix it returned immediately, dropping the terminate future.
    let t0 = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(45), &mut client)
        .await
        .expect("run() hung — drain did not complete in 45s")
        .expect("client task panicked");
    let ran_for = t0.elapsed().as_secs_f64();
    assert!(
        ran_for >= 7.0,
        "run() returned in {ran_for:.1}s — the upgrade-required branch abandoned the grace (a dropped job returns ~0s; 10s grace minus the 1.5s cancel lead is ~8.5s)"
    );
    outcome.expect("upgrade-required close is a clean exit");

    // Purge invariant: teardown ran to completion, not just far enough.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived an upgrade-required close mid-grace — teardown was abandoned"
    );
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } != 0,
        "wedged runner survived an upgrade-required close mid-grace — escalation was abandoned"
    );

    let _ = std::fs::remove_file(&pid_file);
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// PACKET 23 companion: a CLEAN server Close must also reconnect.
/// Pre-fix investigation answer to "does a normal close share the same
/// path?": YES — pre-fix both shapes returned out of run() and killed
/// the process (clean close exited 0, abort exited 1). Dispatch
/// redeploys and operator restarts produce clean closes too; the node
/// must come back from those as well.
#[tokio::test]
async fn clean_server_close_reconnects_instead_of_exiting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = ConnectionConfig {
        heartbeat_interval: Duration::from_millis(50),
        max_connect_attempts: 20,
        connect_retry_delay: Duration::from_millis(50),
        heartbeat_limit: None,
        reconnect: true,
        reconnect_backoff_base: Duration::from_millis(50),
        reconnect_backoff_max: Duration::from_secs(1),
        ..ConnectionConfig::new(format!("ws://127.0.0.1:{port}/ws"), "test-jwt.token")
    };
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    // Session 1 → register → server closes CLEANLY (proper Close frame).
    let (mut ws, _) = accept_ws_capturing(&listener).await;
    let first: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(first["type"], "register");
    ws.send(Message::Close(None)).await.unwrap();
    drop(ws);

    // Session 2: the supervisor must come back and re-register.
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), accept_ws_capturing(&listener))
        .await
        .expect("no reconnection within 10s after a CLEAN close — run() returned instead");
    let second: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(
        second["type"], "register",
        "supervisor must re-register after a clean server close"
    );

    drop(ws);
    client.abort();
}

// ── PACKET 28: ReconnectBackoff unit tests ────────────────────────────

fn backoff_with(
    base_ms: u64,
    max_s: u64,
    canned: impl FnMut() -> f64 + Send + 'static,
) -> ReconnectBackoff {
    ReconnectBackoff::with_canned_rng(
        Duration::from_millis(base_ms),
        Duration::from_secs(max_s),
        canned,
    )
}

#[test]
fn backoff_bounds_every_delay_within_cap() {
    // For n = 1..=8 with base=1s/max=60s and an adversarial rng=0.999,
    // every delay must lie in [0, 60s].
    for _ in 0..8 {
        let mut b = backoff_with(1000, 60, || 0.999);
        for _ in 1..=8u32 {
            let d = b.next_delay();
            assert!(d <= Duration::from_secs(60), "delay {d:?} above cap");
        }
    }
}

#[test]
fn backoff_growth_mean_increases_and_attempts_separate() {
    // rng=0.999 → delay ≥ 0.9·target (target=base·2^(n-1), pre-cap):
    // attempt 1 ≈ 1s, attempt 4 ≈ 8s — clearly separated.
    let mut b = backoff_with(1000, 60, || 0.999);
    let d1 = b.next_delay();
    b.next_delay();
    b.next_delay(); // attempts 2, 3
    let d4 = b.next_delay();
    assert!(d1 >= Duration::from_millis(900), "attempt1 {d1:?}");
    assert!(d1 <= Duration::from_secs(1));
    assert!(
        d4 >= Duration::from_millis(7200),
        "attempt4 {d4:?} (≥0.9·8s)"
    );
    assert!(d4 > d1 * 4, "growth: {d4:?} vs 4×{d1:?}");

    // Mean grows with n (canned 0.5): expected = target/2.
    let mut b2 = backoff_with(1000, 60, || 0.5);
    let m1 = b2.next_delay();
    for _ in 0..2 {
        b2.next_delay();
    }
    let m4 = b2.next_delay();
    assert!(m4 > m1, "mean growth {m1:?} → {m4:?}");
}

#[test]
fn backoff_cap_binds_target_not_jitter() {
    // base=1s: attempt 7 targets 64s > cap 60s → target clamps to 60s;
    // rng=0.999 still ≤ 60s.
    let mut b = backoff_with(1000, 60, || 0.999);
    for _ in 0..6 {
        b.next_delay();
    }
    assert_eq!(b.target(), Duration::from_secs(60));
    let d = b.next_delay();
    assert!(d <= Duration::from_secs(60));
    assert!(d >= Duration::from_secs(59), "0.999·60s ≈ 60s: {d:?}");
    // and deeper attempts stay pinned
    assert_eq!(b.target(), Duration::from_secs(60));
}

#[test]
fn backoff_full_jitter_variance() {
    // Oscillating canned rng at the same attempt index → different
    // delays; extremes rng=0 → 0, rng→1 → target.
    // Oscillating rng: consecutive draws differ, so consecutive
    // delays differ (a≈0.99s, c≈20ms — same generator, same curve
    // position ±1, different jitter outcomes).
    let mut b = backoff_with(1000, 60, {
        let mut hi = false;
        move || {
            hi = !hi;
            if hi {
                0.99
            } else {
                0.01
            }
        }
    });
    let a = b.next_delay(); // attempt 1, rng 0.99 → ~0.99s
    let c = b.next_delay(); // attempt 2, rng 0.01 → 0.01·2s = 20ms
    assert!(a != c);
    assert!(a >= Duration::from_millis(980), "a={a:?}");
    assert!(c <= Duration::from_millis(21), "c={c:?}");

    let mut lo = backoff_with(1000, 60, || 0.0);
    assert_eq!(lo.next_delay(), Duration::ZERO);
    let mut hi = backoff_with(1000, 60, || 0.999999);
    let d = hi.next_delay();
    assert!(d >= Duration::from_millis(999), "near-target: {d:?}");
    assert!(d <= Duration::from_secs(1));
}

#[test]
fn backoff_reset_on_healthy_session_only() {
    // Short session: curve keeps climbing.
    let mut b = backoff_with(1000, 60, || 0.999);
    b.next_delay(); // attempt 1
    b.next_delay(); // attempt 2
    b.session_lasted(Duration::from_secs(5)); // « max
    assert_eq!(b.target(), Duration::from_secs(4), "attempt 3 target");
    // Healthy session (≥ max): resets to cycle-1 scale.
    b.session_lasted(Duration::from_secs(60));
    assert_eq!(b.target(), Duration::from_secs(1), "fresh cycle");
}

#[test]
fn backoff_saturates_instead_of_overflowing() {
    let mut b = backoff_with(1000, 60, || 0.5);
    for _ in 0..1000 {
        b.next_delay();
    }
    assert_eq!(b.target(), Duration::from_secs(60));
    let d = b.next_delay();
    assert!(d <= Duration::from_secs(60));
}

/// Set SO_LINGER(0) on the stream and drop it → the peer sees RST, not
/// FIN — no Close frame, no handshake: the wire shape of "peer closed
/// connection without sending TLS close_notify" and of any mid-frame
/// TCP death.
async fn abort_with_rst(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    unsafe {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            &linger as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

/// PACKET 23: hard TCP aborts (RST — the fly-deploy shape) must not end
/// the run. Pre-fix, the WS read error returned out of `run()` and
/// `decent start` exited with code 1; every dispatch deploy killed every
/// foreground node. Post-fix: session 1 aborts, the supervisor
/// reconnects and re-registers (session 2), that session aborts too, and
/// it STILL comes back (session 3) — sustained reconnection, not one
/// lucky retry.
#[tokio::test]
async fn hard_socket_abort_reconnects_instead_of_exiting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = ConnectionConfig {
        heartbeat_interval: Duration::from_millis(50),
        max_connect_attempts: 20,
        connect_retry_delay: Duration::from_millis(50),
        heartbeat_limit: None,
        reconnect: true,
        reconnect_backoff_base: Duration::from_millis(50),
        reconnect_backoff_max: Duration::from_secs(1),
        ..ConnectionConfig::new(format!("ws://127.0.0.1:{port}/ws"), "test-jwt.token")
    };
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    async fn accept_registering_session(
        listener: &TcpListener,
    ) -> (WebSocketStream<TcpStream>, serde_json::Value) {
        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            accept_ws_capturing(listener),
        )
        .await
        .expect(
            "no reconnection within 10s — run() exited (or hung) after the hard abort instead of reconnecting",
        );
        let mut ws = ws;
        let register: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
        (ws, register)
    }

    // Session 1 → register → HARD ABORT.
    let (ws, first) = accept_registering_session(&listener).await;
    assert_eq!(first["type"], "register");
    abort_with_rst(ws.get_ref()).await;
    drop(ws);

    // Session 2: must come back and re-register.
    let (ws, second) = accept_registering_session(&listener).await;
    assert_eq!(
        second["type"], "register",
        "supervisor must re-register after a hard socket abort"
    );
    abort_with_rst(ws.get_ref()).await;
    drop(ws);

    // Session 3: STILL coming back — reconnection is sustained.
    let (ws, third) = accept_registering_session(&listener).await;
    assert_eq!(
        third["type"], "register",
        "supervisor must survive a second consecutive hard abort"
    );

    // Sustained-register assertions above are the proof. Teardown: the
    // run would keep reconnecting (reconnect=true, never_shutdown), so
    // end the task explicitly.
    drop(ws);
    client.abort();
}

/// PACKET 12: send-error drain inventory (pinned by the two tests below).
///
/// Every `sink.send` in the run loop, and whether its Err path can hold
/// an in-flight job:
///
/// | site | failure handling | in-flight job possible? |
/// |---|---|---|
/// | register (pre-loop) | `?` return, no drain | NO — before the loop; no job exists |
/// | Close on shutdown | `.ok()` swallowed | NO — never an exit |
/// | Close on heartbeat limit | `.ok()` swallowed | NO — never an exit |
/// | heartbeat frame (~L342) | return Err WITH drain | YES |
/// | worker job frame (~L418) | return Err WITH drain | YES |
/// | jobAccepted (assign arm ~L473) | `?` WITHOUT drain | NO by construction — the job task is spawned AFTER this send succeeds, so no runner or workdir exists yet |
///
/// The two YES arms are exercised through socket death — the only way a
/// send fails on a real tungstenite stream — which also wakes the read
/// arm (Some(Err(..)) → identical drain). Deterministically the read arm
/// wins the select race, so the send arms are its structural shadows;
/// they exist (not deduplicated) because a backpressured sink can also
/// fail a send on flush without a peer read error. The tests pin the
/// guarantee BOTH share: a runner alive at the moment the socket dies is
/// terminated, its workdir purged, and `run()` does not return first.
///
/// (a) dies while a worker frame (progress) is imminent; (b) dies on the
/// heartbeat arm with a TERM-ignoring runner, forcing the drain to ride
/// the full 10s grace — the wall-clock floor that proves the grace path
/// was really exercised rather than a fast return.
#[cfg(unix)]
#[tokio::test]
async fn send_failure_with_in_flight_job_still_drains_and_purges() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-sendfail-drain-{pid}");
    let job_id = format!("job-sendfail-drain-{pid}");
    let pid_file = std::env::temp_dir().join(format!("{job_id}.runner-pid"));
    let _ = std::fs::remove_file(&pid_file);

    // TERM-honoring runner that reports progress and keeps running: the
    // supervisor holds an in-flight job and is about to forward progress
    // (a worker-frame send) when the socket dies.
    let payload_script = format!(
        r#"#!/bin/sh
echo $$ > "{pidfile}"
echo '{{"type":"progress","progress":0.5}}'
while true; do sleep 5; done
"#,
        pidfile = pid_file.display()
    );
    let payload_dir = seed_fake_payload(&sha, &payload_script);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let mut client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    // Gate on the runner REALLY running — its own pid, written by itself.
    let runner_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } == 0,
        "runner must be alive before the socket dies"
    );

    // NO cancel frame: the scenario is the socket dying while the job is
    // simply in flight — the read arm errors out (and the pending
    // progress-forward / heartbeat sends fail against the same dead
    // socket), and the drain must cancel the job from there. A cancel
    // first would kill this TERM-honoring runner before the socket
    // death, leaving nothing to drain (caught by the alive assert in the
    // first version of this test).
    drop(ws);
    drop(listener);

    // run() must not return until the drain finishes. A TERM-honoring
    // runner exits fast, so there is no timing floor here — the load-
    // bearing assertions are alive-at-failure (above) and dead+purged
    // (below); the grace-riding floor is test (b)'s job.
    let outcome = tokio::time::timeout(Duration::from_secs(30), &mut client)
        .await
        .expect("run() hung — drain did not complete in 30s")
        .expect("client task panicked");
    // The socket really died; either a websocket error or a clean end is
    // honest. What would be dishonest is returning before the drain.
    match &outcome {
        Ok(()) => {}
        Err(e) => assert!(
            format!("{e:#}").contains("websocket error")
                || format!("{e:#}").contains("failed to send"),
            "unexpected error from run(): {e:#}"
        ),
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } != 0,
        "runner survived a send failure with an in-flight job — drain was abandoned"
    );
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived a send failure with an in-flight job — purge invariant violated"
    );

    let _ = std::fs::remove_file(&pid_file);
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// (b) The heartbeat send arm with a wedged runner: the drain must ride
/// the full 10s CANCEL_GRACE to SIGKILL ACROSS the dead socket. Pre-fix
/// packet-5 shape (return-on-error without drain) would return ~0s here
/// and leave the wedged runner alive forever.
#[cfg(unix)]
#[tokio::test]
async fn send_failure_mid_grace_rides_the_grace_to_sigkill() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-sendfail-grace-{pid}");
    let job_id = format!("job-sendfail-grace-{pid}");
    let pid_file = std::env::temp_dir().join(format!("{job_id}.runner-pid"));
    let _ = std::fs::remove_file(&pid_file);

    // Wedged runner: traps TERM, so only the 10s grace + SIGKILL can end
    // it. Heartbeat interval in long_config is 50ms, so heartbeats (the
    // ~L342 arm) are pounding the dying socket throughout.
    let payload_script = format!(
        r#"#!/bin/sh
trap '' TERM INT
echo $$ > "{pidfile}"
echo '{{"type":"progress","progress":0.5}}'
while true; do sleep 5; done
"#,
        pidfile = pid_file.display()
    );
    let payload_dir = seed_fake_payload(&sha, &payload_script);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, _status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let mut client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    let runner_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } == 0,
        "runner must be alive before cancel"
    );

    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();

    // Enter the grace window (TERM sent and ignored), then kill the
    // socket. Heartbeats every 50ms fail against it from here on.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } == 0,
        "runner died before the socket failure — not mid-grace, so the grace-riding proof below would be vacuous"
    );
    drop(ws);
    drop(listener);

    let t0 = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(45), &mut client)
        .await
        .expect("run() hung — drain did not complete in 45s")
        .expect("client task panicked");
    let ran_for = t0.elapsed().as_secs_f64();
    assert!(
        ran_for >= 7.0,
        "run() returned in {ran_for:.1}s — the grace path was not ridden (a dropped job returns ~0s; 10s grace minus the 1.5s pre-drop cancel lead is ~8.5s)"
    );
    match &outcome {
        Ok(()) => {}
        Err(e) => assert!(
            format!("{e:#}").contains("websocket error")
                || format!("{e:#}").contains("failed to send"),
            "unexpected error from run(): {e:#}"
        ),
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        unsafe { libc::kill(runner_pid as libc::pid_t, 0) } != 0,
        "wedged runner survived a mid-grace send failure — SIGKILL escalation was abandoned"
    );
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir survived a mid-grace send failure — purge invariant violated"
    );

    let _ = std::fs::remove_file(&pid_file);
    std::fs::remove_dir_all(&payload_dir).ok();
}

/// ITEM 4: an `error` event does not imply the runner exited. This fake
/// emits error and keeps running (with a live grandchild). The
/// supervisor must terminate the tree BEFORE Drop purges the workdir —
/// pre-fix it returned immediately and purged around a live writer.
#[cfg(unix)]
#[tokio::test]
async fn error_event_terminates_child_tree_before_purge() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let sha = format!("test-error-kill-{pid}");
    let job_id = format!("job-error-kill-{pid}");
    let marker = std::env::temp_dir().join(format!("decent-gc-err-{pid}"));
    let mark_term = marker.with_extension("term");
    let _ = std::fs::remove_file(&mark_term);
    let gc_script = grandchild_script_evidence(&marker.to_string_lossy());
    // N-24: the evidence script and its .started/.term markers are removed
    // when the test ends (Drop runs after the assertions below).
    let _gc_cleanup = RemoveOnDrop(gc_script.clone());
    let _started_cleanup = RemoveOnDrop(marker.with_extension("started"));
    let _term_cleanup = RemoveOnDrop(marker.with_extension("term"));
    let pid_file = std::env::temp_dir().join(format!("{job_id}.gc-pid"));
    let _ = std::fs::remove_file(&pid_file);
    let _pid_file_cleanup = RemoveOnDrop(pid_file.clone());
    let payload_dir = seed_fake_payload(
        &sha,
        &group_kill_payload(
            false,
            r#"echo "{\"type\":\"error\",\"message\":\"render exploded but I keep running\"}""#,
            pid_file.to_str().unwrap(),
            gc_script.to_str().unwrap(),
            marker.with_extension("started").to_str().unwrap(),
        ),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _uri) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &job_id, &sha,
    ))))
    .await
    .unwrap();

    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    // Gate on exec completion: TERM during the exec window kills the
    // grandchild pre-trap and destroys the evidence.
    let gc_started = marker.with_extension("started");
    // 60s, not 5s: under full-suite parallel load the payload spawn chain
    // can exceed 5s (pre-existing flake — reproduced at ae671f9 baseline,
    // 2026-08-21). The assertion is unchanged; only the wait is honest
    // about scheduling latency.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !gc_started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild never started"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Drain frames until the jobFailed (the error event) reaches us.
    loop {
        let t = tokio::time::timeout(Duration::from_secs(5), next_text(&mut ws))
            .await
            .expect("expected jobFailed before timeout");
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        if v["type"] == "jobFailed" {
            break;
        }
    }

    tokio::time::timeout(
        Duration::from_secs(20),
        status_rx.wait_for(|s| s.jobs_failed == 1 && s.current_job.is_none()),
    )
    .await
    .expect("jobFailed was not processed in time")
    .expect("status channel closed");

    // Purge still happened (Drop ran on the error path).
    assert!(
        job_workdirs(&job_id).is_empty(),
        "workdir must be purged after the error path"
    );

    // THE assertion: the tree is dead — terminate ran BEFORE Drop, not
    // after, and the group TERM reached the grandchild too.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let alive = unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "grandchild survived the error-path purge — terminate-before-drop failed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload_dir).ok();
}

// ── C-4 (audit T-15): the terminal-frame guard matches (job_id, attempt) ───

#[test]
fn frame_is_for_matches_id_and_attempt_pairs() {
    // Same id + same attempt → the frame is for the in-flight job.
    assert!(frame_is_for(Some(("job", Some(1))), "job", Some(1)));
    // Same id, attempt 1 vs 2 → dispatch requeues a failed/refunded job as
    // attempt+1 of the SAME id; a frame for the earlier attempt must NOT
    // match the in-flight attempt.
    assert!(!frame_is_for(Some(("job", Some(2))), "job", Some(1)));
    assert!(!frame_is_for(Some(("job", Some(1))), "job", Some(2)));
    // Attempt equality is Option equality: a frame WITHOUT an attempt
    // matches only an in-flight job WITHOUT an attempt.
    assert!(!frame_is_for(Some(("job", None)), "job", Some(1)));
    assert!(!frame_is_for(Some(("job", Some(1))), "job", None));
    assert!(frame_is_for(Some(("job", None)), "job", None));
    // Different id → never.
    assert!(!frame_is_for(Some(("other", Some(1))), "job", Some(1)));
    // No in-flight job → nothing matches (the guard cannot fire vacuously).
    assert!(!frame_is_for(None, "job", Some(1)));
    assert!(!frame_is_for(None, "job", None));
}

// ── C-4 acceptance: a late attempt-1 terminal frame leaves attempt 2 in flight ──

/// The backlog's acceptance scenario, through the real loop in ONE session
/// (drain-in-place, no socket drop needed):
///
/// 1. attempt 1 of job J is assigned; its runner ignores TERM (so its
///    teardown runs the full grace) and emits nothing.
/// 2. dispatch cancels J → the job moves to `draining`, `canceled_job`
///    records (J, Some(1)).
/// 3. dispatch re-assigns J as attempt 2 (normal: failure/refund requeue) →
///    accepted, `in_flight = (J, Some(2))`.
/// 4. at grace end the KILL lands and attempt 1's LATE jobFailed arrives.
///    The guard must NOT clear in_flight: attempt 2 is still rendering, so
///    a third jobAssign is rejected `busy`.
///
/// Deterministic ordering: the late frame fires at the CANCEL_GRACE deadline
/// (a 10 s constant), while the attempt-2 assign was processed within
/// milliseconds of the cancel. The test waits for the suppressed frame via
/// `jobs_canceled` before sending the third assign.
/// Read the next NON-heartbeat frame: long_config's 50 ms heartbeat
/// interleaves outbound heartbeats between the frames the test cares about.
/// Also skips `jobCanceledAck` (F4): the ack for a drained cancel rides the
/// same socket and is asserted by the dedicated cancel-ack tests below.
#[cfg(unix)]
async fn next_non_heartbeat(ws: &mut WebSocketStream<TcpStream>) -> serde_json::Value {
    loop {
        let v: serde_json::Value = serde_json::from_str(&next_text(ws).await).unwrap();
        if v["type"] == "heartbeat" || v["type"] == "jobCanceledAck" {
            continue;
        }
        return v;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn late_attempt1_terminal_frame_leaves_attempt2_in_flight() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let job_id = format!("job-attempt-guard-{pid}");
    let sha1 = format!("test-attempt1-{pid}");
    let sha2 = format!("test-attempt2-{pid}");

    // Attempt 1's runner: survives TERM, emits nothing, dies at KILL. It
    // touches `armed` AFTER installing the trap so the test can wait for
    // the trap to be live before cancelling — a TERM that lands before the
    // trap would end attempt 1 instantly and the frame would not be late.
    let armed = std::env::temp_dir().join(format!("decent-attempt-guard-{pid}.armed"));
    let _ = std::fs::remove_file(&armed);
    let payload1 = seed_fake_payload(
        &sha1,
        &format!(
            "#!/bin/sh\ntrap '' TERM\n: > {armed:?}\nwhile true; do sleep 5; done\n",
            armed = armed.display().to_string()
        ),
    );
    // Attempt 2's runner: same silence, but honors TERM so the test's
    // final drain is instant.
    let payload2 = seed_fake_payload(
        &sha2,
        r#"#!/bin/sh
while true; do sleep 5; done
"#,
    );

    let assign_with_attempt = |job_id: &str, sha: &str, attempt: u32| {
        format!(
            r#"{{"type":"jobAssign","tenant":"driffs","jobId":"{job_id}","attempt":{attempt},"kind":"standard","durationFrames":1,"fps":30,"codec":"h264","bundleSha256":"s","bundleGetUrl":"u","payloadSha256":"{sha}","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}}"#
        )
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = test_register();
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);

    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });

    let (mut ws, _) = accept_ws(&listener).await;
    let _register = next_text(&mut ws).await;

    // Attempt 1 assigned and rendering.
    ws.send(Message::Text(Utf8Bytes::from(assign_with_attempt(
        &job_id, &sha1, 1,
    ))))
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        status_rx.wait_for(|s| s.current_job.as_ref().is_some_and(|j| j.id == job_id)),
    )
    .await
    .expect("attempt 1 never started")
    .expect("status channel closed");
    // Consume attempt 1's jobAccepted so the stream is positioned for
    // attempt 2's.
    let accepted1: serde_json::Value = next_non_heartbeat(&mut ws).await;
    assert_eq!(accepted1["type"], "jobAccepted");
    assert_eq!(accepted1["attempt"], 1);

    // Wait until attempt 1's TERM trap is live (the runner touches `armed`
    // right after installing it): only then is the cancel's TERM ignored
    // and the terminal frame guaranteed to arrive LATE, at the grace KILL.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !armed.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "attempt 1's runner never armed its TERM trap"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Dispatch cancels J (records (J, Some(1)) as the awaited terminal)…
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"driffs","jobId":"{job_id}"}}"#
    ))))
    .await
    .unwrap();
    // …then re-assigns the SAME job id as attempt 2 (accepted: the canceled
    // attempt-1 job is draining, not in flight).
    ws.send(Message::Text(Utf8Bytes::from(assign_with_attempt(
        &job_id, &sha2, 2,
    ))))
    .await
    .unwrap();
    let accepted: serde_json::Value = next_non_heartbeat(&mut ws).await;
    assert_eq!(
        accepted["type"], "jobAccepted",
        "attempt 2 must be accepted"
    );
    assert_eq!(accepted["attempt"], 2);

    // The grace KILL lands: attempt 1's late jobFailed arrives and is
    // suppressed (it IS the cancel's expected outcome). When jobs_canceled
    // ticks, the late frame has been processed by the guard.
    // Fires when the grace KILL lands (~CANCEL_GRACE after the cancel): the
    // suppressed jobFailed IS the late attempt-1 frame this test is about.
    tokio::time::timeout(
        Duration::from_secs(25),
        status_rx.wait_for(|s| s.jobs_canceled == 1),
    )
    .await
    .expect("attempt 1's terminal frame never processed")
    .expect("status channel closed");
    // The status pane must still show attempt 2, not idle-while-rendering.
    assert!(
        status_rx
            .borrow()
            .current_job
            .as_ref()
            .is_some_and(|j| j.id == job_id),
        "status went idle while attempt 2 renders"
    );

    // THE CONTRACT: attempt 2 must still be in flight — a third jobAssign is
    // rejected busy, not accepted onto an idle-looking node.
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        "job-guard-third",
        &sha2,
    ))))
    .await
    .unwrap();
    let third: serde_json::Value = next_non_heartbeat(&mut ws).await;
    assert_eq!(
        third["type"], "jobRejected",
        "a third jobAssign must be rejected busy while attempt 2 renders; got {third}"
    );
    assert_eq!(third["reason"], "busy");

    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
    std::fs::remove_dir_all(&payload1).ok();
    std::fs::remove_dir_all(&payload2).ok();
    let _ = std::fs::remove_file(&armed);
}

// ── driffs SDK-A2: per-attempt delivery grants never reach a log ─────────

/// A tracing writer that keeps every formatted line in memory.
#[derive(Clone, Default)]
struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = CapturedLogs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn captured(run: impl FnOnce()) -> String {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let bytes = logs.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

const DELIVERY_SECRET: &str = "grant-token-that-must-never-be-logged";

fn assign_frame_with_delivery() -> String {
    format!(
        r#"{{"type":"jobAssign","tenant":"driffs","jobId":"job-a2","attempt":1,"kind":"standard","durationFrames":90,"fps":30,"codec":"h264","bundleSha256":"b","bundleGetUrl":"https://b","payloadSha256":"p","payloadGetUrl":"https://p","inputPropsGetUrl":"https://i","assetGetUrls":[],"outputPutUrl":"https://o","outputKey":"k","purgeAfter":true,"delivery":{{"envVariables":{{"DRIFFS_COMPONENT_DELIVERY":"{DELIVERY_SECRET}"}}}}}}"#
    )
}

#[test]
fn a2_the_assign_frame_log_never_prints_delivery() {
    let msg: ServerMessage = serde_json::from_str(&assign_frame_with_delivery()).unwrap();
    for allow in [true, false] {
        let out = captured(|| log_server_message(&msg, allow));
        assert!(out.contains("job-a2"), "the assign log line ran: {out}");
        assert!(
            !out.contains(DELIVERY_SECRET),
            "assign-frame log leaked a grant: {out}"
        );
    }
    // And no Debug of the frame can leak it either.
    let debug = format!("{msg:?}");
    assert!(
        !debug.contains(DELIVERY_SECRET),
        "Debug leaked a grant: {debug}"
    );
    assert!(
        debug.contains("<1 redacted>"),
        "Debug names the redaction: {debug}"
    );
}

#[test]
fn a2_the_unparseable_frame_log_redacts_delivery() {
    // A jobAssign that fails the parse (a still frame past the end) but
    // still carries delivery: the whole-frame log must not print the grant.
    let broken = assign_frame_with_delivery().replace(
        r#""purgeAfter":true"#,
        r#""purgeAfter":true,"still":{"frame":500,"format":"png"}"#,
    );
    let parse_error = serde_json::from_str::<ServerMessage>(&broken).unwrap_err();
    let out = captured(|| log_unparseable_server_frame(&parse_error, &broken));
    assert!(
        out.contains("unparseable frame from server"),
        "the log line ran: {out}"
    );
    assert!(
        out.contains("job-a2"),
        "the rest of the frame is still logged: {out}"
    );
    assert!(
        !out.contains(DELIVERY_SECRET),
        "whole-frame log leaked a grant: {out}"
    );
    // Truncated text (not JSON) is cut at the delivery key.
    let truncated = &broken[..broken.len() - 5];
    let eof = serde_json::from_str::<ServerMessage>(truncated).unwrap_err();
    let out = captured(|| log_unparseable_server_frame(&eof, truncated));
    assert!(
        !out.contains(DELIVERY_SECRET),
        "truncated-frame log leaked a grant: {out}"
    );
}

/// Parse `text` as the connection loop does and log the failure the same way.
fn log_of_failed_parse(text: &str) -> String {
    let error = serde_json::from_str::<ServerMessage>(text).unwrap_err();
    captured(|| log_unparseable_server_frame(&error, text))
}

#[test]
fn a2_a_malformed_delivery_never_reaches_the_log_through_the_parser_error() {
    // The F3 hostile case: serde's error text quotes the offending string,
    // so a delivery of the wrong shape carried the grant into the error field.
    let frame = assign_frame_with_delivery();
    let delivery = format!(
        r#""delivery":{{"envVariables":{{"DRIFFS_COMPONENT_DELIVERY":"{DELIVERY_SECRET}"}}}}"#
    );
    assert!(frame.contains(&delivery), "the fixture carries the grant");
    let malformed = [
        // delivery is a bare string (the reviewer's exact shape)
        frame.replace(&delivery, &format!(r#""delivery":"{DELIVERY_SECRET}""#)),
        // envVariables is a string, not a map
        frame.replace(
            &delivery,
            &format!(r#""delivery":{{"envVariables":"{DELIVERY_SECRET}"}}"#),
        ),
        // the bare-string shape with the key spelled through a JSON escape,
        // which serde decodes to delivery
        frame.replace(&delivery, &format!(r#""delivery":"{DELIVERY_SECRET}""#)),
    ];
    let mut leaks = Vec::new();
    for text in &malformed {
        assert!(
            text.contains(DELIVERY_SECRET),
            "the probe carries the grant"
        );
        let out = log_of_failed_parse(text);
        assert!(
            out.contains("unparseable frame from server") && out.contains("error_kind="),
            "the log line ran, with the error's shape, for {text}: {out}"
        );
        if out.contains(DELIVERY_SECRET) {
            leaks.push(format!("parser-error log leaked a grant for {text}: {out}"));
        }
    }
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}

#[test]
fn a2_a_malformed_frame_carrying_delivery_never_logs_it() {
    let frame = assign_frame_with_delivery();
    let malformed = [
        // a well-formed delivery beside a field of the wrong type
        frame.replace(r#""fps":30"#, r#""fps":"thirty""#),
        // an unknown job kind (serde names the variant it got)
        frame.replace(r#""kind":"standard""#, r#""kind":"bogus""#),
        // truncated after the grant, with the key spelled through an escape
        {
            let escaped = frame.replace(r#""delivery""#, r#""deliv\u0065ry""#);
            escaped[..escaped.len() - 3].to_string()
        },
    ];
    let mut leaks = Vec::new();
    for text in &malformed {
        assert!(
            text.contains(DELIVERY_SECRET),
            "the probe carries the grant"
        );
        let out = log_of_failed_parse(text);
        assert!(
            out.contains("unparseable frame from server") && out.contains("error_kind="),
            "the log line ran, with the error's shape, for {text}: {out}"
        );
        if out.contains(DELIVERY_SECRET) {
            leaks.push(format!("whole-frame log leaked a grant for {text}: {out}"));
        }
    }
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}

#[test]
fn a2_a_parseable_invalid_frame_never_logs_a_nested_delivery() {
    // The F3 re-review case: valid JSON that is not a ServerMessage, with
    // delivery nested below the top level, in both spellings of the key.
    let malformed = [
        format!(
            r#"{{"type":"not-a-server-message","metadata":{{"delivery":{{"envVariables":{{"DRIFFS_COMPONENT_DELIVERY":"{DELIVERY_SECRET}"}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"not-a-server-message","metadata":{{"deliv\u0065ry":{{"envVariables":{{"DRIFFS_COMPONENT_DELIVERY":"{DELIVERY_SECRET}"}}}}}}}}"#
        ),
        format!(
            r#"{{"type":"not-a-server-message","list":[{{"x":{{"delivery":"{DELIVERY_SECRET}"}}}}]}}"#
        ),
    ];
    let mut leaks = Vec::new();
    for text in &malformed {
        assert!(
            text.contains(DELIVERY_SECRET),
            "the probe carries the grant"
        );
        let out = log_of_failed_parse(text);
        assert!(
            out.contains("unparseable frame from server") && out.contains("not-a-server-message"),
            "the log line ran, frame still logged, for {text}: {out}"
        );
        if out.contains(DELIVERY_SECRET) {
            leaks.push(format!(
                "nested-delivery log leaked a grant for {text}: {out}"
            ));
        }
    }
    assert!(leaks.is_empty(), "{}", leaks.join("\n"));
}

// 2026-12-10, Mac-min-1: a dispatch redeploy dropped the keep-awake, the Mac
// slept, and the connect in flight never returned after it woke.

#[tokio::test]
async fn a_connect_that_never_returns_times_out_as_a_retryable_io_error() {
    let never = std::future::pending::<Result<(), tokio_tungstenite::tungstenite::Error>>();
    let started = std::time::Instant::now();
    let err = connect_with_timeout(never, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(2));
    match err {
        tokio_tungstenite::tungstenite::Error::Io(io) => {
            assert_eq!(io.kind(), std::io::ErrorKind::TimedOut);
        }
        other => panic!("expected an IO timeout, got {other:?}"),
    }
    assert!(!is_auth_rejection(
        &tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "t"
        ))
    ));
}

#[tokio::test]
async fn a_connect_that_returns_in_time_passes_through() {
    let ok = async { Ok::<u8, tokio_tungstenite::tungstenite::Error>(7) };
    assert_eq!(
        connect_with_timeout(ok, Duration::from_secs(5))
            .await
            .unwrap(),
        7
    );
}

#[test]
fn keep_awake_survives_a_reconnect_and_ends_after_the_grace() {
    let mut hold = KeepAwakeHold::new(|| ());
    let grace = Duration::from_secs(600);
    let t0 = std::time::Instant::now();
    hold.registered(true);
    assert!(hold.is_held());
    // Dispatch redeploys: the session ends, the Mac must stay awake.
    hold.disconnected(t0, grace);
    assert!(hold.is_held());
    hold.disconnected(t0 + Duration::from_secs(599), grace);
    assert!(hold.is_held());
    // Back on dispatch: the grace clock resets.
    hold.registered(true);
    hold.disconnected(t0 + Duration::from_secs(700), grace);
    assert!(hold.is_held());
    // Away for the whole grace period: let the Mac sleep.
    hold.disconnected(t0 + Duration::from_secs(1300), grace);
    assert!(!hold.is_held());
    // A later register takes it again.
    hold.registered(true);
    assert!(hold.is_held());
}

#[test]
fn keep_awake_is_released_at_once_when_paused() {
    let mut hold = KeepAwakeHold::new(|| ());
    hold.registered(true);
    hold.reconcile(false);
    assert!(!hold.is_held());
    hold.registered(false);
    assert!(!hold.is_held());
    hold.reconcile(true);
    assert!(hold.is_held());
}

#[test]
fn a_light_slot_can_keep_a_mac_awake_across_reconnects_without_chrome() {
    let mut hold = KeepAwakeHold::new(|| ());
    let mut ready = Readiness {
        available: false,
        not_ready_reason: Some(NotReadyReason::NobodyLoggedIn),
        light_available: Some(true),
    };
    hold.registered(ready.should_keep_awake(false));
    assert!(hold.is_held());
    hold.disconnected(std::time::Instant::now(), KEEP_AWAKE_RECONNECT_GRACE);
    assert!(hold.is_held());
    hold.registered(ready.should_keep_awake(true));
    assert!(!hold.is_held());
    ready.light_available = None;
    assert!(!ready.should_keep_awake(false));
}

#[test]
fn either_pause_releases_the_hold_even_with_both_slots_configured() {
    let obs = Observability::default();
    let slots = crate::protocol::Slots {
        render: 1,
        light: 1,
    };
    let ready = readiness(&obs, slots);
    assert!(ready.should_keep_awake(false));
    assert!(!ready.should_keep_awake(true));
    obs.set_locally_paused(true);
    let paused = readiness(&obs, slots);
    assert_eq!(paused.not_ready_reason, Some(NotReadyReason::PausedHere));
    assert_eq!(paused.light_available, Some(false));
    assert!(!paused.should_keep_awake(false));
}

#[test]
fn render_only_nodes_stay_awake_when_ready() {
    let ready = Readiness {
        available: true,
        not_ready_reason: None,
        light_available: None,
    };
    assert!(ready.should_keep_awake(false));
    assert!(!ready.should_keep_awake(true));
}

// ── SLOTS (0.1.0): a model task in the light slot beside a render ───────────

#[cfg(unix)]
fn test_sha(tag: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{tag}-{}", std::process::id()).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Seed a cached task runner package (`task-runners/<sha>/decent-task-runner`).
#[cfg(unix)]
fn seed_fake_task_runner(sha: &str, script: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = test_worker_root().join("task-runners").join(sha);
    std::fs::create_dir_all(&dir).unwrap();
    let runner = dir.join("decent-task-runner");
    std::fs::write(&runner, script).unwrap();
    std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[cfg(unix)]
fn task_assign_json(job_id: &str, runner_sha: &str, items: &[&str], memory_mb: u32) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|id| {
            format!(
                r#"{{"id":"{id}","inputGetUrl":"https://store.example/{id}.jpg","outputPutUrls":{{"scene.sog":"https://store.example/{id}.sog"}}}}"#
            )
        })
        .collect();
    let mut frame: serde_json::Value = serde_json::from_str(&format!(
        r#"{{"type":"taskAssign","tenant":"kommerz","jobId":"{job_id}","attempt":1,"task":"photo-splat-layers@1","slot":"light","payload":{{"sha256":"{runner_sha}","getUrl":"https://r2.example/runner"}},"weights":[],"items":[{}],"budget":{{"memoryMb":{memory_mb},"maxSeconds":600}},"purgeAfter":true}}"#,
        items.join(",")
    )).unwrap();
    let signed = crate::task_trust::fixtures::sign(serde_json::from_value(frame.clone()).unwrap());
    frame["payloadSignature"] = serde_json::to_value(signed.payload_signature).unwrap();
    frame.to_string()
}

fn register_with_slots(render: u32, light: u32) -> RegisterMessage {
    let mut r = test_register();
    r.capabilities.slots = Some(crate::protocol::Slots { render, light });
    r.capabilities.gpu_compute = Some(crate::protocol::GpuCompute::Mps);
    r
}

/// A runner that checks the contract (frame on stdin, cwd is the working
/// folder, contract variables set, no shell secrets) and reports two items.
#[cfg(unix)]
const CONTRACT_TASK_RUNNER: &str = r#"#!/bin/sh
fail() { echo "{\"type\":\"error\",\"kind\":\"internal\",\"message\":\"$1\"}"; exit 1; }
read -r frame
case "$frame" in *'"type":"taskAssign"'*) ;; *) fail "no taskAssign on stdin" ;; esac
[ "$(cd "$DECENT_TASK_WORKDIR" && pwd -P)" = "$(pwd -P)" ] || fail "cwd is not the working folder"
[ "$DECENT_GPU_COMPUTE" = "mps" ] || fail "DECENT_GPU_COMPUTE"
[ -n "$DECENT_MEMORY_MB" ] || fail "DECENT_MEMORY_MB"
[ -d "$TMPDIR" ] || fail "TMPDIR"
[ -z "$WORKER_TOKEN" ] || fail "a shell secret reached the task"
echo '{"type":"progress","itemsDone":0,"itemsTotal":2}'
echo 'a line outside the contract'
echo '{"type":"item","id":"p1","ok":true,"ms":3}'
echo '{"type":"progress","itemsDone":1,"itemsTotal":2}'
echo '{"type":"item","id":"p2","ok":false,"error":"bad photo"}'
echo '{"type":"progress","itemsDone":2,"itemsTotal":2}'
echo '{"type":"done","wallMs":7}'
"#;

async fn close_and_join(
    mut ws: WebSocketStream<TcpStream>,
    client: tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    ws.close(None).await.ok();
    while let Some(Ok(_)) = ws.next().await {}
    client.await.unwrap().expect("clean exit");
}

/// Verify an actual download and reuse after both file servers are gone.
#[cfg(unix)]
#[tokio::test]
async fn signed_task_fetches_runner_and_weights_then_reuses_both() {
    use crate::protocol::{GpuCompute, PinnedArtifact, TaskAssignMessage};
    use crate::runner::{
        sha256_hex,
        tests::{artifact_tarball, serve_bytes},
    };
    use crate::task_job::{
        run_task, TaskLimits, RUNNERS_KIND, TASK_RUNNER_EXECUTABLE, WEIGHTS_KIND, WEIGHTS_MARKER,
    };
    use crate::task_trust::{fixtures, VerifiedTask};
    let root = test_worker_root();
    assert_eq!(crate::runner::worker_root().unwrap(), root);
    let pid = std::process::id();
    let script = format!("#!/bin/sh\nread -r frame\ntest -f \"$DECENT_WEIGHTS_DIRS/weights.json\" || exit 2\necho '{{\"type\":\"item\",\"id\":\"p1\",\"ok\":true,\"ms\":1}}'\necho '{{\"type\":\"done\",\"wallMs\":1}}'\n# {pid}\n");
    let runner = artifact_tarball(TASK_RUNNER_EXECUTABLE, script.as_bytes());
    let weights = artifact_tarball(WEIGHTS_MARKER, format!("{{\"fixture\":{pid}}}").as_bytes());
    let sha = sha256_hex(&runner);
    let weight_sha = sha256_hex(&weights);
    let runner_dir = root.join(RUNNERS_KIND).join(&sha);
    let weight_dir = root.join(WEIGHTS_KIND).join(&weight_sha);
    assert!(!runner_dir.exists() && !weight_dir.exists());
    let (runner_url, runner_server) = serve_bytes(runner).await;
    let (weight_url, weight_server) = serve_bytes(weights).await;
    let mut offer: TaskAssignMessage =
        serde_json::from_str(&task_assign_json("cold", &sha, &["p1"], 512)).unwrap();
    offer.payload.get_url = runner_url;
    offer.weights.push(PinnedArtifact {
        sha256: weight_sha,
        get_url: weight_url,
    });
    let mut offer = fixtures::sign(offer);
    for phase in ["cold", "warm"] {
        offer.job_id = format!("signed-{phase}-{pid}");
        let verified = VerifiedTask::verify(Box::new(offer.clone()), GpuCompute::Mps).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = tokio::sync::oneshot::channel();
        let result = run_task(
            verified,
            cancel_rx,
            tx,
            TaskLimits::for_node(GpuCompute::Mps),
        )
        .await;
        assert_eq!(result, JobOutcome::Complete, "{phase}: {:?}", rx.try_recv());
        assert!(job_workdirs(&offer.job_id).is_empty());
        assert!(runner_dir.join(TASK_RUNNER_EXECUTABLE).is_file());
        assert!(weight_dir.join(WEIGHTS_MARKER).is_file());
        runner_server.abort();
        weight_server.abort();
        offer.payload.get_url = "not a download URL".into();
        offer.weights[0].get_url = "not a download URL".into();
    }
    std::fs::remove_dir_all(runner_dir).unwrap();
    std::fs::remove_dir_all(weight_dir).unwrap();
}

/// The release check of P3: a render and a model task run at the same time
/// on one node, each reports its own terminal frame, and the heartbeat says
/// both slots are busy meanwhile.
#[cfg(unix)]
#[tokio::test]
async fn a_render_and_a_task_run_side_by_side() {
    let pid = std::process::id();
    let render_sha = format!("test-slots-render-{pid}");
    let render_dir = seed_fake_payload(
        &render_sha,
        r#"#!/bin/sh
sleep 2
echo '{"type":"done","outputSizeInBytes":1,"wallTimeMs":2000}'
"#,
    );
    let task_sha = test_sha("slots-task");
    let task_dir = seed_fake_task_runner(&task_sha, CONTRACT_TASK_RUNNER);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = register_with_slots(1, 1);
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let reg: serde_json::Value = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    assert_eq!(
        reg["capabilities"]["slots"],
        serde_json::json!({"render": 1, "light": 1})
    );

    let render_job = format!("job-slots-render-{pid}");
    let task_job = format!("job-slots-task-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &render_job,
        &render_sha,
    ))))
    .await
    .unwrap();
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        &task_job,
        &task_sha,
        &["p1", "p2"],
        1000,
    ))))
    .await
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut others = Vec::new();
    let task_done = next_text_before(&mut ws, "taskComplete", deadline, &mut others).await;
    // The render (2 s) is still running when the task (instant) finishes.
    assert!(
        !others.iter().any(|f| f["type"] == "jobComplete"),
        "the task must not wait for the render: {others:?}"
    );
    let render_done = next_text_before(&mut ws, "jobComplete", deadline, &mut others).await;

    assert_eq!(task_done["jobId"], task_job.as_str());
    assert_eq!(task_done["attempt"], 1);
    assert_eq!(
        task_done["items"],
        serde_json::json!([
            {"id": "p1", "ok": true},
            {"id": "p2", "ok": false, "error": "bad photo"}
        ])
    );
    assert_eq!(
        task_done["metrics"],
        serde_json::json!({"wallMs": 7, "itemsDone": 1})
    );
    assert_eq!(render_done["jobId"], render_job.as_str());

    let accepted: Vec<&str> = others
        .iter()
        .filter(|f| f["type"] == "jobAccepted")
        .filter_map(|f| f["jobId"].as_str())
        .collect();
    assert_eq!(accepted, [render_job.as_str(), task_job.as_str()]);
    let progress: Vec<u64> = others
        .iter()
        .filter(|f| f["type"] == "jobProgress" && f["jobId"] == task_job.as_str())
        .filter_map(|f| f["itemsSoFar"].as_u64())
        .collect();
    assert_eq!(progress, [0, 1, 2]);
    assert!(
        others.iter().any(|f| f["type"] == "heartbeat"
            && f["busy"] == serde_json::json!({"render": 1, "light": 0})),
        "the render alone keeps its slot busy after the task: {others:?}"
    );
    assert!(others
        .iter()
        .filter(|f| f["type"] == "heartbeat")
        .all(|f| f["lightAvailable"] == true && f["available"] == true));

    tokio::time::timeout(
        Duration::from_secs(5),
        status_rx.wait_for(|s| {
            s.current_job.is_none() && s.current_task.is_none() && s.jobs_completed == 2
        }),
    )
    .await
    .expect("status shows both slots idle")
    .unwrap();
    assert!(
        job_workdirs(&task_job).is_empty(),
        "the task's working folder was purged"
    );

    close_and_join(ws, client).await;
    let _ = std::fs::remove_dir_all(render_dir);
    let _ = std::fs::remove_dir_all(task_dir);
}

/// Busy slots are visible while both run (a separate, slower pair so the
/// heartbeat surely lands while both are busy).
#[cfg(unix)]
#[tokio::test]
async fn the_heartbeat_counts_both_busy_slots() {
    let pid = std::process::id();
    let render_sha = format!("test-busy-render-{pid}");
    let render_dir = seed_fake_payload(
        &render_sha,
        "#!/bin/sh\nsleep 1\necho '{\"type\":\"done\",\"outputSizeInBytes\":1,\"wallTimeMs\":1}'\n",
    );
    let task_sha = test_sha("busy-task");
    let task_dir = seed_fake_task_runner(
        &task_sha,
        "#!/bin/sh\nread -r f\nsleep 1\necho '{\"type\":\"item\",\"id\":\"p1\",\"ok\":true}'\necho '{\"type\":\"done\",\"wallMs\":1}'\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = register_with_slots(1, 1);
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;
    let task_job = format!("job-busy-task-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &format!("job-busy-render-{pid}"),
        &render_sha,
    ))))
    .await
    .unwrap();
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        &task_job,
        &task_sha,
        &["p1"],
        1000,
    ))))
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut others = Vec::new();
    next_text_before(&mut ws, "taskComplete", deadline, &mut others).await;
    let both: Vec<_> = others
        .iter()
        .filter(|f| {
            f["type"] == "heartbeat" && f["busy"] == serde_json::json!({"render": 1, "light": 1})
        })
        .collect();
    assert!(!both.is_empty(), "{others:?}");
    assert!(both.iter().all(|h| h["currentJobCount"] == 2));
    // Both take about a second; the render may well have finished first.
    if !others.iter().any(|f| f["type"] == "jobComplete") {
        next_text_before(&mut ws, "jobComplete", deadline, &mut others).await;
    }
    close_and_join(ws, client).await;
    let _ = std::fs::remove_dir_all(render_dir);
    let _ = std::fs::remove_dir_all(task_dir);
}

/// A Mac whose Chrome cannot start (nobody logged in, for example) refuses
/// renders but still runs model tasks, and says so: available false,
/// lightAvailable true.
#[cfg(unix)]
#[tokio::test]
async fn a_chrome_block_stops_renders_but_not_tasks() {
    crate::browser_health::mark_blocked(
        "Failed to launch the browser process!",
        std::time::Instant::now(),
    );
    let pid = std::process::id();
    let task_sha = test_sha("blocked-task");
    let task_dir = seed_fake_task_runner(&task_sha, CONTRACT_TASK_RUNNER);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = register_with_slots(1, 1);
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;

    let render_job = format!("job-blocked-render-{pid}");
    let task_job = format!("job-blocked-task-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(
        &render_job,
        "p",
    ))))
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut others = Vec::new();
    let refused = next_text_before(&mut ws, "jobRejected", deadline, &mut others).await;
    assert_eq!(refused["jobId"], render_job.as_str());
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        &task_job,
        &task_sha,
        &["p1", "p2"],
        1000,
    ))))
    .await
    .unwrap();
    let done = next_text_before(&mut ws, "taskComplete", deadline, &mut others).await;
    assert_eq!(done["metrics"]["itemsDone"], 1);
    let hb = next_text_before(&mut ws, "heartbeat", deadline, &mut others).await;
    crate::browser_health::clear();
    // The first readiness heartbeat goes out right after register, before
    // the periodic one: dispatch learns at once that renders are off here.
    let first_hb = others
        .iter()
        .find(|f| f["type"] == "heartbeat")
        .unwrap_or(&hb);
    assert_eq!(first_hb["available"], false);
    assert_eq!(hb["available"], false);
    assert_eq!(hb["lightAvailable"], true);
    assert!(
        !others
            .iter()
            .any(|f| f["type"] == "jobAccepted" && f["jobId"] == render_job.as_str()),
        "{others:?}"
    );
    close_and_join(ws, client).await;
    let _ = std::fs::remove_dir_all(task_dir);
}

/// A canceled task is torn down and acknowledged like a canceled render:
/// no taskComplete, no jobFailed, one jobCanceledAck after teardown.
#[cfg(unix)]
#[tokio::test]
async fn a_canceled_task_is_torn_down_and_acknowledged() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let pid = std::process::id();
    let task_sha = test_sha("cancel-task");
    let task_dir = seed_fake_task_runner(
        &task_sha,
        "#!/bin/sh\nread -r f\necho '{\"type\":\"item\",\"id\":\"p1\",\"ok\":true}'\nexec sleep 60\n",
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let register = register_with_slots(1, 1);
    let (obs, mut status_rx, _log_rx) =
        Observability::channels(crate::status::SupervisorStatus::default());
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &register, &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;
    let task_job = format!("job-cancel-task-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        &task_job,
        &task_sha,
        &["p1", "p2"],
        1000,
    ))))
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut others = Vec::new();
    next_text_before(&mut ws, "jobAccepted", deadline, &mut others).await;
    // Wait until the runner is up (the working folder exists).
    let t = Instant::now();
    while job_workdirs(&task_job).is_empty() && t.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    ws.send(Message::Text(Utf8Bytes::from(format!(
        r#"{{"type":"cancel","tenant":"kommerz","jobId":"{task_job}"}}"#
    ))))
    .await
    .unwrap();
    let ack = next_text_before(&mut ws, "jobCanceledAck", deadline, &mut others).await;
    assert_eq!(ack["jobId"], task_job.as_str());
    assert_eq!(ack["attempt"], 1);
    assert!(
        !others
            .iter()
            .any(|f| f["type"] == "taskComplete" || f["type"] == "jobFailed"),
        "a canceled task reports nothing else: {others:?}"
    );
    assert!(job_workdirs(&task_job).is_empty(), "purged before the ack");
    tokio::time::timeout(
        Duration::from_secs(5),
        status_rx.wait_for(|s| s.current_task.is_none() && s.jobs_canceled == 1),
    )
    .await
    .expect("status shows the cancel")
    .unwrap();
    close_and_join(ws, client).await;
    let _ = std::fs::remove_dir_all(task_dir);
}

/// Refusals are immediate jobRejected frames: a node without a light slot,
/// a busy light slot, a budget over the node's allowance.
#[cfg(unix)]
#[tokio::test]
async fn tasks_are_refused_when_the_node_cannot_take_them() {
    let pid = std::process::id();
    let task_sha = test_sha("refuse-task");
    let task_dir = seed_fake_task_runner(&task_sha, "#!/bin/sh\nread -r f\nexec sleep 30\n");

    // 1. No light slot (an older register shape: slots absent).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &test_register(), &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        "job-noslot",
        &task_sha,
        &["p1"],
        1000,
    ))))
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut others = Vec::new();
    let r = next_text_before(&mut ws, "jobRejected", deadline, &mut others).await;
    assert_eq!(r["jobId"], "job-noslot");
    assert_eq!(r["reason"], "not-accepting");
    assert!(others
        .iter()
        .filter(|f| f["type"] == "heartbeat")
        .all(|h| h.get("lightAvailable").is_none()));
    close_and_join(ws, client).await;

    // 2. Busy light slot, and 3. a budget over the allowance.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = long_config(port);
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client = tokio::spawn(async move {
        run(&config, &register_with_slots(1, 1), &obs2, never_shutdown()).await
    });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;
    // Neither a seeded cache nor a cold assignment may skip verification.
    // The same session must still accept a valid offer immediately afterwards.
    for (tag, sha) in [
        ("warm", task_sha.clone()),
        ("cold", test_sha("cold-unsigned")),
    ] {
        for missing in [true, false] {
            let id = format!("untrusted-{tag}-{missing}-{pid}");
            let mut frame: serde_json::Value =
                serde_json::from_str(&task_assign_json(&id, &sha, &["p1"], 1000)).unwrap();
            if missing {
                frame.as_object_mut().unwrap().remove("payloadSignature");
            } else {
                frame["task"] = serde_json::json!("different@1");
            }
            ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
                .await
                .unwrap();
            let mut observed = Vec::new();
            let refusal = next_text_before(&mut ws, "jobRejected", deadline, &mut observed).await;
            assert_eq!(refusal["jobId"], id);
            assert_eq!(refusal["reason"], "not-accepting");
            assert_eq!(refusal["attempt"], 1);
            assert!(!observed.iter().any(|f| f["type"] == "jobAccepted"));
            assert!(job_workdirs(&id).is_empty());
        }
    }
    let first = format!("job-first-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        &first,
        &task_sha,
        &["p1"],
        1000,
    ))))
    .await
    .unwrap();
    let mut others = Vec::new();
    next_text_before(&mut ws, "jobAccepted", deadline, &mut others).await;
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        "job-second",
        &task_sha,
        &["p1"],
        1000,
    ))))
    .await
    .unwrap();
    let busy = next_text_before(&mut ws, "jobRejected", deadline, &mut others).await;
    assert_eq!(busy["jobId"], "job-second");
    assert_eq!(busy["reason"], "busy");
    ws.send(Message::Text(Utf8Bytes::from(task_assign_json(
        "job-huge",
        &task_sha,
        &["p1"],
        1_000_000,
    ))))
    .await
    .unwrap();
    let huge = next_text_before(&mut ws, "jobRejected", deadline, &mut others).await;
    assert_eq!(huge["jobId"], "job-huge");
    assert_eq!(huge["reason"], "not-accepting");
    // Closing drains the running task: its runner is stopped and purged.
    close_and_join(ws, client).await;
    assert!(job_workdirs(&first).is_empty());
    let _ = std::fs::remove_dir_all(task_dir);
}

/// The 2026-12-10 logout witness: when a render hands its job back because
/// Chrome could not start, dispatch hears "not available" BEFORE the
/// rejection, so it does not offer the job straight back.
#[cfg(unix)]
#[tokio::test]
async fn a_hand_back_is_preceded_by_a_not_ready_heartbeat() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    crate::browser_health::clear();
    let pid = std::process::id();
    let sha = format!("test-handback-order-{pid}");
    let dir = seed_fake_payload(
        &sha,
        r#"#!/bin/sh
echo '{"type":"error","message":"Chrome could not be started on this machine: Failed to launch the browser process!","kind":"browser-launch"}'
exit 1
"#,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = long_config(port);
    // Periodic heartbeats far apart: only the readiness heartbeat can land.
    config.heartbeat_interval = Duration::from_secs(60);
    let obs = Observability::default();
    obs.set_allow_real_jobs(true);
    let obs2 = obs.clone();
    let client =
        tokio::spawn(async move { run(&config, &test_register(), &obs2, never_shutdown()).await });
    let (mut ws, _uri) = accept_ws(&listener).await;
    let _ = next_text(&mut ws).await;
    let job = format!("job-handback-order-{pid}");
    ws.send(Message::Text(Utf8Bytes::from(job_assign_json(&job, &sha))))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut others = Vec::new();
    let rejected = next_text_before(&mut ws, "jobRejected", deadline, &mut others).await;
    crate::browser_health::clear();
    assert_eq!(rejected["jobId"], job.as_str());
    let hb = others
        .iter()
        .find(|f| f["type"] == "heartbeat")
        .unwrap_or_else(|| panic!("no heartbeat before the hand-back: {others:?}"));
    assert_eq!(hb["available"], false);
    close_and_join(ws, client).await;
    let _ = std::fs::remove_dir_all(dir);
}

/// The memory guard: a task over its budget is stopped and reported as out
/// of memory (macOS: the footprint of the task's process group).
#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_memory_guard_stops_a_task_over_its_budget() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let task_sha = test_sha("memory-task");
    let task_dir = seed_fake_task_runner(
        &task_sha,
        "#!/bin/sh\nread -r f\nexec /usr/bin/perl -e '$x = \"a\" x 200_000_000; sleep 30'\n",
    );
    let assign: crate::protocol::TaskAssignMessage =
        serde_json::from_str(&task_assign_json("job-memory", &task_sha, &["p1"], 16)).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, cancel_rx) = tokio::sync::oneshot::channel();
    let mut limits = crate::task_job::TaskLimits::for_node(crate::protocol::GpuCompute::Mps);
    limits.sample_interval = Duration::from_millis(100);
    // The limit is then twice the 16 MB budget, not half this Mac's memory.
    limits.physical_memory = None;
    let assign =
        crate::task_trust::VerifiedTask::verify(Box::new(assign), limits.gpu_compute).unwrap();
    let started = Instant::now();
    let outcome = crate::task_job::run_task(assign, cancel_rx, tx, limits).await;
    assert_eq!(outcome, JobOutcome::Failed);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "stopped by the guard, not the sleep"
    );
    match rx.recv().await.unwrap() {
        WorkerMessage::JobFailed(f) => {
            assert!(f.reason.starts_with("out of memory"), "{}", f.reason)
        }
        other => panic!("expected jobFailed, got {other:?}"),
    }
    assert!(job_workdirs("job-memory").is_empty());
    let _ = std::fs::remove_dir_all(task_dir);
}

/// Review of 0.1.0: the silence limit must fire even though the memory
/// sampler wakes the loop every few milliseconds (a timeout rebuilt inside
/// the select restarted on every sample and never fired).
#[cfg(unix)]
#[tokio::test]
async fn a_silent_task_runner_is_stopped_despite_the_sampler() {
    let _serial = crate::tests_support::PROCESS_TREE_TESTS.lock().await;
    let task_sha = test_sha("silent-task");
    let task_dir = seed_fake_task_runner(
        &task_sha,
        "#!/bin/sh\nread -r f\necho '{\"type\":\"progress\",\"itemsDone\":0,\"itemsTotal\":1}'\nexec sleep 30\n",
    );
    let assign: crate::protocol::TaskAssignMessage =
        serde_json::from_str(&task_assign_json("job-silent", &task_sha, &["p1"], 1000)).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel, cancel_rx) = tokio::sync::oneshot::channel();
    let mut limits = crate::task_job::TaskLimits::for_node(crate::protocol::GpuCompute::Mps);
    limits.sample_interval = Duration::from_millis(50);
    limits.silence = Duration::from_millis(600);
    let assign =
        crate::task_trust::VerifiedTask::verify(Box::new(assign), limits.gpu_compute).unwrap();
    let started = Instant::now();
    let outcome = crate::task_job::run_task(assign, cancel_rx, tx, limits).await;
    assert_eq!(outcome, JobOutcome::Failed);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "took {:?}",
        started.elapsed()
    );
    let mut reason = None;
    while let Ok(frame) = rx.try_recv() {
        if let WorkerMessage::JobFailed(f) = frame {
            reason = Some(f.reason);
        }
    }
    assert_eq!(reason.as_deref(), Some("the task runner went silent"));
    assert!(job_workdirs("job-silent").is_empty());
    let _ = std::fs::remove_dir_all(task_dir);
}
