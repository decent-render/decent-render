//! MODEL TASKS (decent 0.1.0): run one `taskAssign` in the node's light
//! slot, beside a render.
//!
//! Same rules as a render job (`runner::run_job`), applied to a task runner
//! package that speaks the task runner contract v1
//! (`packages/protocol/src/task-runner.ts`, events in [`crate::task_runner`]):
//!
//! - The runner package and every weights package are content-addressed
//!   downloads, verified against their sha256 before anything is unpacked,
//!   and cached like render payloads (`task-runners/`, `task-weights/`).
//! - The runner starts in a fresh, owner-only working folder with an
//!   allowlisted environment (nothing of the operator's shell, no Chrome or
//!   Remotion variables) in its own process group, and gets the frame on
//!   stdin.
//! - The working folder is purged on every exit path (`WorkDir`).
//! - Stops: dispatch's cancel, the deadline (`budget.maxSeconds`, never more
//!   than the node's own job ceiling), silence, the disk cap, and the
//!   MEMORY GUARD below.
//!
//! MEMORY GUARD. On an 8 GB Mac a task runs beside a render, so its memory
//! is the render's risk. The process's resident memory does not show what a
//! model holds on the GPU (measured on Mac-min-1, 2026-12-10: 0.2 GB
//! resident while the GPU driver held 3.1 GB). macOS's per-process
//! footprint does count it (`proc_pid_rusage` `ri_phys_footprint`, the
//! figure Activity Monitor shows). Every two seconds the node adds up the
//! footprint of every process in the task's process group and stops the
//! task when that is over twice its budget or half the Mac's memory,
//! whichever is more (a runaway), or when the whole
//! Mac has been at critical memory pressure for two samples in a row (the
//! render keeps priority).
//!
//! Why twice, and why the pressure check does the real protecting: the
//! footprint counts compressed memory at its compressed size, so the same
//! task on the same ten photos peaked at 3.45 GB on the 8 GB Mac mini and
//! 6.6 GB on a 128 GB Mac that never compresses (2026-12-10). A limit tight
//! enough to matter on the small Mac stops the task on the big one, where
//! nothing is at risk. Pressure is what hurts a render beside the task.
//!
//! RESULTS. Every item gets exactly one result. When the runner stops early
//! (a fatal `error`, a crash, the deadline, the memory guard) after some
//! items succeeded, those keep their result and the rest are reported as
//! failed with the reason, in one `taskComplete`: a listing does not lose
//! nineteen finished photos to the twentieth. A task with no successful
//! item ends in `jobFailed`, so dispatch can retry the whole job. A
//! canceled task always ends in `jobFailed` (which the loop suppresses).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

use crate::protocol::{
    GpuCompute, JobFailedMessage, JobProgressMessage, TaskAssignMessage, TaskCompleteMessage,
    TaskItemResult, TaskMetrics, WorkerMessage,
};
use crate::purge::WorkDir;
use crate::runner::{ensure_artifact, terminate_child, JobOutcome};
use crate::task_runner::{parse_line, TaskErrorKind, TaskRunnerEvent};

/// The executable every task runner package has at its root.
pub const TASK_RUNNER_EXECUTABLE: &str = "decent-task-runner";
/// The file every weights package has at its root.
pub const WEIGHTS_MARKER: &str = "weights.json";
/// Cache kinds (directories under the node's worker root).
pub const RUNNERS_KIND: &str = "task-runners";
pub const WEIGHTS_KIND: &str = "task-weights";

/// A task runner reports at least once per item. The first item of a fresh
/// runner copy waits for macOS to compile the graphics programs (measured:
/// 29 s on Mac-min-1, 50 s on an M4 Max) and a large photo can take tens of
/// seconds, so the silence limit is longer than a render's.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(300);
/// How often the memory guard and the disk cap sample.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
/// The guard stops a task above this multiple of its budget (see the
/// module docs for why it is generous).
const MEMORY_HEADROOM_NUM: u64 = 2;
const MEMORY_HEADROOM_DEN: u64 = 1;
/// Critical system memory pressure for this many samples in a row stops
/// the task.
const CRITICAL_PRESSURE_SAMPLES: u32 = 2;

/// What bounds one task on this node.
#[derive(Debug, Clone)]
pub struct TaskLimits {
    /// The node's own ceiling; the task's `budget.maxSeconds` may only
    /// shorten it.
    pub wall_clock: Duration,
    pub workdir_cap_bytes: u64,
    pub gpu_compute: GpuCompute,
    /// Sampling period for the memory guard and disk cap (tests shorten it).
    pub sample_interval: Duration,
    /// Installed memory, for the memory guard's limit (`None`: the limit
    /// is twice the budget alone).
    pub physical_memory: Option<u64>,
    /// No stdout line for this long stops the task (tests shorten it).
    pub silence: Duration,
}

impl TaskLimits {
    pub fn for_node(gpu_compute: GpuCompute) -> Self {
        Self {
            wall_clock: crate::runner::max_job_wall_time(),
            workdir_cap_bytes: crate::runner::max_workdir_bytes(),
            gpu_compute,
            sample_interval: SAMPLE_INTERVAL,
            physical_memory: crate::capabilities::physical_memory_bytes(),
            silence: SILENCE_TIMEOUT,
        }
    }
}

/// The cache keys (`kind:sha`) a task uses, for the post-job cache sweep.
pub fn cache_keys_for(assign: &TaskAssignMessage) -> Vec<String> {
    let mut keys = vec![format!("{RUNNERS_KIND}:{}", assign.payload.sha256)];
    keys.extend(
        assign
            .weights
            .iter()
            .map(|w| format!("{WEIGHTS_KIND}:{}", w.sha256)),
    );
    keys
}

/// The memory limit the guard enforces for a budget, in bytes: twice the
/// budget, or half the Mac's memory if that is more (a big Mac's footprint
/// for the same work is larger: see the module docs).
pub fn memory_limit_bytes(budget_mb: u32, physical_bytes: Option<u64>) -> u64 {
    let by_budget = u64::from(budget_mb) * 1024 * 1024 * MEMORY_HEADROOM_NUM / MEMORY_HEADROOM_DEN;
    by_budget.max(physical_bytes.unwrap_or(0) / 2)
}

/// Why a task stopped before its runner said `done`.
#[derive(Debug)]
struct Stopped {
    /// Short, operator- and tenant-safe reason (no paths, no URLs).
    reason: String,
    /// Canceled by dispatch: always `jobFailed`, never partial results.
    canceled: bool,
}

impl Stopped {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            canceled: false,
        }
    }
}

/// What the runner reported before it ended.
#[derive(Debug, Default)]
struct Report {
    /// One result per item id, first report wins.
    items: BTreeMap<String, TaskItemResult>,
    done_wall_ms: Option<u64>,
}

/// Run one task to its end and send its terminal frame (`taskComplete` or
/// `jobFailed`) on `tx`. Never panics on runner misbehaviour; every exit
/// path purges the working folder and stops the process group.
pub(crate) async fn run_task(
    verified: crate::task_trust::VerifiedTask,
    mut cancel_rx: oneshot::Receiver<()>,
    tx: tokio::sync::mpsc::UnboundedSender<WorkerMessage>,
    limits: TaskLimits,
) -> JobOutcome {
    let assign = verified.assignment();
    let started = Instant::now();
    // Held for the task's whole life, released before the terminal frame
    // (same rule as renders: a sleeping Mac stalls the customer's job).
    let keep_awake = crate::keepawake::JobKeepAwake::acquire(&assign.job_id);
    let mut report = Report::default();
    let result = run_task_inner(assign, &mut cancel_rx, &tx, &limits, &mut report).await;
    keep_awake.release_blocking().await;
    let wall_ms = report
        .done_wall_ms
        .unwrap_or_else(|| started.elapsed().as_millis() as u64);
    let frame = terminal_frame(assign, report, result, wall_ms);
    let outcome = match &frame {
        WorkerMessage::TaskComplete(_) => JobOutcome::Complete,
        _ => JobOutcome::Failed,
    };
    let _ = tx.send(frame);
    outcome
}

/// The terminal frame for a task: pure, so the partial-results rule is
/// unit-testable.
fn terminal_frame(
    assign: &TaskAssignMessage,
    report: Report,
    result: Result<(), Stopped>,
    wall_ms: u64,
) -> WorkerMessage {
    let failed = |reason: String| {
        WorkerMessage::JobFailed(JobFailedMessage {
            tenant: assign.tenant.clone(),
            job_id: assign.job_id.clone(),
            attempt: assign.attempt,
            reason,
        })
    };
    if let Err(Stopped {
        canceled: true,
        reason,
    }) = &result
    {
        return failed(reason.clone());
    }
    let missing_reason = match &result {
        Ok(()) => "the runner reported no result for this item".to_string(),
        Err(stopped) => stopped.reason.clone(),
    };
    let mut items_done = 0u64;
    let items: Vec<TaskItemResult> = assign
        .items
        .iter()
        .map(|item| match report.items.get(&item.id) {
            Some(r) => {
                if r.ok {
                    items_done += 1;
                }
                r.clone()
            }
            None => TaskItemResult {
                id: item.id.clone(),
                ok: false,
                error: Some(short(&missing_reason)),
            },
        })
        .collect();
    if items_done == 0 {
        return failed(match result {
            Ok(()) => "no item succeeded".to_string(),
            Err(stopped) => stopped.reason,
        });
    }
    WorkerMessage::TaskComplete(TaskCompleteMessage {
        tenant: assign.tenant.clone(),
        job_id: assign.job_id.clone(),
        attempt: assign.attempt,
        items,
        metrics: TaskMetrics {
            wall_ms: wall_ms.min(crate::protocol::MAX_SAFE_INTEGER),
            items_done,
        },
    })
}

/// At most 500 UTF-16 units, the protocol's bound for an item error.
fn short(s: &str) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        units += c.len_utf16();
        if units > 500 {
            break;
        }
        out.push(c);
    }
    out
}

fn kind_text(kind: TaskErrorKind) -> &'static str {
    match kind {
        TaskErrorKind::BadInput => "bad input",
        TaskErrorKind::OutOfMemory => "out of memory",
        TaskErrorKind::Model => "model error",
        TaskErrorKind::Upload => "upload failed",
        TaskErrorKind::Internal => "runner error",
    }
}

/// The environment a task runner gets: a short allowlist of the parent's
/// (locale, certificates, proxies), then the contract's variables. Nothing
/// else: no tokens, no Chrome or Remotion settings, no Python or PyTorch
/// variables from the operator's shell.
pub(crate) fn task_env(
    parent: impl Iterator<Item = (String, String)>,
    workdir: &Path,
    weights: &[PathBuf],
    gpu: GpuCompute,
    memory_mb: u32,
) -> Vec<(String, String)> {
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "LANG",
        "LANGUAGE",
        "USER",
        "LOGNAME",
        "TZ",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ];
    let mut env: Vec<(String, String)> = parent
        .filter(|(k, _)| EXACT.contains(&k.as_str()) || k.starts_with("LC_"))
        .collect();
    let tmp = workdir.join("tmp");
    let weights = weights
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    env.extend([
        (
            "DECENT_TASK_WORKDIR".to_string(),
            workdir.to_string_lossy().into_owned(),
        ),
        ("DECENT_WEIGHTS_DIRS".to_string(), weights),
        (
            "DECENT_GPU_COMPUTE".to_string(),
            match gpu {
                GpuCompute::Mps => "mps",
                GpuCompute::Cuda => "cuda",
                GpuCompute::None => "none",
            }
            .to_string(),
        ),
        ("DECENT_MEMORY_MB".to_string(), memory_mb.to_string()),
        ("TMPDIR".to_string(), tmp.to_string_lossy().into_owned()),
        // Library caches (model hubs and the like) stay inside the purged
        // folder. macOS's graphics program cache is elsewhere and persists,
        // which is what keeps the second job of a runner version fast.
        (
            "XDG_CACHE_HOME".to_string(),
            tmp.join("cache").to_string_lossy().into_owned(),
        ),
    ]);
    env
}

async fn run_task_inner(
    assign: &TaskAssignMessage,
    cancel_rx: &mut oneshot::Receiver<()>,
    tx: &tokio::sync::mpsc::UnboundedSender<WorkerMessage>,
    limits: &TaskLimits,
    report: &mut Report,
) -> Result<(), Stopped> {
    // Downloads race the cancel: a 250 MB runner on a slow line must not
    // hold a canceled job's slot.
    let fetched = tokio::select! {
        biased;
        _ = &mut *cancel_rx => return Err(Stopped { reason: "Task canceled by dispatch".into(), canceled: true }),
        r = fetch_packages(assign) => r,
    };
    let (runner_dir, weights) = fetched.map_err(|e| {
        tracing::warn!(job_id = %assign.job_id, error = %format!("{e:#}"), "task packages unavailable");
        Stopped::new(format!("task packages unavailable: {}", short_error(&e)))
    })?;
    let runner = runner_dir.join(TASK_RUNNER_EXECUTABLE);

    let workdir = WorkDir::new(&format!("job-{}", assign.job_id))
        .map_err(|e| Stopped::new(format!("working folder: {e}")))?;
    let purged_path = workdir.path().to_path_buf();
    crate::purge::create_private_dir(&purged_path.join("tmp"))
        .map_err(|e| Stopped::new(format!("working folder: {e}")))?;

    let mut input_frame = serde_json::to_value(assign)
        .map_err(|e| Stopped::new(format!("encode taskAssign: {e}")))?;
    if let serde_json::Value::Object(ref mut obj) = input_frame {
        obj.insert(
            "type".into(),
            serde_json::Value::String("taskAssign".into()),
        );
    }
    let mut input = serde_json::to_vec(&input_frame)
        .map_err(|e| Stopped::new(format!("encode taskAssign: {e}")))?;
    input.push(b'\n');

    let mut command = Command::new(&runner);
    command.env_clear();
    for (k, v) in task_env(
        std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        &purged_path,
        &weights,
        limits.gpu_compute,
        assign.budget.memory_mb,
    ) {
        command.env(k, v);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .current_dir(&purged_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| Stopped::new(format!("start the task runner: {e}")))?;

    let pgid = child.id();
    let result = drive(
        assign,
        &mut child,
        input,
        cancel_rx,
        tx,
        limits,
        report,
        &purged_path,
    )
    .await;
    if result.is_err() {
        terminate_child(&mut child, None).await;
    }
    // The leader is gone either way; its group may still hold a helper it
    // started (the SOG converter). Stop whatever is left before the purge.
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        kill_leftover_group(pgid);
    }
    drop(workdir);
    tracing::info!(job_id = %assign.job_id, purged = !purged_path.exists(), "task ended and working folder purged");
    result
}

fn short_error(e: &anyhow::Error) -> String {
    // The outermost context only: inner errors can carry presigned URLs.
    short(&e.to_string())
}

/// Download (or find cached) the runner package and every weights package.
async fn fetch_packages(assign: &TaskAssignMessage) -> anyhow::Result<(PathBuf, Vec<PathBuf>)> {
    let runner_dir = ensure_artifact(
        RUNNERS_KIND,
        &assign.payload.sha256,
        &assign.payload.get_url,
        TASK_RUNNER_EXECUTABLE,
    )
    .await
    .context("runner package")?;
    let mut weights = Vec::with_capacity(assign.weights.len());
    for w in &assign.weights {
        weights.push(
            ensure_artifact(WEIGHTS_KIND, &w.sha256, &w.get_url, WEIGHTS_MARKER)
                .await
                .context("weights package")?,
        );
    }
    Ok((runner_dir, weights))
}

#[cfg(unix)]
fn kill_leftover_group(pgid: u32) {
    // Called right after the leader was reaped. The group id stays ours
    // while any member lives; when none does, killpg finds nothing (ESRCH).
    // Reuse of the id by a stranger's new group inside that instant is not
    // a practical risk (macOS hands out pids in sequence).
    if pgid != 0 && pgid != std::process::id() {
        // SAFETY: plain syscall on a checked, non-self group id.
        unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    assign: &TaskAssignMessage,
    child: &mut Child,
    input: Vec<u8>,
    cancel_rx: &mut oneshot::Receiver<()>,
    tx: &tokio::sync::mpsc::UnboundedSender<WorkerMessage>,
    limits: &TaskLimits,
    report: &mut Report,
    workdir: &Path,
) -> Result<(), Stopped> {
    let pgid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        // A runner that exits before reading is reported by its own exit,
        // not by the broken pipe (same rule as renders).
        if let Err(e) = stdin.write_all(&input).await {
            tracing::warn!(job_id = %assign.job_id, error = %e, "writing taskAssign to the runner failed");
        }
        drop(stdin);
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Stopped::new("runner stdout missing"))?;
    let mut lines = BufReader::new(stdout).lines();

    let budget = Duration::from_secs(u64::from(assign.budget.max_seconds));
    let deadline_after = budget.min(limits.wall_clock);
    let deadline = tokio::time::sleep(deadline_after);
    tokio::pin!(deadline);
    // One silence timer, reset only when a line arrives (a timeout built
    // inside the select would restart with every sample and never fire).
    let silence = tokio::time::sleep(limits.silence);
    tokio::pin!(silence);
    let mut sampler = tokio::time::interval(limits.sample_interval);
    sampler.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let memory_limit = memory_limit_bytes(assign.budget.memory_mb, limits.physical_memory);
    let mut critical_samples = 0u32;
    let mut peak_bytes = 0u64;
    let mut ignored_lines = 0u64;

    loop {
        tokio::select! {
            _ = &mut *cancel_rx => {
                return Err(Stopped { reason: "Task canceled by dispatch".into(), canceled: true });
            }
            _ = &mut deadline => {
                return Err(Stopped::new(format!(
                    "the task exceeded its {:.0} s time limit",
                    deadline_after.as_secs_f64()
                )));
            }
            _ = sampler.tick() => {
                let root = workdir.to_path_buf();
                let (footprint, pressure, disk) = tokio::task::spawn_blocking(move || {
                    (
                        pgid.and_then(group_footprint_bytes),
                        system_memory_pressure(),
                        crate::runner::workdir_bytes(&root),
                    )
                })
                .await
                .unwrap_or((None, None, 0));
                if let Some(bytes) = footprint {
                    peak_bytes = peak_bytes.max(bytes);
                    if bytes > memory_limit {
                        tracing::warn!(job_id = %assign.job_id, bytes, limit = memory_limit, "task over its memory budget");
                        return Err(Stopped::new(format!(
                            "out of memory: the task used {} MB, over this Mac's {} MB limit for it (budget {} MB)",
                            bytes / (1024 * 1024),
                            memory_limit / (1024 * 1024),
                            assign.budget.memory_mb
                        )));
                    }
                }
                critical_samples = match pressure {
                    Some(MemoryPressure::Critical) => critical_samples + 1,
                    _ => 0,
                };
                if critical_samples >= CRITICAL_PRESSURE_SAMPLES {
                    tracing::warn!(job_id = %assign.job_id, "critical memory pressure; stopping the task");
                    return Err(Stopped::new(
                        "out of memory: the Mac ran critically short of memory, so the task was stopped",
                    ));
                }
                if disk > limits.workdir_cap_bytes {
                    return Err(Stopped::new(format!(
                        "the task's working folder exceeded the {} byte disk cap",
                        limits.workdir_cap_bytes
                    )));
                }
            }
            _ = &mut silence => {
                return Err(Stopped::new("the task runner went silent"));
            }
            line = lines.next_line() => {
                silence.as_mut().reset(tokio::time::Instant::now() + limits.silence);
                let line = match line {
                    Err(_) => return Err(Stopped::new("reading the task runner's output failed")),
                    Ok(None) => break,
                    Ok(Some(line)) => line,
                };
                let Some(event) = parse_line(&line) else {
                    ignored_lines += 1;
                    continue;
                };
                match event {
                    TaskRunnerEvent::Progress { items_done, items_total } => {
                        let total = assign.items.len() as u64;
                        let done = items_done.min(total);
                        let _ = items_total;
                        let _ = tx.send(WorkerMessage::JobProgress(JobProgressMessage {
                            tenant: assign.tenant.clone(),
                            job_id: assign.job_id.clone(),
                            attempt: assign.attempt,
                            progress: done as f64 / total as f64,
                            elapsed_ms: None,
                            frames_so_far: None,
                            items_so_far: Some(done),
                        }));
                    }
                    TaskRunnerEvent::Item { id, ok, error, .. } => {
                        if !assign.items.iter().any(|i| i.id == id) {
                            tracing::warn!(job_id = %assign.job_id, item = %id, "ignoring a result for an item this task does not have");
                        } else if report.items.contains_key(&id) {
                            tracing::warn!(job_id = %assign.job_id, item = %id, "ignoring a second result for one item");
                        } else {
                            let error = if ok { None } else { Some(error.unwrap_or_else(|| "failed".into())) };
                            report.items.insert(id.clone(), TaskItemResult { id, ok, error });
                        }
                    }
                    TaskRunnerEvent::Done { wall_ms } => {
                        report.done_wall_ms = Some(wall_ms);
                    }
                    TaskRunnerEvent::Error { kind, message } => {
                        return Err(Stopped::new(format!("{}: {}", kind_text(kind), short(&message))));
                    }
                }
            }
        }
    }
    if ignored_lines > 0 {
        tracing::info!(job_id = %assign.job_id, ignored_lines, "task runner wrote lines outside the contract");
    }
    tracing::info!(job_id = %assign.job_id, peak_mb = peak_bytes / (1024 * 1024), "task runner stdout closed");
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .map_err(|_| Stopped::new("the task runner did not exit after closing its output"))?
        .map_err(|e| Stopped::new(format!("waiting for the task runner: {e}")))?;
    if !status.success() {
        return Err(Stopped::new(format!(
            "the task runner exited with {status}"
        )));
    }
    if report.done_wall_ms.is_none() {
        return Err(Stopped::new("the task runner exited without saying done"));
    }
    Ok(())
}

/// macOS memory pressure, as the kernel reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryPressure {
    Normal,
    Warning,
    Critical,
}

#[cfg(target_os = "macos")]
fn system_memory_pressure() -> Option<MemoryPressure> {
    let mut level: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let name = c"kern.memorystatus_vm_pressure_level";
    // SAFETY: a valid NUL-terminated name, an int-sized out buffer and its
    // size; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut level as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    Some(match level {
        4 => MemoryPressure::Critical,
        2 => MemoryPressure::Warning,
        _ => MemoryPressure::Normal,
    })
}

#[cfg(not(target_os = "macos"))]
fn system_memory_pressure() -> Option<MemoryPressure> {
    None
}

/// Sum of the macOS footprint (resident plus compressed plus GPU memory the
/// process owns) of every process in group `pgid`. `None` when the group
/// cannot be read (it has exited, or not macOS).
#[cfg(target_os = "macos")]
pub(crate) fn group_footprint_bytes(pgid: u32) -> Option<u64> {
    const PROC_PGRP_ONLY: u32 = 2;
    let mut pids = vec![0 as libc::c_int; 512];
    // SAFETY: the buffer and its byte size match; the kernel writes at most
    // that many bytes and returns how many it wrote.
    let written = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            pgid,
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int,
        )
    };
    if written <= 0 {
        return None;
    }
    let count = written as usize / std::mem::size_of::<libc::c_int>();
    let mut total = 0u64;
    let mut seen = false;
    for &pid in &pids[..count.min(pids.len())] {
        if pid <= 0 {
            continue;
        }
        // SAFETY: rusage_info_v2 is plain data; flavor V2 fills exactly it.
        let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V2,
                (&mut info as *mut libc::rusage_info_v2).cast(),
            )
        };
        if rc == 0 {
            total += info.ri_phys_footprint;
            seen = true;
        }
    }
    seen.then_some(total)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn group_footprint_bytes(_pgid: u32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{PinnedArtifact, TaskBudget, TaskItem, TaskSlot};

    fn assign(ids: &[&str]) -> TaskAssignMessage {
        TaskAssignMessage {
            tenant: "kommerz".into(),
            job_id: "task-1".into(),
            payload_signature: None,
            attempt: Some(1),
            task: "photo-splat-layers@1".into(),
            slot: TaskSlot::Light,
            payload: PinnedArtifact {
                sha256: "a".repeat(64),
                get_url: "https://r2.example/runner".into(),
            },
            weights: vec![],
            items: ids
                .iter()
                .map(|id| TaskItem {
                    id: id.to_string(),
                    input_get_url: "https://store.example/in".into(),
                    output_put_urls: BTreeMap::from([(
                        "scene.sog".to_string(),
                        "https://store.example/out".to_string(),
                    )]),
                })
                .collect(),
            params: None,
            budget: TaskBudget {
                memory_mb: 4000,
                max_seconds: 600,
            },
            purge_after: serde_json::from_str("true").unwrap(),
        }
    }

    fn ok(id: &str) -> (String, TaskItemResult) {
        (
            id.to_string(),
            TaskItemResult {
                id: id.into(),
                ok: true,
                error: None,
            },
        )
    }

    #[test]
    fn a_finished_task_reports_every_item_in_order() {
        let a = assign(&["p1", "p2"]);
        let report = Report {
            items: BTreeMap::from([ok("p2"), ok("p1")]),
            done_wall_ms: Some(10),
        };
        let WorkerMessage::TaskComplete(c) = terminal_frame(&a, report, Ok(()), 10) else {
            panic!("expected taskComplete");
        };
        assert_eq!(
            c.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["p1", "p2"]
        );
        assert_eq!(c.metrics.items_done, 2);
        assert_eq!(c.metrics.wall_ms, 10);
        // The frame survives the protocol's own validation.
        let wire = serde_json::to_string(&c).unwrap();
        serde_json::from_str::<TaskCompleteMessage>(&wire).unwrap();
    }

    #[test]
    fn a_task_stopped_after_some_items_keeps_them_and_fails_the_rest() {
        let a = assign(&["p1", "p2", "p3"]);
        let report = Report {
            items: BTreeMap::from([ok("p1")]),
            done_wall_ms: None,
        };
        let stopped =
            Stopped::new("out of memory: the task used 9000 MB, over twice its 4000 MB budget");
        let WorkerMessage::TaskComplete(c) = terminal_frame(&a, report, Err(stopped), 99) else {
            panic!("expected taskComplete");
        };
        assert!(c.items[0].ok);
        assert!(!c.items[1].ok && !c.items[2].ok);
        assert!(c.items[2]
            .error
            .as_deref()
            .unwrap()
            .starts_with("out of memory"));
        assert_eq!(c.metrics.items_done, 1);
    }

    #[test]
    fn a_task_with_no_successful_item_fails_the_job() {
        let a = assign(&["p1"]);
        let report = Report {
            items: BTreeMap::from([(
                "p1".to_string(),
                TaskItemResult {
                    id: "p1".into(),
                    ok: false,
                    error: Some("bad photo".into()),
                },
            )]),
            done_wall_ms: Some(5),
        };
        assert!(matches!(
            terminal_frame(&a, report, Ok(()), 5),
            WorkerMessage::JobFailed(f) if f.reason == "no item succeeded"
        ));
    }

    #[test]
    fn a_canceled_task_never_reports_partial_results() {
        let a = assign(&["p1", "p2"]);
        let report = Report {
            items: BTreeMap::from([ok("p1")]),
            done_wall_ms: None,
        };
        let stopped = Stopped {
            reason: "Task canceled by dispatch".into(),
            canceled: true,
        };
        assert!(matches!(
            terminal_frame(&a, report, Err(stopped), 1),
            WorkerMessage::JobFailed(_)
        ));
    }

    #[test]
    fn the_task_environment_is_the_contract_and_nothing_of_the_shell() {
        let parent = [
            ("PATH", "/usr/bin"),
            ("LC_ALL", "C"),
            ("WORKER_TOKEN", "secret"),
            ("PYTHONPATH", "/evil"),
            ("PYTORCH_ENABLE_MPS_FALLBACK", "1"),
            ("DECENT_GPU", "0"),
            ("REMOTION_X", "1"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let env = task_env(
            parent.into_iter(),
            Path::new("/w"),
            &[PathBuf::from("/c/a"), PathBuf::from("/c/b")],
            GpuCompute::Mps,
            4000,
        );
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("LC_ALL"), Some("C"));
        for gone in [
            "WORKER_TOKEN",
            "PYTHONPATH",
            "PYTORCH_ENABLE_MPS_FALLBACK",
            "DECENT_GPU",
            "REMOTION_X",
        ] {
            assert_eq!(get(gone), None, "{gone} must not reach a task");
        }
        assert_eq!(get("DECENT_TASK_WORKDIR"), Some("/w"));
        assert_eq!(get("DECENT_WEIGHTS_DIRS"), Some("/c/a:/c/b"));
        assert_eq!(get("DECENT_GPU_COMPUTE"), Some("mps"));
        assert_eq!(get("DECENT_MEMORY_MB"), Some("4000"));
        assert_eq!(get("TMPDIR"), Some("/w/tmp"));
    }

    #[test]
    fn the_memory_limit_is_twice_the_budget_or_half_the_mac() {
        let gb = 1024 * 1024 * 1024u64;
        assert_eq!(memory_limit_bytes(4000, Some(8 * gb)), 8000 * 1024 * 1024);
        assert_eq!(memory_limit_bytes(4000, Some(128 * gb)), 64 * gb);
        assert_eq!(memory_limit_bytes(4000, None), 8000 * 1024 * 1024);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_footprint_of_our_own_group_is_readable() {
        // SAFETY: getpgrp has no preconditions.
        let pgid = unsafe { libc::getpgrp() } as u32;
        let bytes = group_footprint_bytes(pgid).expect("own group readable");
        assert!(bytes > 1024 * 1024, "{bytes}");
        assert!(system_memory_pressure().is_some());
    }

    #[test]
    fn cache_keys_cover_the_runner_and_every_weights_package() {
        let mut a = assign(&["p1"]);
        a.weights = vec![PinnedArtifact {
            sha256: "b".repeat(64),
            get_url: "https://r2.example/w".into(),
        }];
        assert_eq!(
            cache_keys_for(&a),
            [
                format!("task-runners:{}", "a".repeat(64)),
                format!("task-weights:{}", "b".repeat(64))
            ]
        );
    }
}

/// END TO END with a real task runner package, through this module exactly
/// as the node runs it (cache, environment, process group, memory guard,
/// purge), against a local file server. Not part of the normal suite: it
/// needs the unpacked package, its weights and public test photos.
///
/// ```text
/// DECENT_E2E_RUNNER=<unpacked runner> DECENT_E2E_WEIGHTS=<w1>:<w2> \
/// DECENT_E2E_PHOTOS=<public photos> DECENT_E2E_MEMORY_MB=4000 \
///   cargo test -p supervisor-core real_task_runner -- --ignored --nocapture
/// ```
#[cfg(all(test, unix))]
mod e2e {
    use super::*;
    use crate::protocol::{PinnedArtifact, TaskBudget, TaskItem, TaskSlot};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;

    type Uploads = Arc<Mutex<Vec<(String, usize)>>>;

    async fn serve(photos: PathBuf, uploads: Uploads) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let photos = photos.clone();
                let uploads = uploads.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 65536];
                    let head_end = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let mut parts = head.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    let mut body = buf[head_end..].to_vec();
                    while body.len() < len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    let reply = if method == "GET" {
                        let name = path.trim_start_matches("/in/");
                        match std::fs::read(photos.join(name)) {
                            Ok(bytes) => {
                                let mut r = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", bytes.len()).into_bytes();
                                r.extend(bytes);
                                r
                            }
                            Err(_) => b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_vec(),
                        }
                    } else {
                        uploads.lock().unwrap().push((path.clone(), body.len()));
                        b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    };
                    let _ = sock.write_all(&reply).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        port
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a real task runner package; see the module docs"]
    async fn real_task_runner_through_the_node() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let runner = PathBuf::from(env("DECENT_E2E_RUNNER"));
        let weights: Vec<PathBuf> = env("DECENT_E2E_WEIGHTS")
            .split(':')
            .map(PathBuf::from)
            .collect();
        let photos = PathBuf::from(env("DECENT_E2E_PHOTOS"));
        let memory_mb: u32 = std::env::var("DECENT_E2E_MEMORY_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4000);

        // A worker root whose cache already holds the packages (symlinks),
        // so ensure_artifact takes the cache path a second job would take.
        let root = std::env::temp_dir().join(format!("decent-e2e-root-{}", std::process::id()));
        crate::runner::set_worker_root_for_tests(root.clone());
        let sha = |i: usize| format!("{:064x}", 0xe2e0 + i);
        std::fs::create_dir_all(root.join(RUNNERS_KIND)).unwrap();
        std::fs::create_dir_all(root.join(WEIGHTS_KIND)).unwrap();
        std::os::unix::fs::symlink(&runner, root.join(RUNNERS_KIND).join(sha(0))).unwrap();
        for (i, w) in weights.iter().enumerate() {
            std::os::unix::fs::symlink(w, root.join(WEIGHTS_KIND).join(sha(i + 1))).unwrap();
        }

        let uploads: Uploads = Arc::default();
        let port = serve(photos.clone(), uploads.clone()).await;
        let mut names: Vec<String> = std::fs::read_dir(&photos)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        let items: Vec<TaskItem> = names
            .iter()
            .enumerate()
            .map(|(i, name)| TaskItem {
                id: format!("p{i}"),
                input_get_url: format!("http://127.0.0.1:{port}/in/{name}"),
                output_put_urls: BTreeMap::from([
                    (
                        "scene.sog".to_string(),
                        format!("http://127.0.0.1:{port}/out/p{i}/scene.sog"),
                    ),
                    (
                        "meta.json".to_string(),
                        format!("http://127.0.0.1:{port}/out/p{i}/meta.json"),
                    ),
                ]),
            })
            .collect();
        let assign = TaskAssignMessage {
            tenant: "kommerz".into(),
            job_id: format!("e2e-{}", std::process::id()),
            payload_signature: None,
            attempt: Some(1),
            task: "photo-splat-layers@1".into(),
            slot: TaskSlot::Light,
            payload: PinnedArtifact {
                sha256: sha(0),
                get_url: "http://127.0.0.1:9/never".into(),
            },
            weights: (0..weights.len())
                .map(|i| PinnedArtifact {
                    sha256: sha(i + 1),
                    get_url: "http://127.0.0.1:9/never".into(),
                })
                .collect(),
            items,
            params: None,
            budget: TaskBudget {
                memory_mb,
                max_seconds: 1800,
            },
            purge_after: serde_json::from_str("true").unwrap(),
        };
        let n = assign.items.len();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = oneshot::channel();
        let started = Instant::now();
        let signed = crate::task_trust::fixtures::sign(assign);
        let verified =
            crate::task_trust::VerifiedTask::verify(Box::new(signed), GpuCompute::Mps).unwrap();
        let outcome = run_task(
            verified,
            cancel_rx,
            tx,
            TaskLimits::for_node(GpuCompute::Mps),
        )
        .await;
        let mut progress = Vec::new();
        let mut terminal = None;
        while let Ok(frame) = rx.try_recv() {
            match frame {
                WorkerMessage::JobProgress(p) => progress.push(p.items_so_far),
                other => terminal = Some(other),
            }
        }
        eprintln!(
            "outcome {outcome:?} in {:.1} s, progress {progress:?}",
            started.elapsed().as_secs_f64()
        );
        eprintln!("terminal {terminal:?}");
        let uploads = uploads.lock().unwrap().clone();
        eprintln!(
            "{} uploads, {} bytes",
            uploads.len(),
            uploads.iter().map(|u| u.1).sum::<usize>()
        );
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(outcome, JobOutcome::Complete);
        let Some(WorkerMessage::TaskComplete(c)) = terminal else {
            panic!("no taskComplete")
        };
        assert_eq!(
            c.metrics.items_done as usize, n,
            "every photo succeeded: {:?}",
            c.items
        );
        assert_eq!(uploads.len(), 2 * n);
    }
}
