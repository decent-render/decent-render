//! Render farm dispatch wire protocol, protocol version 2.
//!
//! Rust mirror of driffs `src/lib/render-farm/protocol.ts` — the
//! transport-agnostic message contract between the dispatch service and a
//! worker. The worker opens ONE outbound WebSocket to the platform; jobs are
//! pushed down, heartbeats ride the same connection (GitHub-Actions-runner
//! pattern — works behind any NAT, no public worker addresses).
//!
//! Field names are camelCase on the wire; messages are discriminated by the
//! `type` field. Every message carries `tenant` — driffs is tenant #1, but the
//! protocol is platform-agnostic by construction.

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Must match the dispatch's `PROTOCOL_VERSION` (protocol.ts).
pub const PROTOCOL_VERSION: u32 = 2;

/// `register.protocolVersion` is pinned, not ranged: this crate speaks exactly
/// [`PROTOCOL_VERSION`], and a frame announcing any other version fails to
/// parse instead of being treated as v2. The TS side pins with
/// `z.literal(PROTOCOL_VERSION)`; the `reject` fixtures hold both to it.
fn pinned_protocol_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let v = u32::deserialize(deserializer)?;
    if v == PROTOCOL_VERSION {
        Ok(v)
    } else {
        Err(D::Error::custom(format!(
            "unsupported protocolVersion {v}; this node speaks {PROTOCOL_VERSION}"
        )))
    }
}

/// `jobProgress.progress` is a fraction in `[0, 1]` (TS: `.min(0).max(1)`).
/// Anything else is a runner bug, and a bug should fail to parse rather than
/// travel the wire as a number. Also reused for the runner-stdout contract's
/// `progress` event (runner.rs RunnerEvent) — same bound, same rationale:
/// dispatch's schema refuses out-of-range progress, so it must not leave the
/// supervisor in the first place.
pub(crate) fn unit_interval<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let v = f64::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err(D::Error::custom(format!(
            "progress must be in [0, 1], got {v}"
        )))
    }
}

/// A 1-based attempt number. Zero can match no assignment, so a receipt
/// carrying it could never be bound — refuse it at the boundary rather than
/// let it travel as a value that silently fails every comparison later.
/// Mirrors `z.number().int().positive()` in runner-stdout-schema.ts.
pub(crate) fn positive_attempt<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let v = u32::deserialize(deserializer)?;
    if v > 0 {
        Ok(v)
    } else {
        Err(D::Error::custom("attempt must be >= 1"))
    }
}

/// Bounds shared with TS (`packages/protocol/src/limits.ts`), so both sides
/// refuse the same frames.
pub const MAX_SLOTS: u32 = 16;
pub const MAX_BUSY: u32 = 1000;
pub const MAX_TASK_ITEMS: u64 = 200;
pub const MAX_URL_LENGTH: usize = 4096;
pub const MAX_ID_LENGTH: usize = 128;
/// The largest integer a JavaScript number holds exactly (TS `z.int()`).
pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// An optional field that is absent (via `default`) or a value: `null` is
/// refused, as zod refuses it.
pub(crate) fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `attempt` on the 0.1.0 frames: absent, or a positive integer (null and 0
/// refused, as in TS).
pub(crate) fn present_positive_attempt<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<u32>, D::Error> {
    positive_attempt(d).map(Some)
}

/// String length as JavaScript counts it (UTF-16 code units), so a length
/// bound means the same on both sides.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Item ids and output names: lowercase, start with a letter or digit, then
/// `a-z 0-9 . _ -`, 1 to 64 characters. Never `.` or `..`, and two names
/// never collide on a case-insensitive disk.
pub(crate) fn is_plain_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    (1..=64).contains(&s.len())
        && matches!(bytes.next(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// A non-empty key. An empty string cannot be compared against the
/// assignment's output_key in any meaningful way.
/// Mirrors `z.string().min(1)` in runner-stdout-schema.ts.
pub(crate) fn non_empty_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    let v = String::deserialize(deserializer)?;
    if v.is_empty() {
        Err(D::Error::custom("must not be empty"))
    } else {
        Ok(v)
    }
}

// ── Worker → server ─────────────────────────────────────────────────────────

/// Who operates this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    /// Company-run infrastructure (the platform's own fleet).
    Company,
    /// Third-party community operator.
    Community,
}

/// What this node can render.
///
/// A statement about HARDWARE, not about willingness. `gpu` used to be wired to
/// the operator's "accept real jobs" toggle, which meant a Raspberry-class node
/// with the switch on advertised itself as GPU-capable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// Can this node render the GPU path (`chromiumOptions: {gl: 'angle'}`)?
    pub gpu: bool,
    /// How many jobs this node will run at once.
    ///
    /// Optional so frames from supervisors predating this field still parse;
    /// dispatch treats `None` as 1, which is what it always assumed anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_jobs: Option<u32>,
    /// `std::env::consts::OS` — "macos", "linux".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// `std::env::consts::ARCH` — "aarch64", "x86_64".
    ///
    /// Reported so dispatch can stop handing a darwin-arm64 payload to a Linux
    /// box once the platform matrix lands. Nothing consumes it for routing yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// How many jobs of each class this node runs at once (0.1.0). Absent
    /// (older nodes) = `{render: max_concurrent_jobs or 1, light: 0}`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub slots: Option<Slots>,
    /// Graphics compute model tasks can use (0.1.0), probed, not assumed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub gpu_compute: Option<GpuCompute>,
}

/// Job slots per class (0.1.0): at most `render` renders (`jobAssign`) and
/// at most `light` model tasks (`taskAssign`) at once; the classes never
/// borrow each other's slots. At least one slot in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SlotCounts")]
pub struct Slots {
    pub render: u32,
    pub light: u32,
}

/// Slot counts per class: the shape of `heartbeat.busy` (zero in both is
/// normal; at most 1000 each) and the unchecked input of [`Slots`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "RawSlotCounts")]
pub struct SlotCounts {
    pub render: u32,
    pub light: u32,
}

#[derive(Deserialize)]
struct RawSlotCounts {
    render: u32,
    light: u32,
}

impl TryFrom<RawSlotCounts> for SlotCounts {
    type Error = &'static str;
    fn try_from(c: RawSlotCounts) -> Result<Self, Self::Error> {
        if c.render > MAX_BUSY || c.light > MAX_BUSY {
            return Err("slot counts are at most 1000");
        }
        Ok(Self {
            render: c.render,
            light: c.light,
        })
    }
}

impl TryFrom<SlotCounts> for Slots {
    type Error = &'static str;
    fn try_from(c: SlotCounts) -> Result<Self, Self::Error> {
        if c.render > MAX_SLOTS || c.light > MAX_SLOTS {
            return Err("at most 16 slots per class");
        }
        if c.render + c.light == 0 {
            return Err("a node takes at least one job class (slots must sum to at least 1)");
        }
        Ok(Self {
            render: c.render,
            light: c.light,
        })
    }
}

/// `capabilities.gpuCompute`. Closed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuCompute {
    /// Apple Metal (Apple silicon).
    Mps,
    /// NVIDIA CUDA.
    Cuda,
    None,
}

/// First message after connect — the worker introduces itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterMessage {
    pub tenant: String,
    #[serde(deserialize_with = "pinned_protocol_version")]
    pub protocol_version: u32,
    pub operator: Option<String>,
    pub platform: Platform,
    pub chip: String,
    pub ram_gb: u32,
    pub supervisor_version: String,
    pub payload_version: String,
    pub capabilities: Capabilities,
    /// Why the node was away before this register, when the node knows
    /// (2026-12-08). `sleep` = the Mac was asleep: its wall clock moved
    /// further than its monotonic clock while disconnected. Lets the
    /// dashboard say "offline (Mac slept)". Additive-optional, no version
    /// bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_offline_reason: Option<OfflineReason>,
    /// When the Mac came back from a crash (macOS kernel panic) before this
    /// node started: its boot time, unix ms (2026-12-09). Read from macOS's
    /// own panic reports. A new field, not a new `OfflineReason` value, so
    /// dispatches with the closed enum keep accepting the register.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "positive_millis"
    )]
    pub restarted_after_crash_at: Option<u64>,
}

/// The largest time a JavaScript `Date` can hold (ms); dispatch stores it as one.
pub const MAX_DATE_MILLIS: u64 = 8_640_000_000_000_000;

/// `restartedAfterCrashAt`: present means a positive integer (zod: int,
/// positive); absent = None (via `default`).
fn positive_millis<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = u64::deserialize(d)?;
    if v == 0 || v > MAX_DATE_MILLIS {
        return Err(serde::de::Error::custom(
            "restartedAfterCrashAt must be a positive time no later than 8.64e15 ms",
        ));
    }
    Ok(Some(v))
}

/// `register.lastOfflineReason`. Closed set; an unknown value is a parse
/// error on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfflineReason {
    Sleep,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeartbeatMessage {
    pub tenant: String,
    pub current_job_count: u32,
    /// The operator's LOCAL availability switch (TUI / `decent`), 2026-12-08.
    /// `false` = paused here: dispatch must not assign. Absent = available
    /// (old nodes). Dispatch owns its own switch (the dashboard) and sends
    /// it on `ping.available`; the node takes jobs only when both are on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
    /// Why the node takes no jobs right now (2026-12-09), sent with
    /// `available: false` when the node knows. Closed set.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_not_ready_reason"
    )]
    pub not_ready_reason: Option<NotReadyReason>,
    /// Busy slots per class (0.1.0). Optional; older nodes send only
    /// `current_job_count`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub busy: Option<SlotCounts>,
    /// Whether the node takes LIGHT tasks right now (0.1.0). `available`
    /// keeps its meaning for renders; a Mac whose Chrome cannot start can
    /// still run model tasks. Absent = no light slot. Present means a
    /// boolean (null is refused, as in TS).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_bool"
    )]
    pub light_available: Option<bool>,
}

fn present_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

/// `heartbeat.notReadyReason`. Closed set; an unknown value (or null) is a
/// parse error on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotReadyReason {
    /// The operator's local switch is off.
    PausedHere,
    /// Nobody is logged in to the Mac's desktop, so Chrome cannot start.
    NobodyLoggedIn,
    /// Chrome failed to start for another reason.
    ChromeCannotStart,
    /// The node is running its render self-test.
    Checking,
}

fn present_not_ready_reason<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<NotReadyReason>, D::Error> {
    NotReadyReason::deserialize(d).map(Some)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobAcceptedMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobProgressMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// Render progress in `[0, 1]`.
    #[serde(deserialize_with = "unit_interval")]
    pub progress: f64,
    /// ACCRUED-COST PROTOCOL (F2) — RAW MEASUREMENTS, never money.
    ///
    /// Integer ms since render start. A new runner reports how long it has
    /// been rendering and how many frames it has finished; DISPATCH prices
    /// those with its own rate card to persist mid-flight accrued cost.
    /// The runner cannot price its own work — pricing is the platform's private
    /// concern and lives nowhere in this crate. Optional so every node
    /// predating these fields stays a fully functional v2 peer (no
    /// `PROTOCOL_VERSION` bump: the pin is a register-time gate that would
    /// orphan every existing node).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Integer frames finished so far (derived progress × duration). Same
    /// contract as [`Self::elapsed_ms`]: raw measurement, integer ≥ 0,
    /// optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_so_far: Option<u64>,
    /// For a task job (0.1.0): items finished so far. Raw count, optional,
    /// at most 200.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "items_count"
    )]
    pub items_so_far: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMetrics {
    /// Wall-clock render time on the worker, milliseconds.
    pub wall_ms: u64,
    pub frames: u64,
    /// Finished output size in bytes. Reported by the runner in its `done`
    /// event; dispatch persists it on the job row so the UI shows size without
    /// a second round-trip. `None` when the runner didn't report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_size_in_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCompleteMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    /// R2 key the worker uploaded the finished output to (via presigned PUT).
    pub output_key: String,
    pub metrics: JobMetrics,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobFailedMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    pub reason: String,
}

/// Why a worker declined an assignment it never started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RejectReason {
    /// The operator has not opted in to executing real jobs.
    NotAccepting,
    /// A job is already in flight on this node.
    Busy,
}

/// CANCEL-ACK WITNESS (F4) — the node→dispatch acknowledgement of a
/// dispatch-initiated cancel, emitted in `connection.rs` at the point where
/// the terminal frame is suppressed, i.e. AFTER the job task (teardown +
/// purge) is joined — never on cancel-frame receipt ("cancel accepted" is
/// not "job stopped", FARM-1 §1-C).
///
/// `attempt` is REQUIRED — the provenance key. Dispatch persists it beside
/// the ack timestamp and its write predicate is idempotent by
/// (job_id, attempt); a requeued job can never inherit an earlier attempt's
/// ack. A lease assigned without an attempt is acked as attempt 1, matching
/// what dispatch's `assignmentAttempt` already assumes.
///
/// `teardown_ms` is the witness measurement: integer ms from cancel receipt
/// to process-tree dead + purge done. Optional (int ≥ 0 on the wire; a
/// negative value fails to parse on both sides — `u64` here, the reject
/// fixture pins the TS side).
///
/// Additive frame, [`PROTOCOL_VERSION`] stays 2: an old dispatch ignores an
/// unknown `type` (its inbound-frames policy), an old node never sends this.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCanceledAckMessage {
    pub tenant: String,
    pub job_id: String,
    /// REQUIRED (unlike the terminal frames' optional lease attempt).
    pub attempt: u32,
    /// Integer ms from cancel receipt to process tree dead + purge done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teardown_ms: Option<u64>,
}

/// A job was declined **without being started** — distinct from
/// [`JobFailedMessage`], which reports a render that ran and failed.
///
/// Dispatch should requeue immediately without counting an attempt: nothing was
/// consumed and no work was lost. Before this existed, a refusing node stayed
/// silent and dispatch hard-failed the job after `max(10min, expected × 20)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRejectedMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    pub reason: RejectReason,
}

/// One item's result in [`TaskCompleteMessage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskItemResult {
    #[serde(deserialize_with = "plain_name")]
    pub id: String,
    pub ok: bool,
    /// Short reason when `ok` is false (at most 500 characters).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "short_error"
    )]
    pub error: Option<String>,
}

fn short_error<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v = String::deserialize(d)?;
    if js_len(&v) > 500 {
        return Err(DeError::custom("error is at most 500 characters"));
    }
    Ok(Some(v))
}

/// An item count: absent, or 0 to 200.
fn items_count<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = u64::deserialize(d)?;
    if v > MAX_TASK_ITEMS {
        return Err(DeError::custom("at most 200 items"));
    }
    Ok(Some(v))
}

fn bounded_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = String::deserialize(d)?;
    if js_len(&v) > MAX_ID_LENGTH {
        return Err(DeError::custom("at most 128 characters"));
    }
    Ok(v)
}

fn bounded_url<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = String::deserialize(d)?;
    if js_len(&v) > MAX_URL_LENGTH {
        return Err(DeError::custom("URLs are at most 4096 characters"));
    }
    Ok(v)
}

fn safe_integer<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if v > MAX_SAFE_INTEGER {
        return Err(DeError::custom(
            "larger than a JavaScript number holds exactly",
        ));
    }
    Ok(v)
}

fn plain_name<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = String::deserialize(d)?;
    if !is_plain_name(&v) {
        return Err(DeError::custom(format!(
            "{v:?} is not a plain lowercase name"
        )));
    }
    Ok(v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskMetrics {
    /// Wall-clock time of the whole task on the node, milliseconds.
    #[serde(deserialize_with = "safe_integer")]
    pub wall_ms: u64,
    /// Items that finished with `ok: true` (at most 200).
    #[serde(deserialize_with = "item_total")]
    pub items_done: u64,
}

fn item_total<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    let v = u64::deserialize(d)?;
    if v > MAX_TASK_ITEMS {
        return Err(DeError::custom("at most 200 items"));
    }
    Ok(v)
}

/// A task job finished (0.1.0): one entry per item, `ok: false` items carry
/// a short error and uploaded nothing. Additive frame type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "TaskCompleteUnchecked")]
pub struct TaskCompleteMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    pub items: Vec<TaskItemResult>,
    pub metrics: TaskMetrics,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskCompleteUnchecked {
    #[serde(deserialize_with = "bounded_id")]
    tenant: String,
    #[serde(deserialize_with = "bounded_id")]
    job_id: String,
    #[serde(default, deserialize_with = "present_positive_attempt")]
    attempt: Option<u32>,
    items: Vec<TaskItemResult>,
    metrics: TaskMetrics,
}

impl TryFrom<TaskCompleteUnchecked> for TaskCompleteMessage {
    type Error = &'static str;
    fn try_from(u: TaskCompleteUnchecked) -> Result<Self, Self::Error> {
        if u.items.is_empty() || u.items.len() as u64 > MAX_TASK_ITEMS {
            return Err("taskComplete carries 1 to 200 items");
        }
        Ok(Self {
            tenant: u.tenant,
            job_id: u.job_id,
            attempt: u.attempt,
            items: u.items,
            metrics: u.metrics,
        })
    }
}

/// All worker → server messages, discriminated by the `type` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkerMessage {
    Register(RegisterMessage),
    Heartbeat(HeartbeatMessage),
    JobAccepted(JobAcceptedMessage),
    JobProgress(JobProgressMessage),
    JobComplete(JobCompleteMessage),
    JobFailed(JobFailedMessage),
    JobRejected(JobRejectedMessage),
    JobCanceledAck(JobCanceledAckMessage),
    TaskComplete(TaskCompleteMessage),
}

// ── Server → worker ─────────────────────────────────────────────────────────

/// Job class, used for dispatch routing (Lambda-able vs farm-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Standard,
    Gpu,
}

/// Output codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Vp8,
}

/// The format of a still render (`jobAssign.still.format`). Closed set: the
/// certification stills this directive carries are lossless PNGs by contract;
/// a lossy or unknown format is a parse error, not a runtime surprise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StillFormat {
    Png,
}

/// STILL RENDER DIRECTIVE (FARM-STILL) — `jobAssign.still`. Present when the
/// job renders exactly ONE frame as a lossless PNG (`renderStill`) instead of
/// a video (`renderMedia`); absent means today's video job, byte-identical
/// behaviour. `frame` is the zero-based frame index; it must be
/// `< durationFrames`, which [`JobAssignMessage`]'s `Deserialize` enforces at
/// parse time (the TS side enforces it with a cross-field refine — neither
/// side may accept a still outside the composition).
///
/// Additive-optional field: NO `PROTOCOL_VERSION` bump (old peers ignore the
/// unknown field; the version pin is a register-time gate that would orphan
/// the fleet).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StillDirective {
    pub frame: u64,
    pub format: StillFormat,
}

/// The protocol.ts `purgeAfter: z.literal(true)` — a boolean that is always
/// `true` on the wire. Deserialization rejects `false`, so a job that does not
/// carry the purge directive cannot even be parsed. This is the privacy rule
/// the supervisor exists to enforce (see [`crate::purge::WorkDir`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PurgeAfter;

impl Serialize for PurgeAfter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for PurgeAfter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match bool::deserialize(deserializer)? {
            true => Ok(PurgeAfter),
            false => Err(D::Error::custom("purgeAfter must be the literal true")),
        }
    }
}

/// Job assignment. This is the privacy-rule carrier: assets arrive via
/// presigned R2 GET, output goes up via presigned PUT, and `purge_after`
/// directs the supervisor to wipe the working directory after the job. The
/// device only ever holds platform bundles + transient job assets — never
/// persisted user content.
///
/// Deserialize is HAND-WRITTEN (over [`JobAssignMessageUnchecked`]) solely to
/// enforce the cross-field still bound (`still.frame < duration_frames`) at
/// parse time; Serialize stays derived. Every field must appear in BOTH
/// structs — the shared fixtures round-trip the checked struct, so a field
/// missing from either side fails `cross_language_fixtures_round_trip`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobAssignMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    pub kind: JobKind,
    pub duration_frames: u64,
    pub fps: u32,
    /// FARM-STILL R2: optional — a still job has no video codec and dispatch
    /// sends none (the round-1 `'h264'` stand-in was pure old-schema
    /// compatibility; no legacy to carry). A VIDEO job must carry one —
    /// enforced in [`JobAssignMessage::try_from`] below, the TS side's twin
    /// refine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<Codec>,
    /// Pinned platform bundle: content-addressed tar.gz of the Remotion
    /// webpack bundle. Download via the presigned GET, verify the sha256,
    /// extract, render against the extracted dir. Content-addressing makes the
    /// render reproducible (a redeploy can never mutate an in-flight job's
    /// bundle).
    pub bundle_sha256: String,
    pub bundle_get_url: String,
    /// Pinned render payload tarball (runner binary + remotion-binaries/).
    /// Dispatch resolves this by render_bundles.remotionVersion → active
    /// render_payloads row; the supervisor verifies and caches by sha.
    pub payload_sha256: String,
    pub payload_get_url: String,
    /// Pinned browser tarball, cached separately from the payload under
    /// `~/.decent-worker/browsers/<sha>`.
    ///
    /// The browser is ~170MB and identical across Remotion versions pinning the
    /// same Chrome build; splitting it out of the payload means it is fetched
    /// once per Chrome version rather than once per (Remotion version,
    /// platform). The tarball root holds an `executable` file naming the
    /// browser's path relative to that root.
    ///
    /// Optional: payloads that still bundle their own browser under `chrome/`
    /// omit it, and the runner falls back to that in-payload manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_get_url: Option<String>,
    /// Presigned R2 GET for the job's input props JSON
    /// (`{compositionId, inputProps}`). Self-describing — the worker needs no
    /// other job data.
    pub input_props_get_url: String,
    /// Presigned R2 GET URLs for input assets.
    pub asset_get_urls: Vec<String>,
    /// Presigned R2 PUT URL the worker uploads the finished mp4 to.
    pub output_put_url: String,
    /// R2 key the output lands at (so the server can resolve it post-upload).
    pub output_key: String,
    /// Supervisor MUST purge the working directory after the job. Always true.
    pub purge_after: PurgeAfter,
    /// STILL RENDER DIRECTIVE (FARM-STILL) — optional; absent ⇒ video job.
    /// See [`StillDirective`] for the contract and the parse-time bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub still: Option<StillDirective>,
    /// PER-ATTEMPT DELIVERY (driffs SDK-A2) — optional; see [`JobDelivery`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<JobDelivery>,
}

/// The tenant's per-attempt delivery grants for this job's custom
/// components (driffs SDK-A2): env variables the runner passes to Remotion.
/// Secret-bearing — handed to the runner on stdin only, never persisted,
/// never logged. `Debug` is hand-written: it prints how many variables the
/// job carries, never a name's value, so no `{:?}` of a jobAssign (or of a
/// [`ServerMessage`]) can leak a grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobDelivery {
    pub env_variables: std::collections::BTreeMap<String, String>,
}

impl std::fmt::Debug for JobDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobDelivery")
            .field(
                "env_variables",
                &format_args!("<{} redacted>", self.env_variables.len()),
            )
            .finish()
    }
}

/// A raw server frame, made safe for a log line. Every `delivery` key at
/// ANY depth of a parseable frame has its value replaced by a marker (the
/// parse decodes escaped spellings such as `"deliv\u0065ry"`, so the walk
/// sees the real key); an unparseable frame is cut at the first
/// `"delivery"` key or the first `\u` escape, whichever comes first (it may
/// be a truncated jobAssign still carrying grants).
/// Every site that logs whole frame text goes through this.
pub fn redact_frame_for_log(text: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(text) {
        redact_delivery_keys(&mut value);
        return value.to_string();
    }
    let cut = [
        text.find("\"delivery\""),
        text.find("\\u"),
        text.find("Url"),
    ]
    .into_iter()
    .flatten()
    .min();
    match cut {
        Some(at) => format!("{}<redacted>", &text[..at]),
        None => text.to_string(),
    }
}

/// Replace the value of every `delivery` key, at any depth, with a marker.
fn redact_delivery_keys(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(obj) => {
            for (key, child) in obj.iter_mut() {
                if key == "delivery" || key.ends_with("Url") || key.ends_with("Urls") {
                    *child = serde_json::Value::String("<redacted>".into());
                } else {
                    redact_delivery_keys(child);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_delivery_keys),
        _ => {}
    }
}

/// Derive-only mirror of [`JobAssignMessage`] used to deserialize without the
/// cross-field check, which then runs in the hand-written `Deserialize` below.
/// Keep the field list IDENTICAL to the checked struct (fixture round-trip
/// pins it).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobAssignMessageUnchecked {
    pub tenant: String,
    pub job_id: String,
    #[serde(default)]
    pub attempt: Option<u32>,
    pub kind: JobKind,
    pub duration_frames: u64,
    pub fps: u32,
    #[serde(default)]
    pub codec: Option<Codec>,
    pub bundle_sha256: String,
    pub bundle_get_url: String,
    pub payload_sha256: String,
    pub payload_get_url: String,
    #[serde(default)]
    pub browser_sha256: Option<String>,
    #[serde(default)]
    pub browser_get_url: Option<String>,
    pub input_props_get_url: String,
    pub asset_get_urls: Vec<String>,
    pub output_put_url: String,
    pub output_key: String,
    pub purge_after: PurgeAfter,
    #[serde(default)]
    pub still: Option<StillDirective>,
    #[serde(default)]
    pub delivery: Option<JobDelivery>,
}

impl TryFrom<JobAssignMessageUnchecked> for JobAssignMessage {
    type Error = String;

    fn try_from(u: JobAssignMessageUnchecked) -> Result<Self, Self::Error> {
        if let Some(still) = &u.still {
            if still.frame >= u.duration_frames {
                return Err(format!(
                    "still.frame {} must be < durationFrames {}",
                    still.frame, u.duration_frames
                ));
            }
        } else if u.codec.is_none() {
            return Err(String::from(
                "codec is required unless the job carries a still directive",
            ));
        }
        Ok(Self {
            tenant: u.tenant,
            job_id: u.job_id,
            attempt: u.attempt,
            kind: u.kind,
            duration_frames: u.duration_frames,
            fps: u.fps,
            codec: u.codec,
            bundle_sha256: u.bundle_sha256,
            bundle_get_url: u.bundle_get_url,
            payload_sha256: u.payload_sha256,
            payload_get_url: u.payload_get_url,
            browser_sha256: u.browser_sha256,
            browser_get_url: u.browser_get_url,
            input_props_get_url: u.input_props_get_url,
            asset_get_urls: u.asset_get_urls,
            output_put_url: u.output_put_url,
            output_key: u.output_key,
            purge_after: u.purge_after,
            still: u.still,
            delivery: u.delivery,
        })
    }
}

impl<'de> Deserialize<'de> for JobAssignMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let unchecked = JobAssignMessageUnchecked::deserialize(deserializer)?;
        Self::try_from(unchecked).map_err(DeError::custom)
    }
}

/// A pinned, content-addressed download: sha256 (64 lowercase hex) plus a
/// presigned GET.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "PinnedArtifactUnchecked")]
pub struct PinnedArtifact {
    pub sha256: String,
    pub get_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PinnedArtifactUnchecked {
    sha256: String,
    #[serde(deserialize_with = "bounded_url")]
    get_url: String,
}

impl TryFrom<PinnedArtifactUnchecked> for PinnedArtifact {
    type Error = &'static str;
    fn try_from(u: PinnedArtifactUnchecked) -> Result<Self, Self::Error> {
        if !is_sha256_hex(&u.sha256) {
            return Err("sha256 must be 64 lowercase hex characters");
        }
        Ok(Self {
            sha256: u.sha256,
            get_url: u.get_url,
        })
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Detached publisher proof. Structural validation is not authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "SignatureWire")]
pub struct PayloadSignature {
    pub key_id: String,
    pub sig: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignatureWire {
    key_id: String,
    sig: String,
}

impl TryFrom<SignatureWire> for PayloadSignature {
    type Error = &'static str;
    fn try_from(raw: SignatureWire) -> Result<Self, Self::Error> {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        if raw.key_id.len() != 8
            || !raw
                .key_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err("keyId must be eight lowercase hex characters");
        }
        if raw.sig.len() != 86 || URL_SAFE_NO_PAD.decode(&raw.sig).is_err() {
            return Err("expected 64 bytes of canonical unpadded base64url");
        }
        Ok(Self {
            key_id: raw.key_id,
            sig: raw.sig,
        })
    }
}

/// `taskAssign.slot`: tasks run in the light slot only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskSlot {
    Light,
}

/// One input of a task: a presigned GET into the tenant's storage and the
/// presigned PUTs its named outputs go to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskItem {
    pub id: String,
    #[serde(deserialize_with = "bounded_url")]
    pub input_get_url: String,
    pub output_put_urls: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskBudget {
    pub memory_mb: u32,
    pub max_seconds: u32,
}

/// TASK ASSIGNMENT (0.1.0): a model task (for example a depth map for every
/// photo of one listing), not a render. Same privacy rule as `jobAssign`:
/// inputs come through presigned GETs into the tenant's storage, outputs go
/// up through presigned PUTs into the tenant's storage, and the working
/// folder is purged after the job. The node is task-agnostic: it runs the
/// pinned runner package and hands it this frame on stdin. Mirrors
/// `TaskAssignMessageSchema`; the same checks run on both sides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", try_from = "TaskAssignUnchecked")]
pub struct TaskAssignMessage {
    pub tenant: String,
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    pub task: String,
    pub slot: TaskSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_signature: Option<PayloadSignature>,
    pub payload: PinnedArtifact,
    pub weights: Vec<PinnedArtifact>,
    pub items: Vec<TaskItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<std::collections::BTreeMap<String, String>>,
    pub budget: TaskBudget,
    pub purge_after: PurgeAfter,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskAssignUnchecked {
    #[serde(deserialize_with = "bounded_id")]
    tenant: String,
    #[serde(deserialize_with = "bounded_id")]
    job_id: String,
    #[serde(default, deserialize_with = "present_positive_attempt")]
    attempt: Option<u32>,
    task: String,
    slot: TaskSlot,
    #[serde(default, deserialize_with = "present")]
    payload_signature: Option<PayloadSignature>,
    payload: PinnedArtifact,
    weights: Vec<PinnedArtifact>,
    items: Vec<TaskItem>,
    #[serde(default, deserialize_with = "present")]
    params: Option<std::collections::BTreeMap<String, String>>,
    budget: TaskBudget,
    purge_after: PurgeAfter,
}

/// `name@version`: lowercase letters, digits, `.` and `-`, then `@` and digits.
fn is_task_name(s: &str) -> bool {
    let Some((name, version)) = s.rsplit_once('@') else {
        return false;
    };
    let mut chars = name.bytes();
    matches!(chars.next(), Some(b) if b.is_ascii_lowercase() || b.is_ascii_digit())
        && chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        && !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit())
}

impl TryFrom<TaskAssignUnchecked> for TaskAssignMessage {
    type Error = String;
    fn try_from(u: TaskAssignUnchecked) -> Result<Self, Self::Error> {
        if js_len(&u.task) > MAX_ID_LENGTH || !is_task_name(&u.task) {
            return Err(format!("task {:?} is not name@version", u.task));
        }
        if u.weights.len() > 8 {
            return Err("at most 8 weights artifacts".into());
        }
        if u.items.is_empty() || u.items.len() > 200 {
            return Err("a task job carries 1 to 200 items".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for item in &u.items {
            if !is_plain_name(&item.id) {
                return Err(format!("item id {:?} is not allowed", item.id));
            }
            if !seen.insert(item.id.as_str()) {
                return Err("item ids must be unique within a task".into());
            }
            if item.output_put_urls.is_empty() || item.output_put_urls.len() > 8 {
                return Err(format!("item {} has 1 to 8 outputs", item.id));
            }
            if let Some(bad) = item.output_put_urls.keys().find(|k| !is_plain_name(k)) {
                return Err(format!("output name {bad:?} is not a plain file name"));
            }
            if item
                .output_put_urls
                .values()
                .any(|url| js_len(url) > MAX_URL_LENGTH)
            {
                return Err("URLs are at most 4096 characters".into());
            }
        }
        if let Some(params) = &u.params {
            if params.len() > 32 {
                return Err("at most 32 params".into());
            }
            let word = |k: &str| {
                (1..=64).contains(&k.len())
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            };
            if params.iter().any(|(k, v)| !word(k) || js_len(v) > 1024) {
                return Err(
                    "params: keys are words of 1 to 64 characters, values at most 1024".into(),
                );
            }
        }
        if u.budget.memory_mb == 0
            || u.budget.max_seconds == 0
            || u.budget.memory_mb > 1_048_576
            || u.budget.max_seconds > 86_400
        {
            return Err("the budget is 1 to 1048576 MB and 1 to 86400 seconds".into());
        }
        Ok(Self {
            tenant: u.tenant,
            job_id: u.job_id,
            attempt: u.attempt,
            task: u.task,
            slot: u.slot,
            payload_signature: u.payload_signature,
            payload: u.payload,
            weights: u.weights,
            items: u.items,
            params: u.params,
            budget: u.budget,
            purge_after: u.purge_after,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelMessage {
    pub tenant: String,
    pub job_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingMessage {
    pub tenant: String,
    /// The dashboard's availability switch for this device (2026-12-08).
    /// `false` = paused from the dashboard: the node releases its
    /// keep-awake. Absent = no change (old dispatch sends no pings).
    /// The node forgets a dashboard pause at every register, so a dispatch
    /// that holds a device paused MUST send `ping{available:false}` right
    /// after each register.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAvailableMessage {
    pub tenant: String,
    pub supervisor_version: String,
    pub payload_version: String,
}

/// All server → worker messages, discriminated by the `type` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerMessage {
    /// Boxed because it dwarfs every other variant — an unboxed jobAssign makes
    /// each `ServerMessage`, including a two-field ping, cost its full size.
    JobAssign(Box<JobAssignMessage>),
    TaskAssign(Box<TaskAssignMessage>),
    Cancel(CancelMessage),
    Ping(PingMessage),
    UpdateAvailable(UpdateAvailableMessage),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;

    fn round_trip_worker(literal: &str) -> WorkerMessage {
        let parsed: WorkerMessage = serde_json::from_str(literal).expect("deserialize");
        let re: Value = serde_json::to_value(&parsed).expect("serialize");
        let orig: Value = serde_json::from_str(literal).unwrap();
        assert_eq!(re, orig, "round trip must preserve every field");
        parsed
    }

    fn round_trip_server(literal: &str) -> ServerMessage {
        let parsed: ServerMessage = serde_json::from_str(literal).expect("deserialize");
        let re: Value = serde_json::to_value(&parsed).expect("serialize");
        let orig: Value = serde_json::from_str(literal).unwrap();
        assert_eq!(re, orig, "round trip must preserve every field");
        parsed
    }

    /// PROTOCOL_VERSION stays pinned at 2 — additive fields, never a bump
    /// (F2 accrued-cost protocol / inspection-I10 §1.4).
    ///
    /// The pin is a REGISTER-TIME gate, not a capability signal:
    /// `pinned_protocol_version` (and TS's `z.literal(PROTOCOL_VERSION)`)
    /// make a node announcing any other version fail the register parse
    /// entirely — an old node speaking v2 to a v3 dispatch becomes an
    /// UNREGISTERED socket, never assigned, never told why. A bump therefore
    /// orphans every existing node at register. Additive-optional fields
    /// (jobProgress's elapsedMs/framesSoFar) are wire-tolerant in BOTH
    /// directions — serde ignores unknown fields here, zod strips them on
    /// dispatch — which is exactly why that change needed NO bump. If this
    /// test fails, you changed the wire in a way that breaks old nodes;
    /// either revert to an additive shape or make the fleet-orphaning an
    /// explicit, human-gated decision instead of editing the test.
    /// 0.1.0 review: presigned links are credentials; a frame logged because
    /// it did not parse must not carry them (taskAssign has up to 200 items
    /// with an input GET and output PUTs each).
    #[test]
    fn redaction_hides_every_url_field() {
        let frame = r#"{"type":"taskAssign","jobId":"j","payload":{"sha256":"aa","getUrl":"https://r2/p?sig=SECRET1"},"items":[{"id":"a","inputGetUrl":"https://t/in?sig=SECRET2","outputPutUrls":{"depth.png":"https://t/out?sig=SECRET3"}}],"bundleGetUrl":"https://r2/b?sig=SECRET4","assetGetUrls":["https://r2/a?sig=SECRET5"]}"#;
        let redacted = redact_frame_for_log(frame);
        assert!(!redacted.contains("SECRET"), "{redacted}");
        assert!(redacted.contains(r#""jobId":"j""#), "{redacted}");
        // Not JSON: cut at the first URL-ish key.
        let cut = redact_frame_for_log(
            r#"{"jobId":"j","items":[{"inputGetUrl":"https://t/in?sig=SECRET"#,
        );
        assert!(!cut.contains("SECRET"), "{cut}");
    }

    /// driffs SDK-A2: the per-attempt delivery round-trips (the runner gets it
    /// on stdin) and the redaction helper never returns a grant value.
    #[test]
    fn a2_delivery_round_trips_and_redacts() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "DRIFFS_COMPONENT_DELIVERY".to_string(),
            "tok-secret".to_string(),
        );
        let delivery = JobDelivery { env_variables: env };
        let json = serde_json::to_value(&delivery).unwrap();
        assert_eq!(
            json,
            json!({"envVariables": {"DRIFFS_COMPONENT_DELIVERY": "tok-secret"}})
        );
        assert_eq!(
            format!("{delivery:?}"),
            "JobDelivery { env_variables: <1 redacted> }"
        );
        let frame =
            r#"{"type":"jobAssign","jobId":"j","delivery":{"envVariables":{"K":"tok-secret"}}}"#;
        let redacted = redact_frame_for_log(frame);
        assert!(!redacted.contains("tok-secret"), "{redacted}");
        assert!(redacted.contains(r#""jobId":"j""#), "{redacted}");
        assert_eq!(
            redact_frame_for_log(r#"{"type":"ping","tenant":"t"}"#),
            r#"{"tenant":"t","type":"ping"}"#
        );
        assert_eq!(
            redact_frame_for_log(r#"{"jobId":"j","delivery":{"envV"#),
            r#"{"jobId":"j",<redacted>"#
        );
        // A key spelled through an escape is cut at the escape.
        assert_eq!(
            redact_frame_for_log(r#"{"jobId":"j","deliv\u0065ry":{"envV"#),
            r#"{"jobId":"j","deliv<redacted>"#
        );
    }

    #[test]
    fn protocol_version_stays_pinned_at_2() {
        assert_eq!(PROTOCOL_VERSION, 2);
    }

    /// The register frame exactly as spike-worker.ts sends it (onOpen).
    #[test]
    fn register_matches_spike_worker_frame() {
        let literal = r#"{"type":"register","tenant":"driffs","protocolVersion":2,"operator":null,"platform":"company","chip":"Apple M4 Max (darwin)","ramGb":64,"supervisorVersion":"spike-0.0.2","payloadVersion":"none","capabilities":{"gpu":true}}"#;
        let msg = round_trip_worker(literal);
        let WorkerMessage::Register(r) = msg else {
            panic!("expected register, got {msg:?}");
        };
        assert_eq!(r.tenant, "driffs");
        assert_eq!(r.protocol_version, PROTOCOL_VERSION);
        assert_eq!(r.operator, None);
        assert_eq!(r.platform, Platform::Company);
        assert!(r.capabilities.gpu);
    }

    #[test]
    fn heartbeat_matches_spike_worker_frame() {
        let literal = r#"{"type":"heartbeat","tenant":"driffs","currentJobCount":0}"#;
        let msg = round_trip_worker(literal);
        assert_eq!(
            msg,
            WorkerMessage::Heartbeat(HeartbeatMessage {
                tenant: "driffs".into(),
                current_job_count: 0,
                available: None,
                not_ready_reason: None,
                busy: None,
                light_available: None,
            })
        );
    }

    #[test]
    fn job_lifecycle_worker_frames() {
        round_trip_worker(r#"{"type":"jobAccepted","tenant":"driffs","jobId":"spike-1"}"#);
        round_trip_worker(
            r#"{"type":"jobProgress","tenant":"driffs","jobId":"spike-1","progress":0.5}"#,
        );
        let complete = round_trip_worker(
            r#"{"type":"jobComplete","tenant":"driffs","jobId":"spike-1","outputKey":"renders/t1/out.mp4","metrics":{"wallMs":12345,"frames":300}}"#,
        );
        let WorkerMessage::JobComplete(c) = complete else {
            panic!("expected jobComplete");
        };
        assert_eq!(c.metrics.wall_ms, 12345);
        assert_eq!(c.metrics.frames, 300);
        assert_eq!(c.metrics.output_size_in_bytes, None);
        let complete_with_size = round_trip_worker(
            r#"{"type":"jobComplete","tenant":"driffs","jobId":"spike-1","outputKey":"renders/t1/out.mp4","metrics":{"wallMs":12345,"frames":300,"outputSizeInBytes":647399}}"#,
        );
        let WorkerMessage::JobComplete(c) = complete_with_size else {
            panic!("expected jobComplete");
        };
        assert_eq!(c.metrics.output_size_in_bytes, Some(647399));
        round_trip_worker(
            r#"{"type":"jobFailed","tenant":"driffs","jobId":"spike-1","reason":"bundle sha mismatch"}"#,
        );
    }

    /// jobAssign with every field from protocol.ts JobAssignMessageSchema.
    #[test]
    fn job_assign_matches_dispatch_shape() {
        let literal = r#"{"type":"jobAssign","tenant":"driffs","jobId":"job-render-abc123","kind":"gpu","durationFrames":300,"fps":30,"codec":"h264","bundleSha256":"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08","bundleGetUrl":"https://r2.example.com/bundles/9f86.tar.gz?sig=1","payloadSha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","payloadGetUrl":"https://r2.example.com/render-payloads/aaaa.tar.gz?sig=payload","inputPropsGetUrl":"https://r2.example.com/renders/t1/input-props.json?sig=2","assetGetUrls":["https://r2.example.com/assets/a.png?sig=3"],"outputPutUrl":"https://r2.example.com/renders/t1/out.mp4?sig=4","outputKey":"renders/t1/out.mp4","purgeAfter":true}"#;
        let msg = round_trip_server(literal);
        let ServerMessage::JobAssign(a) = msg else {
            panic!("expected jobAssign");
        };
        assert_eq!(a.job_id, "job-render-abc123");
        assert_eq!(a.kind, JobKind::Gpu);
        assert_eq!(a.codec, Some(Codec::H264));
        assert_eq!(a.duration_frames, 300);
        assert_eq!(a.fps, 30);
        assert_eq!(a.asset_get_urls.len(), 1);
        assert_eq!(a.purge_after, PurgeAfter);
    }

    /// protocol.ts: `purgeAfter: z.literal(true)` — false must not parse.
    #[test]
    fn job_assign_rejects_purge_after_false() {
        let mut v: Value = serde_json::from_str(
            r#"{"type":"jobAssign","tenant":"driffs","jobId":"j","kind":"standard","durationFrames":1,"fps":30,"codec":"vp8","bundleSha256":"x","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#,
        )
        .unwrap();
        assert!(serde_json::from_value::<ServerMessage>(v.clone()).is_ok());
        v["purgeAfter"] = json!(false);
        assert!(serde_json::from_value::<ServerMessage>(v).is_err());
    }

    /// FARM-STILL: a still jobAssign round-trips WITH the directive, and a
    /// video jobAssign stays byte-identical (no `still` key is emitted).
    #[test]
    fn job_assign_still_round_trips_and_video_stays_unchanged() {
        let video = r#"{"type":"jobAssign","tenant":"driffs","jobId":"j","kind":"standard","durationFrames":300,"fps":30,"codec":"h264","bundleSha256":"x","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#;
        let msg = round_trip_server(video);
        let ServerMessage::JobAssign(a) = msg else {
            panic!("expected jobAssign");
        };
        assert_eq!(a.still, None);

        let still_wire = "{\"type\":\"jobAssign\",\"tenant\":\"driffs\",\"jobId\":\"j\",\"kind\":\"standard\",\"durationFrames\":300,\"fps\":30,\"bundleSha256\":\"x\",\"bundleGetUrl\":\"u\",\"payloadSha256\":\"p\",\"payloadGetUrl\":\"u\",\"inputPropsGetUrl\":\"u\",\"assetGetUrls\":[],\"outputPutUrl\":\"u\",\"outputKey\":\"renders/t1/still-f12.png\",\"purgeAfter\":true,\"still\":{\"frame\":12,\"format\":\"png\"}}".to_string();
        let msg = round_trip_server(&still_wire);
        let ServerMessage::JobAssign(a) = msg else {
            panic!("expected jobAssign");
        };
        assert_eq!(
            a.still,
            Some(StillDirective {
                frame: 12,
                format: StillFormat::Png
            })
        );
    }

    /// FARM-STILL cross-field bound: a still at or beyond the composition's
    /// duration is unrenderable and must fail at PARSE time, exactly like the
    /// TS side's refine. This is the Deserialize that delegates through
    /// JobAssignMessageUnchecked.
    #[test]
    fn job_assign_rejects_still_frame_at_or_past_duration() {
        let frame = |f: u64| {
            format!(
                "{{\"type\":\"jobAssign\",\"tenant\":\"driffs\",\"jobId\":\"j\",\"kind\":\"standard\",\"durationFrames\":300,\"fps\":30,\"codec\":\"h264\",\"bundleSha256\":\"x\",\"bundleGetUrl\":\"u\",\"payloadSha256\":\"p\",\"payloadGetUrl\":\"u\",\"inputPropsGetUrl\":\"u\",\"assetGetUrls\":[],\"outputPutUrl\":\"u\",\"outputKey\":\"k\",\"purgeAfter\":true,\"still\":{{\"frame\":{f},\"format\":\"png\"}}}}"
            )
        };
        // At the boundary and past it: refused.
        assert!(serde_json::from_str::<ServerMessage>(&frame(300)).is_err());
        assert!(serde_json::from_str::<ServerMessage>(&frame(301)).is_err());
        // One inside: accepted.
        assert!(serde_json::from_str::<ServerMessage>(&frame(299)).is_ok());
    }

    /// FARM-STILL: the format set is closed — a lossy/unknown format must not
    /// parse (the certification contract is lossless PNG only).
    #[test]
    fn job_assign_rejects_unknown_still_format() {
        let wire = r#"{"type":"jobAssign","tenant":"driffs","jobId":"j","kind":"standard","durationFrames":300,"fps":30,"codec":"h264","bundleSha256":"x","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true,"still":{"frame":12,"format":"jpeg"}}"#;
        assert!(serde_json::from_str::<ServerMessage>(wire).is_err());
    }

    /// FARM-STILL R2: codec is optional so a STILL can omit it, but a VIDEO
    /// job without a codec is unrenderable and must fail at parse time —
    /// the twin of the TS refine. (Also pins that a still WITH a codec is
    /// still accepted: the field is optional, not forbidden.)
    #[test]
    fn job_assign_video_without_codec_refused_still_without_ok() {
        let video = r#"{"type":"jobAssign","tenant":"driffs","jobId":"j","kind":"standard","durationFrames":300,"fps":30,"bundleSha256":"x","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true}"#;
        assert!(serde_json::from_str::<ServerMessage>(video).is_err());
        let still = r#"{"type":"jobAssign","tenant":"driffs","jobId":"j","kind":"standard","durationFrames":300,"fps":30,"bundleSha256":"x","bundleGetUrl":"u","payloadSha256":"p","payloadGetUrl":"u","inputPropsGetUrl":"u","assetGetUrls":[],"outputPutUrl":"u","outputKey":"k","purgeAfter":true,"still":{"frame":1,"format":"png"}}"#;
        let parsed =
            serde_json::from_str::<ServerMessage>(still).expect("still without codec parses");
        let ServerMessage::JobAssign(a) = parsed else {
            panic!("expected jobAssign");
        };
        assert_eq!(a.codec, None);
    }

    /// Exact dispatch cancel frame (fixture-pinned shape; the frame is
    /// `conn.send({type: 'cancel', tenant: job.tenant, jobId: job.id})`).
    #[test]
    fn cancel_matches_dispatch_frame() {
        let literal = r#"{"type":"cancel","tenant":"driffs","jobId":"job-render-abc123"}"#;
        let msg = round_trip_server(literal);
        let ServerMessage::Cancel(c) = msg else {
            panic!("expected cancel");
        };
        assert_eq!(c.tenant, "driffs");
        assert_eq!(c.job_id, "job-render-abc123");
    }

    #[test]
    fn remaining_server_frames() {
        round_trip_server(r#"{"type":"ping","tenant":"driffs"}"#);
        round_trip_server(
            r#"{"type":"updateAvailable","tenant":"driffs","supervisorVersion":"rust-0.0.2","payloadVersion":"remotion-4.0.339"}"#,
        );
    }

    /// F4 cancel-ack: the node→dispatch acknowledgement of a cancel, sent
    /// after the job task (teardown + purge) is joined. `attempt` is REQUIRED
    /// (the provenance key — missing-attempt and string-attempt are reject
    /// fixtures), `teardown_ms` optional (the shared fixtures carry both
    /// shapes; negative is a reject fixture — `u64` rejects it at parse).
    #[test]
    fn job_canceled_ack_shape() {
        let with_teardown = round_trip_worker(
            r#"{"type":"jobCanceledAck","tenant":"driffs","jobId":"spike-1","attempt":2,"teardownMs":812}"#,
        );
        let WorkerMessage::JobCanceledAck(a) = with_teardown else {
            panic!("expected jobCanceledAck");
        };
        assert_eq!(a.attempt, 2);
        assert_eq!(a.teardown_ms, Some(812));
        assert_eq!(a.tenant, "driffs");

        let without = round_trip_worker(
            r#"{"type":"jobCanceledAck","tenant":"driffs","jobId":"spike-1","attempt":1}"#,
        );
        let WorkerMessage::JobCanceledAck(b) = without else {
            panic!("expected jobCanceledAck");
        };
        assert_eq!(b.teardown_ms, None);

        // attempt is required: a missing field must not parse (serde's
        // missing-field error, not a default).
        assert!(serde_json::from_str::<WorkerMessage>(
            r#"{"type":"jobCanceledAck","tenant":"driffs","jobId":"spike-1","teardownMs":812}"#
        )
        .is_err());
        // A string attempt is not a lease number.
        assert!(serde_json::from_str::<WorkerMessage>(
            r#"{"type":"jobCanceledAck","tenant":"driffs","jobId":"spike-1","attempt":"1"}"#
        )
        .is_err());
        // u64 rejects a negative teardown measurement.
        assert!(serde_json::from_str::<WorkerMessage>(
            r#"{"type":"jobCanceledAck","tenant":"driffs","jobId":"spike-1","attempt":1,"teardownMs":-5}"#
        )
        .is_err());
    }

    /// Cross-language conformance: every fixture in
    /// `packages/protocol/fixtures/v2.json` (the shared wire-format contract)
    /// must round-trip through the Rust types with no field drift. The TS
    /// package asserts the same fixtures against its zod schemas — so together
    /// the two sides cannot drift. The outputSizeInBytes scar is covered by the
    /// two jobComplete fixtures: if this struct ever dropped the field again,
    /// the PRESENT fixture would fail here, exactly as it failed in prod.
    #[test]
    fn cross_language_fixtures_round_trip() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packages/protocol/fixtures/v2.json"
        );
        let raw = fs::read_to_string(path)
            .expect("fixtures/v2.json must exist (run from the decent-render workspace)");
        let parsed: Value = serde_json::from_str(&raw).expect("fixtures are valid JSON");

        // Teeth (C-2): an empty set iterates zero times and passes vacuously.
        let cases = parsed["cases"].as_array().expect("cases array");
        assert!(!cases.is_empty(), "positive fixture set must be non-empty");

        for case in cases {
            let name = case["name"].as_str().unwrap();
            let direction = case["direction"].as_str().unwrap();
            let wire = case["wire"].clone();

            let re = match direction {
                "worker" => {
                    let msg: WorkerMessage =
                        serde_json::from_value(wire.clone()).expect("worker parse");
                    serde_json::to_value(&msg).expect("worker serialize")
                }
                "server" => {
                    let msg: ServerMessage =
                        serde_json::from_value(wire.clone()).expect("server parse");
                    serde_json::to_value(&msg).expect("server serialize")
                }
                other => panic!("unknown direction {other}"),
            };
            // Deep, order-independent structural equality (serde_json::Value
            // compares objects as maps): a missing or extra field on either side
            // makes the re-serialized value differ from the fixture.
            assert_eq!(re, wire, "fixture drifted: {name} ({direction})");
        }
    }

    /// Negative contract: every entry in the fixture file's `reject` array
    /// must FAIL to parse. TS asserts the same entries against its zod
    /// schemas, so neither side can quietly loosen a bound (protocolVersion
    /// pin, progress range, codec set) without the other side noticing.
    #[test]
    fn cross_language_fixtures_reject() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../packages/protocol/fixtures/v2.json"
        );
        let raw = fs::read_to_string(path).expect("fixtures/v2.json must exist");
        let parsed: Value = serde_json::from_str(&raw).expect("fixtures are valid JSON");
        let reject = parsed["reject"].as_array().expect("reject array");
        assert!(!reject.is_empty(), "negative fixture set must be non-empty");

        // Collect every accepted entry so one run names ALL the loose bounds.
        let mut accepted = Vec::new();
        for case in reject {
            let name = case["name"].as_str().unwrap();
            let direction = case["direction"].as_str().unwrap();
            let reason = case["reason"].as_str().unwrap_or("");
            let wire = case["wire"].clone();
            let ok = match direction {
                "worker" => serde_json::from_value::<WorkerMessage>(wire).is_ok(),
                "server" => serde_json::from_value::<ServerMessage>(wire).is_ok(),
                other => panic!("unknown direction {other}"),
            };
            if ok {
                accepted.push(format!("{name} ({direction}) -- {reason}"));
            }
        }
        assert!(
            accepted.is_empty(),
            "negative fixtures were ACCEPTED:\n  {}",
            accepted.join("\n  ")
        );
    }
}
