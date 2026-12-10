# Changelog

## 0.7.0 — unreleased (decent 0.1.0)

- **Model tasks:** `submitTask()`, `getTaskProgress()`, `cancelTask()` and
  `runTaskOnFarm()` for `POST /api/v1/tasks` (for example
  `photo-splat-layers@1`, one job per listing, up to 200 items). Partial
  results resolve; `TASK_FAILED`, `TASK_CANCELED`, `TASK_TIMEOUT` throw.
  `runTaskOnFarm` cancels a job it stops waiting for. Schemas under
  `@decent-render/client/schemas`: `submitTaskRequestSchema`,
  `taskStatusResponseSchema` and friends.
- **`s3TaskItem()`:** signs one task item's input GET and output PUTs in your
  own S3/R2 bucket (Web Crypto; runs in Workers).
- **Polls survive a farm redeploy:** `renderMediaOnFarm` and
  `runTaskOnFarm` retry a status poll that fails transiently (no answer,
  429, 502, 503, 504) up to `pollRetries` times (default 5, waits 1 to 15 s).
  Before, one failed poll threw and left the render running unwatched.
  `isTransientFarmError()` exposes the rule. Submits are never retried.

## 0.6.0 — 2026-12-09

- **Type change (breaking for TypeScript callers):** `outputUrl` on the
  render result and complete status, and `url` on the still result, are now
  `string | null` (they were `string`). Code that passes them where a
  `string` is required must handle null. Nothing changes at run time for
  callers that do not pass `output`: their URL is always a string.

- **Output destination** (2026-12-08): the caller names where the finished
  file lands; the farm stores no video. `enqueueRenderRequestSchema` gains an
  OPTIONAL `output: {uploadUrl, checkUrl}` (https-only, max 2048 chars each):
  a presigned PUT the node writes with one plain PUT (`content-type` +
  `content-length` only, so sign SignedHeaders=host + UNSIGNED-PAYLOAD), and a
  presigned GET dispatch reads with `Range: bytes=0-0` to confirm size.
  `renderMediaOnFarm` and `renderStillOnFarm` take `output` and pass it
  through. Complete status: `outputUrl` is now nullable and an OPTIONAL
  `outputDelivered: boolean` is added (true ⇒ the file went to the caller's
  storage and `outputUrl` is null). Results: `outputUrl` / `url` are
  `string | null` and carry `outputDelivered` (absent on the wire reads as
  false). A complete status with neither a URL nor a delivery throws
  `OUTPUT_MISSING` (client kind). `renderStillOnFarm` still requires the
  measured size.
- **`s3Destination({endpoint, bucket, key, accessKeyId, secretAccessKey,
  region?, expiresInSeconds?, forcePathStyle?, now?})`** → `{uploadUrl,
  checkUrl}`: signs both links locally (AWS SigV4 query signing over Web
  Crypto — Node, Bun, Workers; no new dependency). Storage keys never leave
  the caller's process. Region defaults to `auto`, expiry to 24 h (capped at
  7 days), path style by default. Verified against the AWS S3 SigV4
  presigned-URL example. Refuses a key that is only slashes (it would sign
  the bucket itself) and an endpoint with a path.
- **Enqueue warnings** (2026-12-08): `enqueueRenderResponseSchema` gains an
  OPTIONAL `warnings: [{code, message}]`. One code today:
  `no_active_webhook_endpoint` — the workspace has no active webhook
  endpoint, so the render's result will not arrive by webhook (poll
  `GET /api/v1/renders/:id`). Absent on older dispatches; older clients
  ignore it.

## 0.5.0 — unreleased

- **R2 legacy cut**: the R1 deploy-window hedges are gone — complete status
  REQUIRES the `outputSizeInBytes` KEY (value stays nullable: mirrors the
  nullable column for HEADs with no size), and webhook `composition.codec`
  is nullable-not-optional (dispatch always sends it; null for stills).
  `renderStillOnFarm` unchanged: it requires a measured NUMBER and throws
  `OUTPUT_SIZE_UNAVAILABLE` on null.

## 0.4.0 — unreleased

- **`renderStillOnFarm()` (FARM-STILL)** — render ONE frame of a
  composition on the farm as a LOSSLESS PNG: `renderStillOnFarm({apiKey,
  bundleSha256, inputProps, frame, compositionId?, chromiumOptions?,
  compositionWidth, compositionHeight, fps, durationFrames, selfRender?,
  kind?}) → {url, sizeInBytes, renderId, frame, verification,
  creditsSettled}`. Enqueues on the SAME `POST /api/v1/renders` route and
  schema as `enqueueRender` (with the optional `still` directive) and polls
  to completion with the identical walk-away-cancel contract as
  `renderMediaOnFarm`. Not a frame extracted from an mp4 — the node renders
  the frame directly (`renderStill`, `chrome-for-testing`, `gl: 'angle'`)
  and verifies the PNG (signature + IHDR geometry) BEFORE uploading.
  `verification` is HONESTLY `pending` for stills: no off-node referee
  exists — the caller's own evidence chain (sha256 + parity re-check) is
  the verification. `chromiumOptions.gl` is honored only as `'angle'` (the
  farm-wide constant); other values are refused client-side with
  `CHROMIUM_GL_UNSUPPORTED` before any network call. `kind` defaults to
  `'gpu'` (selection only — the certification stills target WebGPU-capture
  compositions). A complete response without a measured
  `outputSizeInBytes` is a named client error (`OUTPUT_SIZE_UNAVAILABLE`),
  never a guessed figure.
- **`enqueueRender` accepts `still`** — `{frame: int ≥ 0, format: 'png'}`
  (optional; absent ⇒ today's video request, byte-identical). The
  cross-field bound `still.frame < durationFrames` lives ON the schema,
  which is also the dispatch front door's validator — one schema, one
  validator, one enqueue path; a still outside the composition is refused
  identically at both ends. `durationFrames` is the composition's REAL
  duration; the still renders ONE frame of it.
- **Status/webhook honesty for stills** — complete status responses may
  carry `outputSizeInBytes` (optional + nullable; dispatch HEADs the
  output at completion), and webhook `composition.codec` is now nullable —
  a still job has no video codec, and null is the honest value (a fake
  `'h264'` would be a lie the ledger cannot audit).

## 0.3.0 — published

- **Cancel-ack witness (F4)**: render status responses may carry
  `cancelAckedAt` (ISO date or null) and `cancelTeardownMs` (integer ≥ 0
  or null) — when the node acknowledged the farm's cancel (AFTER the
  job's teardown + purge joined, never on cancel-frame receipt) and how
  long that teardown took, ms. Both OPTIONAL + nullable: a dispatch
  predating the fields omits them during the deploy window, and a
  pre-F4 node never sends an ack, so its rows read NULL forever.

- **Accrued-cost protocol (F2)**: render status responses may carry
  `accruedCredits` (integer ≥ 0 or null) and `accruedAt` — the farm's
  mid-flight priced accrual, computed from the node's raw measurements.
  Both are OPTIONAL in the schema so responses from a dispatch predating
  the fields still parse during the deploy window, and NULL (never zero)
  while a pre-F2 node renders. Terminal money stays `creditsSettled`.

- **Behaviour:** `verifyWebhookSignature()` now enforces a replay window —
  a delivery whose `X-Decent-Timestamp` is more than `toleranceSeconds`
  (default 300) from `now` returns `false` before the HMAC is compared, and a
  timestamp that is not a unix-seconds integer never verifies. Pass
  `toleranceSeconds` to widen the window, `now` to pin the clock in tests.
  New export `WEBHOOK_TIMESTAMP_TOLERANCE_SECONDS`. Test fixtures with a
  fixed old timestamp must pass `now` (or a wide tolerance).

## 0.2.0 — 2026-09-02

- **Breaking (types):** `creditsSettled` on complete-status responses and in
  `RenderMediaOnFarmResult` is now `number | null` — null when the job
  completed before measured settlement existed (pre-migration-0016 rows);
  it was never a zero.
- **Breaking (surface):** the root entry no longer re-exports the Zod schema
  module (`export *` removed). Import schemas from the new
  `@decent-render/client/schemas` subpath; the root keeps the functions,
  `FarmApiError`, `isFarmApiError`, and the request/response types the
  function signatures use.
- **`FarmApiError.kind`** (`'http' | 'client'`) distinguishes real HTTP
  failures from client-side conditions — poll timeout, abort, a terminal
  render state delivered inside a 200 poll, pre-archive validation — whose
  `status` is SYNTHETIC (an HTTP-shaped hint, not a response status). New
  `isFarmApiError()` type guard.
- **`bundleAndUpload()` validates `remotionVersion` before archiving.** A
  version that is not a full `major.minor.patch` release throws
  `FarmApiError` (`kind: 'client'`, `code: 'INVALID_REMOTION_VERSION'`)
  without bundling, reading the filesystem, or calling the farm.

- `renderMediaOnFarm()` now cancels the render it abandons: on the internal
  `timeoutMs` and on an external `AbortSignal` it POSTs the cancel endpoint
  before throwing/rejecting (best-effort, never masks the original error).
  Previously a timed-out or aborted caller left the job rendering and billing
  on the farm.
- `bundleAndUpload()` archives now include empty directories (ustar type `5`).
  They were silently dropped. Bundles without empty directories hash exactly
  as before.

## 0.1.0

- Add workspace-scoped Remotion bundle upload and registration.
- Add render enqueue, progress polling, cancellation, and completion helpers.
- Add hold-aware balance and webhook CRUD helpers.
- Export the exact Zod request/response schemas consumed by farm handlers.
- Add HMAC webhook signature verification.
