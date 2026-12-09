# Changelog

## 0.3.0 — 2026-12-09

- **Chrome is started through Remotion, once per attempt.** Runner apps can
  now inject Remotion's `openBrowser` next to the render functions
  (`runRunner({openBrowser, renderMedia, renderStill, selectComposition})`).
  Each render attempt then starts ONE Chrome with the render's exact settings
  (`chrome-for-testing`, `gl: 'angle'`, the browser the supervisor
  resolved), shares it with `selectComposition` and `renderMedia` /
  `renderStill` (`puppeteerInstance`), and closes it. Before, select and
  render each started their own Chrome. The packet-25 delayRender retry
  still gets a fresh Chrome. Without `openBrowser` the old behaviour stays.
- **`kind: 'browser-launch'` on the `error` event.** A Chrome that cannot
  start throws `BrowserLaunchError` before any customer code has run, and the
  runner reports it with this kind, so the node hands the job back instead
  of failing it (a composition throwing the same text is NOT this kind).
- **Self-test.** `DECENT_RUNNER_SELF_TEST=1` renders frame 0 of the
  payload's own `self-test/` project (composition `DecentSelfTest`) through
  the same path as a job — openBrowser, selectComposition, renderStill,
  verifyStillOutput — and emits one `selfTest` event
  (`{ok:true, wallMs, webgpu}` or `{ok:false, kind:'browser-launch'|'render'|'missing', message, wallMs}`).
  Nothing is downloaded or uploaded. The supervisor uses it to decide
  whether the machine can take jobs.
- Runner stdout contract: the two additions are in
  `packages/protocol/fixtures/runner-stdout-v1.json` (accept and reject
  cases), parsed by both this package and the supervisor.

## 0.2.1 — 2026-12-09

- **Upload only to public hosts**: the output upload link may now come from a
  tenant (the farm's "caller names where the file lands"). Before the PUT the
  runner checks the link is https and its host resolves only to public
  addresses, and the PUT never follows redirects, so a link cannot aim an
  operator's Mac at its own home or office network. Errors never contain the
  link. `DECENT_RENDER_ALLOW_LOCAL_UPLOAD=1` lifts the rule for tests and
  local stacks that upload to 127.0.0.1.

- **Per-attempt delivery (driffs SDK-A2)**: a `jobAssign` carrying
  `delivery.envVariables` passes them to Remotion (`selectComposition`,
  `renderMedia`, `renderStill`) through `envVariables`, the channel Lambda
  uses, so the render page can fetch the tenant's granted files. Never
  logged. Requires protocol ^0.2.1. The payloads built from runner-core
  0.2.0 drop this field, so until this release the grants dispatch sends
  never reach the render page.

- **Upload receipt**: the runner emits a receipt the moment the upload is
  confirmed, before metrics, `done` and exit, so a crash during teardown no
  longer turns a finished, uploaded render into a failure. The receipt binds
  job, attempt and output key; the supervisor refuses foreign, stale or
  duplicate receipts.

## 0.2.0 and earlier

- **R2 legacy cut (0.2.0)**: `jobAssign.codec` arrives as `Codec | undefined`
  (protocol 0.2.0 made it optional so still jobs omit it). The video branch
  is unchanged — the wire's cross-field bound guarantees a codec on every
  video job, and the still branch never reads it. Requires protocol
  ^0.2.0.

- **Still render path (FARM-STILL, 0.1.4)**: a `jobAssign` carrying the
  optional `still: {frame, format:'png'}` directive now renders exactly ONE
  frame via the injected `renderStill` (new required member of `RendererApi`
  — versioned runner apps must pass it next to `renderMedia`), writes
  `still-f<frame>.png` into the per-job workdir, verifies the output BEFORE
  the upload (PNG signature + IHDR geometry against the resolved composition
  — `verifyStillOutput`; the verify-before-upload invariant is never
  skipped), uploads with `content-type: image/png`, reports `frames: 1`, and
  emits progress as a single 0 → 1 step with `framesSoFar ∈ {0,1}` (never
  the composition's duration). The packet-25 whole-render retry is MIRRORED
  for stills: exactly one retry on a delayRender timeout, never for other
  failures, never after a cancel, visible in the `[retry]` log line. The
  purge invariant is unchanged: the workdir is removed on success AND on
  failure. The video path is byte-identical — pinned option-for-option by
  `still-render.test.ts`'s video-path guard. `verification` stays honestly
  `pending` for stills (no off-node referee exists).

- **F2 verify fix (F-3)**: the two forwarding hops the accrued measurements
  ride are now PINNED, not just their schemas. Dropping `elapsedMs`/
  `framesSoFar` from the runner's stdout line (or halving them in the
  supervisor's `jobProgress` construction) previously left every test and
  clippy green while dispatch priced accrued NULL fleet-wide. New pins:
  `stdout-discipline.test.ts` drives the real `runRunner` in a subprocess
  and asserts the emitted progress frames carry both fields with the exact
  values; `progress_to_wire` (extracted from the read loop) is unit-pinned
  on the Rust side, values asserted untouched on the serialized frame.

- **Accrued-cost protocol (F2)**: the `progress` stdout event now carries
  `elapsedMs` (ms since render start) and `framesSoFar`
  (floor(progress × durationInFrames)) alongside `progress`, on the EXISTING
  5 %-throttled events — no new events, no tighter cadence. Raw measurements
  only; the runner never prices anything. Old supervisors parse the frames
  fine (unknown fields ignored). On the packet-25 whole-render retry the
  progress curve restarts at 0 while elapsedMs keeps counting — dispatch's
  monotonic guard, not the runner, reconciles that.

## 0.1.3 — 2026-09-02

- Cap the extracted size of the tenant bundle and pin tar traversal
  behaviour: `../` members, absolute members and symlink write-through are
  refused, and a decompression bomb stops at the ceiling instead of filling
  the operator's disk.
- Every stdout frame the runner emits is validated in its own tests against
  the shared `runner-stdout-v1` fixture set published with
  `@decent-render/protocol` 0.1.3 (no wire change).
- Retry the whole render (composition selection + renderMedia) exactly ONCE
  when the first attempt fails with a delayRender timeout — the GPU-adapter
  contention failure class where a hung `navigator.gpu.requestAdapter()`
  promise never settles and the delayRender window expires. The hung promise
  dies with the Chrome that owns it, so one fresh attempt usually wins the
  adapter. The retry matches Remotion's runtime error FORMAT (any
  `A delayRender() … was called but not cleared after …ms`), not
  tenant-authored labels; non-delayRender failures never retry; a cancel
  observed during the first attempt suppresses the retry; wall-clock keeps
  counting across attempts; and the retry is visible on the runner's log
  line (`[retry] attempt 1 failed with a delayRender timeout … attempt 2 of
  2`) so an operator can trace exactly what happened.

## 0.1.2

- SIGTERM/SIGINT now purge the active working directory before exit, so a
  canceled or superseded job cannot leave rendered customer content on the
  operator's disk. The handler records the cancel first; nothing after it can
  lose that state.
- A canceled job never uploads. `renderJob` re-checks the cancel flag
  immediately before the output PUT, behind a one-tick yield whose ordering
  (signal handler runs before a post-sync `setImmediate`) is probe-verified on
  both macOS and Linux Bun. What remains is only a signal landing while the
  PUT is already on the wire.
- Rendered output is verified before upload: container/stream probing and
  sampled frame decoding using the payload's own ffmpeg/ffprobe, so black or
  corrupt renders (dead GPU, broken codec) fail the job instead of shipping.
  Implausibly small and implausibly large outputs are rejected from the same
  pre-read `stat` — the size cap runs before any file read.
- The output PUT streams from disk instead of buffering the entire file
  (previously up to the 2 GiB cap) in memory. Content-Length is always sent —
  never chunked transfer encoding, which S3-compatible presigned PUTs reject —
  verified at the socket level under both Bun and Node. Failure paths drain
  the stream deterministically before the workdir purge.
- `jobComplete` reports the measured frame count from the probed file, not the
  composition's declared duration.

## 0.1.1

- Requires `@decent-render/protocol` ^0.1.1. The browser fields added in
  protocol 0.1.2 are optional and unread here — the supervisor resolves the
  browser and passes a path — so this package does not gate on that release.
  Publish order stays protocol first, then runner-core.

- The browser may now come from outside the payload. `resolveBrowserExecutable`
  is exported and prefers `DECENT_BROWSER_EXECUTABLE` — set by the supervisor
  after it fetches and verifies a standalone browser artifact — falling back to
  the payload's own `chrome/executable` manifest. Splitting the browser out means
  a given Chrome is downloaded once per operator instead of once per Remotion
  version; nothing changes for payloads that still bundle their own.
- An injected path that does not exist falls through to the payload rather than
  failing the job, so a stale environment variable cannot take a working payload
  offline.

## 0.1.0

- Initial public release. The runner main loop and render job move here from the
  closed platform repo so the code that touches tenant content is auditable.
- `runRunner`: stdin `jobAssign` frame → NDJSON `progress`/`done`/`error` frames
  on stdout, with renderer stdout chatter diverted to stderr.
- `renderJob`: bundle download with sha256 verification and content-addressed
  caching, injected-renderer render, presigned output upload, working-directory
  purge in `finally`.
- `RendererApi`: structural types for the injected `@remotion/renderer` slice.
  This package intentionally declares no `@remotion/*` dependency.
