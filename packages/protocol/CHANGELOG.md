# Changelog

Notable changes to `@decent-render/protocol`. The package is versioned
independently of the wire `PROTOCOL_VERSION` (which stays **2**); the wire format
itself is governed by `fixtures/v2.json` (the shared Rust⇄TS contract).

## [Unreleased] — 0.3.0

- **Model tasks beside renders (decent 0.1.0)** — additive, no
  `PROTOCOL_VERSION` change (stays 2):
  - `register.capabilities.slots` `{render, light}`: how many renders and how
    many small model tasks a node runs at once (sum at least 1);
    `register.capabilities.gpuCompute` `mps` | `cuda` | `none`. Both optional;
    a node without `slots` never receives a task.
  - `heartbeat.busy` `{render, light}`: busy slots per class. Optional.
  - `jobProgress.itemsSoFar`: items finished in a task job. Optional.
  - New server frame `taskAssign`: a named task (`name@version`) in the light
    slot, pinned runner package and weights (`sha256` + presigned GET), 1 to
    200 items (unique ids; one input GET and named output PUTs each, plain
    file names only), string params, a memory and time budget, `purgeAfter`.
  - `taskAssign.payloadSignature` is the Ed25519 envelope over `taskStatement`.
    An absent signature is representable only to allow immediate job refusal.
    The task, compute platform, runner and ordered weights must all match.
  - New worker frame `taskComplete`: per-item `ok` and short `error`,
    `wallMs` and `itemsDone`.
  - The task frames and runner messages count bounded text in UTF-16 code
    units, matching Rust even when the host's Zod counts code points.
  - `heartbeat.lightAvailable`: whether the node takes light tasks right now.
    `available` keeps its meaning for renders, so a Mac whose Chrome cannot
    start (nobody logged in) can still run model tasks. Absent = no light
    slot; null refused.
  - **Task runner contract v1** (`TaskRunnerEventSchema`,
    `TASK_RUNNER_CONTRACT_VERSION`, `fixtures/task-runner-stdout-v1.json`):
    how the node starts a task runner (the `taskAssign` on stdin, an
    environment allowlist) and the NDJSON events it reports (`progress`,
    `item`, `done`, `error` with a closed `kind`). Rust mirror:
    `supervisor-core/src/task_runner.rs`.
  - Shared fixtures: 9 accept cases and 36 rejects for the new frames, and
    8 accept and 13 reject cases for the task runner contract.
  - **Bounds shared with Rust** (`limits.ts`, mirrored in `protocol.rs`), so
    both sides refuse the same frames (an independent review found 10
    divergences before this): slots at most 16 per class, busy counts at
    most 1000, at most 200 items, URLs at most 4096 and ids at most 128
    characters, 1 to 8 outputs per item, at most 32 params (word keys,
    values up to 1024), memory budget at most 1048576 MB, time budget at
    most one day, attempts 1-based. Every new optional field is absent or a
    value, never null. Item ids and output names are plain lowercase names
    (never `.` or `..`, no case collisions). Text lengths count UTF-16 units
    on both sides.
  - The node redacts every `*Url` and `*Urls` field when it logs a frame it
    could not parse (presigned links are credentials).

## [0.2.2] — 2026-12-09

- **Why a node takes no jobs, and crash restarts (2026-12-09)** — two
  OPTIONAL fields, no `PROTOCOL_VERSION` change: `heartbeat.notReadyReason`
  (closed set `paused-here` | `nobody-logged-in` | `chrome-cannot-start` |
  `checking`, sent with `available: false`) and `register.restartedAfterCrashAt`
  (unix ms, positive integer: the boot time after a macOS kernel panic). A
  new field rather than a new `lastOfflineReason` value, so dispatches pinned
  to the closed enum keep accepting the register. Shared fixtures add the
  cases and rejects (unknown reason, null reason, 0 and a string time).

- **Runner stdout fixtures (runner-core 0.3.0)**: `fixtures/runner-stdout-v1.json`
  gains accept and reject cases for `error.kind: "browser-launch"` and the
  new `selfTest` event. Fixtures only; the wire protocol (`PROTOCOL_VERSION`
  2) and the TS schemas of this package are unchanged.

## [0.2.1] — 2026-12-09

- **Per-attempt delivery (driffs SDK-A2, 2026-10-09)** — `jobAssign` gains
  one OPTIONAL field, `delivery: {envVariables}`: the tenant's short-lived,
  attempt-scoped grants, minted by dispatch at assignment. The runner passes
  them to Remotion as environment variables. Secret-bearing: never persisted
  or logged (the Rust `Debug` prints only the entry count). Before this
  release the field was only in the source, so `@decent-render/runner-core`
  could not be built from npm; dispatch already sends it.

- **Availability and sleep reason (unattended nodes, 2026-12-08)** — three
  OPTIONAL fields, no `PROTOCOL_VERSION` change: `heartbeat.available`
  (the operator's local pause switch; `false` = do not assign),
  `ping.available` (the dashboard's switch, sent by dispatch; `false` = the
  node releases its keep-awake), and `register.lastOfflineReason`
  (closed set: `'sleep'` — the Mac was asleep before this register). Old
  peers ignore them. Shared fixtures add one case per field and reject
  fixtures for an unknown reason and a non-boolean `ping.available`.

## [0.2.0] — 2026-09-14 (0.1.4 and 0.2.0 entries)

- **R2 legacy cut: `jobAssign.codec` is now OPTIONAL** — a still job has no
  video codec, and dispatch no longer sends the round-1 `'h264'` stand-in
  (that stand-in existed purely so pre-R2 schemas would accept the frame; no
  legacy nodes/rows matter). A VIDEO job (no `still` directive) must still
  carry a codec — enforced at parse time on both sides (a second refine in
  TS; the same check in Rust's `TryFrom` validation), with a shared reject
  fixture (video jobAssign without codec). A still MAY still carry a codec
  (optional ≠ forbidden); dispatch simply never sends one. No
  `PROTOCOL_VERSION` change — still version 2, same additive/loosening
  class. Protocol package 0.1.4 → 0.2.0 (unreleased).

- **Still render directive (FARM-STILL)** — `jobAssign` gains one OPTIONAL
  field, `still: {frame, format}`. Present ⇒ the job renders exactly ONE
  frame as a lossless PNG (`renderStill`) instead of a video; absent ⇒
  today's video job, byte-identical behaviour. `frame` is zero-based and
  must be `< durationFrames` — enforced at PARSE time on both sides (a TS
  cross-field refine ON `JobAssignMessageSchema`, and Rust's hand-written
  `Deserialize` over a derive-only `JobAssignMessageUnchecked` mirror), with
  reject fixtures pinning both the `frame == durationFrames` boundary and
  the closed `format: 'png'` set. `durationFrames` itself is untouched
  (≥ 1; the tenant sends the composition's real duration). NO
  `PROTOCOL_VERSION` bump — additive-optional field, wire-tolerant in both
  directions (old dispatch never sends it; old nodes ignore it). Old-node
  rollout caveat (fix1 P3-1 CORRECTION of this entry's original wording):
  with the R1 wire (codec stand-in present) an old supervisor parsed the
  frame fine, DROPPED the `still` field on re-serialization to the runner,
  and the runner rendered a silent, VALID VIDEO under the `.png` output key
  — it PASSED video verification (which checks frames/geometry, not
  extension), so the failure mode was a silent wrong-artifact SUCCESS, not
  an output-verification failure. Moot since R2: the codec-less R2 still
  frame is unparseable by the old supervisor AND old runner-core (zod
  `codec` required there → parse throws), so the R2 wire fails safe by
  drop/throw, never by silent mis-render.
- `fixtures/v2.json`: +1 accept case (jobAssign with `still`), +2 reject
  cases (still.frame at durationFrames; unknown format 'jpeg').

- **Cancel-ack witness (F4)** — new worker→server frame `jobCanceledAck
  {tenant, jobId, attempt, teardownMs?}`: the node's acknowledgement of a
  dispatch-initiated cancel, emitted after the job task (teardown +
  purge) is joined. `attempt` is REQUIRED — the provenance key, making
  dispatch's persist idempotent by (jobId, attempt) — and `teardownMs`
  (optional int ≥ 0) is the raw measurement: ms from cancel receipt to
  process tree dead + purge done. Fixtures carry the PRESENT/ABSENT
  teardownMs pair plus three rejects (attempt missing, attempt as string,
  negative teardownMs). No `PROTOCOL_VERSION` bump — additive frame,
  tolerated by old dispatches (unknown type → ignored) and never sent by
  old nodes.

- **F2 verify fix (F-6)** — the pricing grep pin is widened: the bare word
  `pricing` is now banned in runner-core/protocol/supervisor-core non-test
  source (the brief's check was "the word → 0"; the pin only banned
  `pricing.ts`, so six "pricing does not happen here" prose lines
  survived). Each surviving line is on a documented exact-line allow-list
  in the test; a new use of the word fails the pin until consciously
  allow-listed, and a stale entry fails the freshness assertion, so the
  list cannot rot.

- **Accrued-cost protocol (F2)** — `jobProgress` gains two OPTIONAL fields,
  `elapsedMs` (integer ms since render start) and `framesSoFar` (integer
  frames finished). RAW MEASUREMENTS ONLY — the runner/supervisor report
  them, dispatch prices them with its private rate card; no pricing
  vocabulary may ever appear in this package (pinned by a new grep test).
  Both directions stay wire-tolerant: an old node's frame without the fields
  parses unchanged, and a new node's frame is stripped to its known-field
  shape by an older dispatch's zod objects. `PROTOCOL_VERSION` stays **2** —
  now pinned by explicit tests on both sides (a bump is a register-time gate
  that orphans every existing node; additive-optional fields need no bump).
- `fixtures/v2.json`: +1 accept case (jobProgress with the measurements),
  +1 reject case (negative framesSoFar). `fixtures/runner-stdout-v1.json`:
  +2 accept cases (with fields / elapsedMs only) and +3 reject cases
  (negative elapsedMs, non-integer framesSoFar, string framesSoFar).

## [0.1.3] — 2026-09-02

- `fixtures/runner-stdout-v1.json`: the runner→supervisor stdout contract
  (`progress` / `heartbeat` / `done` / `error` NDJSON lines) now has a shared
  accept/reject fixture set, parsed by `@decent-render/runner-core`'s zod
  schema and by `supervisor-core`'s `RunnerEvent` in CI. The first run caught
  the Rust parser accepting out-of-range `progress`; it now applies the same
  `[0, 1]` bound as `jobProgress`.
- `register.protocolVersion` is now `z.literal(PROTOCOL_VERSION)` instead of any
  integer: a node announcing a version this package does not speak fails to
  parse rather than being treated as v2. Rust pins identically. No wire change.
- `fixtures/v2.json` gained a `reject` array (negative contract): entries both
  languages must FAIL to parse (`protocolVersion: 99`, `progress: 1.5`,
  `progress: -0.1`, `codec: 'av1'`). The conformance suites also assert both
  fixture sets are non-empty, so an empty or unreadable fixture file can no
  longer pass vacuously.

- Added optional `browserSha256` / `browserGetUrl` to `jobAssign`. The browser is
  now a standalone content-addressed artifact rather than part of the render
  payload: it is ~170MB and identical across Remotion versions that pin the same
  Chrome (consecutive Remotion versions pinned the same 149.0.7790.0 build), so bundling re-shipped it
  per version per platform. Absent fields mean the payload carries its own
  browser under `chrome/`, so existing payloads keep working.

- Added an optional positive `attempt` lease to `jobAssign` and its
  `jobAccepted`, `jobProgress`, `jobComplete`, and `jobFailed` responses. New
  supervisors echo the lease so dispatch can reject delayed messages from an
  older assignment; attempt-less v2 frames remain accepted during rollout.

## [0.1.1] — 2026-07-10

- **Zod 4 only.** Narrowed the peer-dependency range from `>=3 <5` to `>=4 <5`.
  Zod 3 is no longer a supported consumer. The schema surface was already
  developed and tested against Zod 4; this makes the package declaration
  honest and prevents silent Zod-3 resolution.
- Clarified source-of-truth wording: Rust and TypeScript are typed surfaces over
  the shared fixture contract; neither may change the wire alone.

## [0.1.0] — 2026-07-08

- Initial extraction: TS types + zod schemas for protocol **v2**, moved out of
  driffs' `src/lib/render-farm/protocol.ts`. The canonical TS home is now this
  open package; the Rust canonical remains
  `crates/supervisor-core/src/protocol.rs`.
- **Cross-language conformance test** — `fixtures/v2.json` (the shared
  wire-format contract) asserted by both the TS suite (`conformance.test.ts`)
  and the Rust test (`cross_language_fixtures_round_trip`). Either side dropping
  or adding a field fails its test. Covers the `outputSizeInBytes` drift scar
  both ways (present + absent fixtures).
- Payload-agnostic seam documented (future wire-version bump; not this version).
