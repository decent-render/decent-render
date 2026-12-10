import {createHash, createHmac, timingSafeEqual} from 'node:crypto';
import {createTarGzip} from './archive.js';
import {
  apiErrorSchema,
  balanceResponseSchema,
  bundleCompleteResponseSchema,
  bundleUploadResponseSchema,
  latestBundleResponseSchema,
  cancelRenderResponseSchema,
  enqueueRenderRequestSchema,
  enqueueRenderResponseSchema,
  renderStatusResponseSchema,
  webhookCreateResponseSchema,
  webhookDeleteResponseSchema,
  webhookEndpointSchema,
  webhookListResponseSchema,
  versionsResponseSchema,
  workerAvailabilityResponseSchema,
  type BalanceResponse,
  type LatestBundleResponse,
  type CancelRenderResponse,
  type EnqueueRenderRequest,
  type RenderStatusResponse,
  submitTaskRequestSchema,
  submitTaskResponseSchema,
  taskStatusResponseSchema,
  cancelTaskResponseSchema,
  type SubmitTaskRequest,
  type SubmitTaskResponse,
  type TaskStatusResponse,
  type CancelTaskResponse,
  type TaskItemResult,
  type WebhookEndpoint,
  type VersionsResponse,
  type WorkerAvailabilityResponse,
} from './schemas.js';

// D-15 (U-16): the zod schemas live behind the `@decent-render/client/schemas`
// subpath (package.json `exports`). The root re-exports ONLY the types the
// public function signatures above need — a bare `export *` here would leak
// the whole schema module through the root entry point (guarded against by
// src/__tests__/surface.test.ts).
export type {
  SubmitTaskRequest,
  SubmitTaskResponse,
  TaskStatusResponse,
  CancelTaskResponse,
  TaskItemResult,
  TaskItem,
} from './schemas.js';
export type {
  BalanceResponse,
  CancelRenderResponse,
  EnqueueRenderRequest,
  EnqueueRenderResponse,
  LatestBundleResponse,
  RenderStatusResponse,
  VersionsResponse,
  WebhookEndpoint,
  WorkerAvailabilityResponse,
} from './schemas.js';
export {s3Destination, s3TaskItem, MAX_PRESIGN_EXPIRES_SECONDS} from './s3-destination.js';
export type {OutputDestination, S3DestinationOptions, S3TaskItemOptions} from './s3-destination.js';
import type {OutputDestination} from './s3-destination.js';

const DEFAULT_API_URL = 'https://decent-render-dispatch.fly.dev';

type Auth = {apiKey: string; apiUrl?: string};
type RequestOptions = Auth & {signal?: AbortSignal};

/**
 * An error thrown by this package. `kind` tells you WHERE it failed:
 *
 * - `kind: 'http'` — `status` is a REAL HTTP status code from a farm or
 *   storage response; `code`/`details` carry the farm's error body.
 * - `kind: 'client'` — the failure happened OFF the HTTP path (a poll
 *   timeout, an abort, a terminal render state delivered inside a 200
 *   poll response, a client-side precondition). `status` is SYNTHETIC
 *   here: an HTTP-shaped hint (408 timeout, 409 conflict, 500 client
 *   bug) that no server sent — never treat it as a response status.
 */
export class FarmApiError extends Error {
  constructor(
    public readonly status: number,
    message: string,
    public readonly code?: string,
    public readonly details?: unknown,
    public readonly kind: 'http' | 'client' = 'http',
  ) {
    super(message);
    this.name = 'FarmApiError';
  }
}

/** Type guard: true when `error` is a {@link FarmApiError} from this package. */
export function isFarmApiError(error: unknown): error is FarmApiError {
  return error instanceof FarmApiError;
}

function endpoint(options: Auth, pathname: string): string {
  return `${(options.apiUrl ?? DEFAULT_API_URL).replace(/\/$/, '')}${pathname}`;
}

async function requestJson<T>(options: RequestOptions, pathname: string, schema: {parse(value: unknown): T}, init?: RequestInit): Promise<T> {
  const response = await fetch(endpoint(options, pathname), {
    ...init,
    signal: options.signal,
    headers: {
      authorization: `Bearer ${options.apiKey}`,
      ...(init?.body ? {'content-type': 'application/json'} : {}),
      ...init?.headers,
    },
  });
  const body = await response.json().catch(() => null);
  if (!response.ok) {
    const parsed = apiErrorSchema.safeParse(body);
    throw new FarmApiError(response.status, parsed.success ? parsed.data.error : `Farm API request failed (${response.status})`, parsed.success ? parsed.data.code : undefined, body);
  }
  return schema.parse(body);
}

export type GetRenderProgressOptions = RequestOptions & {renderId: string};
export function getRenderProgress(options: GetRenderProgressOptions): Promise<RenderStatusResponse> {
  return requestJson(options, `/api/v1/renders/${encodeURIComponent(options.renderId)}`, renderStatusResponseSchema);
}

export type CancelRenderOptions = RequestOptions & {renderId: string};
export function cancelRender(options: CancelRenderOptions): Promise<CancelRenderResponse> {
  return requestJson(options, `/api/v1/renders/${encodeURIComponent(options.renderId)}/cancel`, cancelRenderResponseSchema, {method: 'POST'});
}

export function getBalance(options: RequestOptions): Promise<BalanceResponse> {
  return requestJson(options, '/api/v1/balance', balanceResponseSchema);
}

export function getLatestBundle(options: RequestOptions): Promise<LatestBundleResponse> {
  return requestJson(options, '/api/v1/bundles/latest', latestBundleResponseSchema);
}

export function getWorkerAvailability(
  options: RequestOptions & {operator: string},
): Promise<WorkerAvailabilityResponse> {
  return requestJson(
    options,
    `/api/v1/workers/availability?operator=${encodeURIComponent(options.operator)}`,
    workerAvailabilityResponseSchema,
  );
}

export function getVersions(options: RequestOptions): Promise<VersionsResponse> {
  return requestJson(options, '/api/v1/versions', versionsResponseSchema);
}

export type RenderMediaOnFarmOptions = RequestOptions & EnqueueRenderRequest & {
  pollIntervalMs?: number;
  timeoutMs?: number;
  /** Extra tries for a poll that fails transiently (default 5). */
  pollRetries?: number;
  onProgress?: (status: RenderStatusResponse) => void;
  waitForCompletion?: (renderId: string) => Promise<RenderStatusResponse>;
};
/** The result of a completed render. `creditsSettled` is null when the job
 * completed before measured settlement existed (pre-migration-0016 rows). */
export type RenderMediaOnFarmResult = {
  /**
   * Farm-hosted short-lived link to the output. NULL when the output was
   * delivered to the caller's own storage (`outputDelivered: true`).
   */
  outputUrl: string | null;
  /**
   * True when the node wrote the file to the caller's `output` destination
   * (its upload was accepted; dispatch reads the size via `checkUrl`);
   * outputUrl is then null.
   * False on a farm-hosted output, and on dispatches predating the field.
   */
  outputDelivered: boolean;
  renderId: string;
  creditsSettled: number | null;
  verification: RenderStatusResponse['verification'];
  /**
   * MEASURED output size (dispatch HEADs the object at completion).
   * OPTIONAL so responses from a dispatch predating the field still parse;
   * `renderStillOnFarm` requires it and throws when a farm omits it.
   */
  outputSizeInBytes?: number | null;
};

export type EnqueueRenderOptions = RequestOptions & EnqueueRenderRequest;
export function enqueueRender(options: EnqueueRenderOptions) {
  const renderRequest = enqueueRenderRequestSchema.parse(options);
  return requestJson(options, '/api/v1/renders', enqueueRenderResponseSchema, {
    method: 'POST', body: JSON.stringify(renderRequest),
  });
}

const sleep = (ms: number, signal?: AbortSignal) => new Promise<void>((resolve, reject) => {
  if (signal?.aborted) return reject(signal.reason);
  const timer = setTimeout(resolve, ms);
  signal?.addEventListener('abort', () => { clearTimeout(timer); reject(signal.reason); }, {once: true});
});

/** Statuses a poll retries: rate limited, or the farm briefly away (a redeploy). */
const TRANSIENT_STATUSES = new Set([429, 502, 503, 504]);

/**
 * True for a failure worth retrying while POLLING (never while submitting:
 * a submit that reached the farm but lost its answer would be sent twice):
 * a transient status above, or the request never got an answer (fetch threw
 * a TypeError: connection refused or reset, DNS). Aborts are never transient.
 */
export function isTransientFarmError(error: unknown, signal?: AbortSignal): boolean {
  if (signal?.aborted) return false;
  if (error instanceof FarmApiError) return error.kind === 'http' && TRANSIENT_STATUSES.has(error.status);
  return error instanceof TypeError;
}

/**
 * One status read with retries for transient failures: up to `retries`
 * more tries, waiting 1, 2, 4, 8 s (at most 15 s) between them. A farm
 * redeploy takes the API away for seconds; a long wait for a render or a
 * task must not fail because one poll landed in that gap.
 */
async function pollWithRetry<T>(read: () => Promise<T>, retries: number, signal?: AbortSignal): Promise<T> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await read();
    } catch (error) {
      if (attempt >= retries || !isTransientFarmError(error, signal)) throw error;
      await sleep(Math.min(15_000, 1000 * 2 ** attempt), signal);
    }
  }
}

/** Default number of extra tries for one poll that fails transiently. */
export const DEFAULT_POLL_RETRIES = 5;

/**
 * Enqueue a render and wait for it to finish.
 *
 * **Cancels what it abandons.** If this call stops waiting — the internal
 * `timeoutMs` (default 30 min) elapses, or the caller's `signal` aborts — it
 * POSTs the render's cancel endpoint BEFORE throwing, so the farm does not
 * keep rendering (and billing) a job nobody is waiting for. The cancel is
 * best-effort: a failure to cancel is swallowed and the original timeout /
 * abort error is what you get. It is sent without the aborted `signal`, so an
 * abort cannot cancel the cancel. Renders that reach `complete`, `failed`, or
 * `canceled` on their own are never canceled by this function.
 *
 * A poll that fails transiently (no answer, 429, 502, 503, 504: a farm
 * redeploy) is retried up to `pollRetries` times (default 5) with growing
 * waits. Other errors, and a poll that keeps failing, do NOT cancel:
 * the render may still finish, and the farm will settle it; use
 * `getRenderProgress()` / `cancelRender()` with the `renderId` if you want to
 * resume or stop it.
 */
export async function renderMediaOnFarm(options: RenderMediaOnFarmOptions): Promise<RenderMediaOnFarmResult> {
  const enqueued = await enqueueRender(options);
  const deadline = Date.now() + (options.timeoutMs ?? 30 * 60 * 1000);

  /** Best-effort cancel of the render we are walking away from, then rethrow. */
  const abandon = async (error: unknown): Promise<never> => {
    // No `signal`: on the abort path it is already aborted and would abort
    // the cancel request itself before it reached the farm.
    await cancelRender({apiKey: options.apiKey, apiUrl: options.apiUrl, renderId: enqueued.renderId}).catch(() => undefined);
    throw error;
  };

  for (;;) {
    let status: RenderStatusResponse;
    try {
      status = options.waitForCompletion
        ? await options.waitForCompletion(enqueued.renderId)
        : await pollWithRetry(
            () => getRenderProgress({...options, renderId: enqueued.renderId}),
            options.pollRetries ?? DEFAULT_POLL_RETRIES,
            options.signal,
          );
    } catch (error) {
      // An abort during the poll request surfaces as the fetch rejecting.
      if (options.signal?.aborted) return abandon(error);
      throw error;
    }
    options.onProgress?.(status);
    if (status.status === 'complete') {
      const outputDelivered = status.outputDelivered ?? false;
      if (status.outputUrl === null && !outputDelivered) {
        throw new FarmApiError(500, `Render ${status.renderId} completed with neither an outputUrl nor a delivered output`, 'OUTPUT_MISSING', status, 'client');
      }
      return {
        outputUrl: status.outputUrl,
        outputDelivered,
        renderId: status.renderId,
        // Null when the job completed before measured settlement existed.
        creditsSettled: status.creditsSettled,
        verification: status.verification,
        // Absent/null on a dispatch predating the field; renderStillOnFarm
        // turns a missing figure into a named client error, not a guess.
        outputSizeInBytes: status.outputSizeInBytes ?? null,
      };
    }
    if (status.status === 'failed' || status.status === 'canceled') {
      throw new FarmApiError(409, status.error ?? `Render ${status.status}`, `RENDER_${status.status.toUpperCase()}`, status, 'client');
    }
    if (options.waitForCompletion) throw new FarmApiError(500, 'Webhook completion callback returned a non-terminal status', undefined, undefined, 'client');
    if (Date.now() >= deadline) {
      return abandon(new FarmApiError(408, `Timed out waiting for render ${enqueued.renderId}`, 'RENDER_TIMEOUT', undefined, 'client'));
    }
    try {
      await sleep(options.pollIntervalMs ?? 1000, options.signal);
    } catch (error) {
      // An abort during the poll interval rejects the sleep with the reason.
      return abandon(error);
    }
  }
}

/**
 * Chromium options the caller WANTS. The farm currently renders EVERY job —
 * video and still — on `chrome-for-testing` with `gl: 'angle'`; the wire
 * does not carry a per-job gl override. Accepting the field keeps the
 * `renderStillOnLambda` call-shape twin honest ONLY for 'angle': any other
 * value is refused CLIENT-side with a named code instead of being silently
 * ignored farm-side (a silent ignore would certify captures made on a
 * backend the caller did not ask for).
 */
export type RenderStillChromiumOptions = {gl?: 'angle' | 'swangle' | 'swiftshader'};

export type RenderStillOnFarmOptions = RequestOptions & {
  /** The strict RenderDocument (or any input props), captureRenderer-stamped by the caller. */
  inputProps: Record<string, unknown>;
  /** Zero-based frame index — must be < durationFrames. */
  frame: number;
  /** The uploaded bundle the farm should compile (same sha the enqueue path uses). */
  bundleSha256: string;
  /** Composition id in the bundle. Default 'Main'. */
  compositionId?: string;
  /**
   * Honored only as `gl: 'angle'` (the farm-wide constant today); anything
   * else is refused before enqueue with `CHROMIUM_GL_UNSUPPORTED`.
   */
  chromiumOptions?: RenderStillChromiumOptions;
  // ── Fields the farm's enqueue contract requires (they price and bound the
  // job — a still is one frame OF this composition): ──
  compositionWidth: number;
  compositionHeight: number;
  fps: number;
  /** The composition's REAL duration in frames; the still renders frame `frame` of it. */
  durationFrames: number;
  /** Free render on company fleet, gated server-side by workspace entitlement. */
  selfRender?: boolean;
  /**
   * Where the PNG lands: two presigned links into the caller's own bucket
   * (see `s3Destination()`). Absent ⇒ farm-hosted `url`.
   */
  output?: OutputDestination;
  /**
   * Node-selection hint only (no price effect). Default 'gpu': the
   * certification stills target WebGPU-capture compositions, which must
   * land on a gpu-capable node. Pass 'standard' for plain DOM stills.
   */
  kind?: 'standard' | 'gpu';
  // ── Poll tuning, identical semantics to renderMediaOnFarm: ──
  pollIntervalMs?: number;
  timeoutMs?: number;
  onProgress?: (status: RenderStatusResponse) => void;
  waitForCompletion?: (renderId: string) => Promise<RenderStatusResponse>;
};

export type RenderStillOnFarmResult = {
  /**
   * One-shot presigned HTTPS URL to the lossless PNG (15-minute TTL). NULL
   * when the PNG was delivered to the caller's `output` destination.
   */
  url: string | null;
  /** True when the PNG went to the caller's `output` destination (url is then null). */
  outputDelivered: boolean;
  /** MEASURED size of the PNG object (dispatch HEADs it before completing). */
  sizeInBytes: number;
  /** Farm job id, for auditability. */
  renderId: string;
  /** Echo of the requested frame index. */
  frame: number;
  /**
   * HONESTLY `pending` for stills: no off-node referee exists, so the farm
   * never claims a still was independently verified. The FX-5 evidence
   * chain re-verifies client-side (sha256 + inversion parity) — do not read
   * this as a quality signal.
   */
  verification: RenderStatusResponse['verification'];
  /** What settlement debited (0 for an entitled self-render). */
  creditsSettled: number | null;
};

/**
 * Render ONE frame of a composition on the farm as a lossless PNG — the
 * certification unit for adjustment-effect evidence (FARM-STILL).
 *
 * Enqueues a still job (the SAME `POST /api/v1/renders` route and schema as
 * `enqueueRender`, with the optional `still` directive) and polls it to
 * completion, exactly like {@link renderMediaOnFarm} — including the
 * walk-away cancel contract: a timeout or abort cancels the render before
 * throwing.
 *
 * Output contract: a single PNG at
 * `renders/<task>/attempt-<n>/still-f<frame>.png`, verified on the node
 * (PNG signature + IHDR geometry) before upload. NOT a frame extracted from
 * an mp4 — lossless by construction.
 */
export async function renderStillOnFarm(options: RenderStillOnFarmOptions): Promise<RenderStillOnFarmResult> {
  const gl = options.chromiumOptions?.gl;
  if (gl !== undefined && gl !== 'angle') {
    throw new FarmApiError(
      400,
      `The farm renders stills with gl:'angle' only (got '${gl}') — it does not honor per-job chromium overrides yet`,
      'CHROMIUM_GL_UNSUPPORTED',
      undefined,
      'client',
    );
  }
  const result = await renderMediaOnFarm({
    apiKey: options.apiKey,
    apiUrl: options.apiUrl,
    signal: options.signal,
    bundleSha256: options.bundleSha256,
    inputProps: options.inputProps,
    compositionId: options.compositionId ?? 'Main',
    compositionWidth: options.compositionWidth,
    compositionHeight: options.compositionHeight,
    fps: options.fps,
    durationFrames: options.durationFrames,
    selfRender: options.selfRender,
    output: options.output,
    kind: options.kind ?? 'gpu',
    // Schema defaults, passed explicitly to satisfy the EnqueueRenderRequest
    // output type: INERT for stills (the wire/runner branch on `still`).
    codec: 'h264',
    tier: 'cloud',
    communityConsented: false,
    inputAssetKeys: [],
    pollIntervalMs: options.pollIntervalMs,
    timeoutMs: options.timeoutMs,
    onProgress: options.onProgress,
    waitForCompletion: options.waitForCompletion,
    still: {frame: options.frame, format: 'png'},
  });
  if (typeof result.outputSizeInBytes !== 'number') {
    throw new FarmApiError(
      500,
      `Render ${result.renderId} completed without a measured output size — the farm predates FARM-STILL`,
      'OUTPUT_SIZE_UNAVAILABLE',
      undefined,
      'client',
    );
  }
  return {
    url: result.outputUrl,
    outputDelivered: result.outputDelivered,
    sizeInBytes: result.outputSizeInBytes,
    renderId: result.renderId,
    frame: options.frame,
    verification: result.verification,
    creditsSettled: result.creditsSettled,
  };
}

export type BundleAndUploadOptions = RequestOptions & {
  entryPoint: string;
  remotionVersion: string;
  webpackOverride?: (config: unknown) => unknown;
  onProgress?: (progress: number) => void;
};
export type BundleAndUploadResult = {sha256: string; remotionVersion: string; sizeBytes: number; alreadyRegistered: boolean};

export async function bundleAndUpload(options: BundleAndUploadOptions): Promise<BundleAndUploadResult> {
  // D-15 (U-16 tail): archiving the whole project takes seconds — validate
  // the cheap, required field FIRST so a malformed version fails fast
  // instead of after the bundle. Strict semver (no prerelease/build
  // suffix): the farm's bundle registry stays authoritative, but there is
  // no reason to spend the archive on a version it will refuse.
  if (!/^\d+\.\d+\.\d+$/.test(options.remotionVersion)) {
    throw new FarmApiError(
      400,
      `remotionVersion must be a full semver release (major.minor.patch), got: ${JSON.stringify(options.remotionVersion)}`,
      'INVALID_REMOTION_VERSION',
      undefined,
      'client',
    );
  }
  const {bundle} = await import('@remotion/bundler');
  const bundleLocation = await bundle({
    entryPoint: options.entryPoint,
    webpackOverride: options.webpackOverride as never,
    onProgress: options.onProgress,
  });
  const archive = await createTarGzip(bundleLocation);
  const sha256 = createHash('sha256').update(archive).digest('hex');
  const metadata = {sha256, remotionVersion: options.remotionVersion, sizeBytes: archive.byteLength};
  const upload = await requestJson(options, '/api/v1/bundles', bundleUploadResponseSchema, {
    method: 'POST', body: JSON.stringify(metadata),
  });
  if (!upload.alreadyRegistered) {
    if (!upload.uploadUrl) throw new FarmApiError(500, 'Farm did not provide a bundle upload URL', undefined, undefined, 'client');
    const uploaded = await fetch(upload.uploadUrl, {method: 'PUT', body: Uint8Array.from(archive), signal: options.signal});
    if (!uploaded.ok) throw new FarmApiError(uploaded.status, `Bundle upload failed (${uploaded.status})`);
    const completed = await requestJson(options, `/api/v1/bundles/${sha256}/complete`, bundleCompleteResponseSchema, {
      method: 'POST', body: JSON.stringify({remotionVersion: options.remotionVersion, sizeBytes: archive.byteLength}),
    });
    if (completed.sha256 !== sha256) throw new FarmApiError(500, 'Farm registered a different bundle SHA-256', undefined, undefined, 'client');
  }
  return {...metadata, alreadyRegistered: upload.alreadyRegistered};
}

/** Default replay window for `verifyWebhookSignature`: five minutes either way. */
export const WEBHOOK_TIMESTAMP_TOLERANCE_SECONDS = 300;

/**
 * Verify a farm webhook delivery: the `X-Decent-Timestamp` must be within
 * `toleranceSeconds` of `now` (default 300 s / `Date.now()`), and the
 * `X-Decent-Signature` must be the hex HMAC-SHA256 of `<timestamp>.<body>`
 * under the endpoint secret. The timestamp is inside the signed bytes, so a
 * replayed delivery cannot be re-dated; the window is what makes a captured
 * delivery worthless after five minutes. Retries of one notification share an
 * `X-Decent-Delivery-Id` — dedupe on that, not on the timestamp.
 */
export function verifyWebhookSignature(options: {
  body: string | Uint8Array;
  timestamp: string;
  signature: string;
  secret: string;
  /** Seconds either side of `now` the timestamp may fall in. Default 300. */
  toleranceSeconds?: number;
  /** Unix seconds "now" — injectable for tests. Default `Date.now() / 1000`. */
  now?: number;
}): boolean {
  const tolerance = options.toleranceSeconds ?? WEBHOOK_TIMESTAMP_TOLERANCE_SECONDS;
  const now = options.now ?? Date.now() / 1000;
  const ts = /^\d{1,12}$/.test(options.timestamp) ? Number(options.timestamp) : Number.NaN;
  if (!Number.isFinite(ts) || Math.abs(now - ts) > tolerance) return false;
  const body = typeof options.body === 'string' ? options.body : Buffer.from(options.body).toString('utf8');
  const expected = createHmac('sha256', options.secret).update(`${options.timestamp}.${body}`).digest('hex');
  const left = Buffer.from(expected, 'hex');
  const right = Buffer.from(options.signature, 'hex');
  return left.length === right.length && timingSafeEqual(left, right);
}

export function listWebhooks(options: RequestOptions): Promise<{endpoints: WebhookEndpoint[]}> {
  return requestJson(options, '/api/v1/webhooks', webhookListResponseSchema);
}
export function createWebhook(options: RequestOptions & {url: string}) {
  return requestJson(options, '/api/v1/webhooks', webhookCreateResponseSchema, {method: 'POST', body: JSON.stringify({url: options.url})});
}
export function updateWebhook(options: RequestOptions & {webhookId: string; url?: string; isActive?: boolean}) {
  return requestJson(options, `/api/v1/webhooks/${encodeURIComponent(options.webhookId)}`, webhookEndpointSchema, {method: 'PATCH', body: JSON.stringify({url: options.url, isActive: options.isActive})});
}
export function deleteWebhook(options: RequestOptions & {webhookId: string}) {
  return requestJson(options, `/api/v1/webhooks/${encodeURIComponent(options.webhookId)}`, webhookDeleteResponseSchema, {method: 'DELETE'});
}

// ── Model tasks (decent 0.1.0) ──────────────────────────────────────────────

export type SubmitTaskOptions = RequestOptions & SubmitTaskRequest;

/**
 * Submit a model task job (for example `photo-splat-layers@1` for every
 * photo of one listing). Each item names the tenant's own presigned GET for
 * its input and presigned PUTs for its outputs, valid for hours: the job may
 * wait for a free Mac before it runs. Credits for every item are held now;
 * only items that succeed are charged.
 *
 * Not retried on failure: a submit that reached the farm but lost its
 * answer would be submitted twice. Errors: `INVALID_REQUEST` (400, with
 * `details.issues`), `UNSUPPORTED_TASK` (422), `INSUFFICIENT_CREDITS` (402).
 */
export async function submitTask(options: SubmitTaskOptions): Promise<SubmitTaskResponse> {
  const {apiKey: _k, apiUrl: _u, signal: _s, ...request} = options;
  const body = submitTaskRequestSchema.parse(request);
  return requestJson(options, '/api/v1/tasks', submitTaskResponseSchema, {method: 'POST', body: JSON.stringify(body)});
}

export type GetTaskProgressOptions = RequestOptions & {taskJobId: string};
export function getTaskProgress(options: GetTaskProgressOptions): Promise<TaskStatusResponse> {
  return requestJson(options, `/api/v1/tasks/${encodeURIComponent(options.taskJobId)}`, taskStatusResponseSchema);
}

export type CancelTaskOptions = RequestOptions & {taskJobId: string};
/** Cancel a task job. Free; a Mac running it is told to stop. 409 if it already ended. */
export function cancelTask(options: CancelTaskOptions): Promise<CancelTaskResponse> {
  return requestJson(options, `/api/v1/tasks/${encodeURIComponent(options.taskJobId)}/cancel`, cancelTaskResponseSchema, {method: 'POST'});
}

export type RunTaskOnFarmOptions = SubmitTaskOptions & {
  /** Between polls (default 2000 ms). */
  pollIntervalMs?: number;
  /** Give up (and cancel the job) after this long (default 30 min). */
  timeoutMs?: number;
  /** Extra tries for a poll that fails transiently (default 5). */
  pollRetries?: number;
  onProgress?: (status: TaskStatusResponse) => void;
};

export type RunTaskOnFarmResult = {
  taskJobId: string;
  /** One result per submitted item, in submission order. */
  results: TaskItemResult[];
  /** The items that succeeded (`ok: true`). */
  succeeded: string[];
  /** The items that failed, with the reason. Their outputs were not written. */
  failed: Array<{id: string; error: string}>;
  creditsSettled: number | null;
  wallMs: number | null;
};

/**
 * Submit a task job and wait for it.
 *
 * - Resolves when the job completes, **even if some items failed**: a
 *   listing with nineteen good photos and one bad one is a result, not an
 *   error. Check `failed`.
 * - Throws `TASK_FAILED` (no item could be done, or the job ran out of
 *   attempts or time) or `TASK_CANCELED` as a FarmApiError of kind
 *   `client`, with the status in `details`.
 * - A poll that fails transiently (no answer, 429, 502, 503, 504: a farm
 *   redeploy) is retried with growing waits.
 * - Cancels what it abandons: on its own timeout (`TASK_TIMEOUT`) or the
 *   caller's abort it cancels the job before throwing, so the farm does not
 *   run work nobody waits for.
 */
export async function runTaskOnFarm(options: RunTaskOnFarmOptions): Promise<RunTaskOnFarmResult> {
  const {pollIntervalMs, timeoutMs, pollRetries, onProgress, ...submitOptions} = options;
  const submitted = await submitTask(submitOptions);
  const auth = {apiKey: options.apiKey, apiUrl: options.apiUrl};
  const deadline = Date.now() + (timeoutMs ?? 30 * 60 * 1000);
  const abandon = async (error: unknown): Promise<never> => {
    await cancelTask({...auth, taskJobId: submitted.taskJobId}).catch(() => undefined);
    throw error;
  };
  for (;;) {
    let status: TaskStatusResponse;
    try {
      status = await pollWithRetry(
        () => getTaskProgress({...auth, signal: options.signal, taskJobId: submitted.taskJobId}),
        pollRetries ?? DEFAULT_POLL_RETRIES,
        options.signal,
      );
    } catch (error) {
      if (options.signal?.aborted) return abandon(error);
      throw error;
    }
    onProgress?.(status);
    if (status.status === 'complete') {
      const results = status.results ?? [];
      return {
        taskJobId: status.taskJobId,
        results,
        succeeded: results.filter((r) => r.ok).map((r) => r.id),
        failed: results.filter((r) => !r.ok).map((r) => ({id: r.id, error: r.error ?? 'failed'})),
        creditsSettled: status.creditsSettled,
        wallMs: status.wallMs,
      };
    }
    if (status.status === 'failed' || status.status === 'canceled') {
      throw new FarmApiError(409, status.error ?? `Task ${status.status}`, `TASK_${status.status.toUpperCase()}`, status, 'client');
    }
    if (Date.now() >= deadline) {
      return abandon(new FarmApiError(408, `Timed out waiting for task ${submitted.taskJobId}`, 'TASK_TIMEOUT', undefined, 'client'));
    }
    try {
      await sleep(pollIntervalMs ?? 2000, options.signal);
    } catch (error) {
      return abandon(error);
    }
  }
}
