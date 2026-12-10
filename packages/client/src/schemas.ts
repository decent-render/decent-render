import {z} from 'zod';

export const sha256Schema = z.string().regex(/^[0-9a-f]{64}$/);
export const remotionVersionSchema = z.string().regex(/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/);
export const renderStatusSchema = z.enum(['pending', 'assigned', 'rendering', 'complete', 'failed', 'canceled']);
export const verificationStatusSchema = z.enum(['pending', 'passed', 'flagged']);
export type VerificationStatus = z.infer<typeof verificationStatusSchema>;
export const isoDateSchema = z.string().datetime().nullable();

/**
 * STILL DIRECTIVE (FARM-STILL) — render ONE frame of the composition as a
 * lossless PNG instead of a video. `frame` is the zero-based frame index and
 * must be `< durationFrames` (the composition's REAL duration — the still
 * renders one frame OF it); the cross-field refine below enforces that on
 * both the SDK and the dispatch front door, and the wire/runner enforce it
 * again at parse time. The format set is closed at png: certification stills
 * are lossless by contract.
 */
export const stillDirectiveSchema = z.object({
  frame: z.number().int().nonnegative(),
  format: z.literal('png'),
});
export type StillDirective = z.infer<typeof stillDirectiveSchema>;

/**
 * OUTPUT DESTINATION — the caller names where the finished file lands (like
 * Remotion Lambda's `outName` + `s3OutputProvider`). The farm stores no
 * video and never sees storage keys: the caller hands over two presigned
 * links for exactly one object in its own bucket.
 *
 * - `uploadUrl`: presigned PUT. The node does ONE plain PUT carrying only
 *   `content-type` (video/mp4, video/webm or image/png) and `content-length`,
 *   so sign it with SignedHeaders=host and UNSIGNED-PAYLOAD.
 * - `checkUrl`: presigned GET for the same object. Dispatch calls it with
 *   `Range: bytes=0-0` to confirm the file exists and read its size.
 *
 * Both https-only, at most 2048 chars. `s3Destination()` signs both.
 */
const presignedHttpsUrlSchema = z
  .string()
  .max(2048)
  .url()
  .refine((value) => value.startsWith('https://'), {message: 'must be an https:// URL'});
export const outputDestinationSchema = z.object({
  uploadUrl: presignedHttpsUrlSchema,
  checkUrl: presignedHttpsUrlSchema,
});
export type OutputDestinationRequest = z.infer<typeof outputDestinationSchema>;

export const enqueueRenderRequestSchema = z
  .object({
  bundleSha256: sha256Schema,
  inputProps: z.unknown().optional(),
  compositionId: z.string().min(1).default('Main'),
  compositionWidth: z.number().int().positive(),
  compositionHeight: z.number().int().positive(),
  fps: z.number().positive(),
  durationFrames: z.number().int().positive(),
  codec: z.enum(['h264', 'vp8']).default('h264'),
  kind: z.enum(['standard', 'gpu']).default('standard'),
  tier: z.enum(['cloud', 'community']).default('cloud'),
  communityConsented: z.boolean().default(false),
  targetOperator: z.string().min(1).optional(),
  // Intent to render free on infrastructure the caller is entitled to. The farm
  // gates this by a server-side workspace allowlist (a non-entitled workspace is
  // rejected, never silently charged) and, when granted, enqueues the job
  // untargeted so it routes to the company fleet. Distinct from targetOperator,
  // which pins a job to a specific community operator's own device.
  selfRender: z.boolean().optional(),
  inputAssetKeys: z.array(z.string()).default([]),
  // FARM-STILL: absent ⇒ video job, byte-identical request. Present ⇒ the
  // farm renders ONE frame as a lossless PNG and the output is
  // `still-f<frame>.png`. codec still defaults and is carried but is INERT
  // for stills (the wire/runner branch on `still`, not on codec).
  still: stillDirectiveSchema.optional(),
  // OUTPUT DESTINATION: absent ⇒ the farm keeps today's behaviour (its own
  // short-lived outputUrl). Present ⇒ the node PUTs into the caller's bucket
  // and the complete status carries outputDelivered: true, outputUrl: null.
  output: outputDestinationSchema.optional(),
  })
  // Cross-field bound, ON the schema: the SAME schema is the dispatch front
  // door's validator (apps/dispatch/src/api.ts), so a still outside the
  // composition is refused identically at both ends — one schema, one
  // validator, one enqueue path.
  .refine((request) => !request.still || request.still.frame < request.durationFrames, {
    message: 'still.frame must be < durationFrames',
    path: ['still', 'frame'],
  });
export type EnqueueRenderRequest = z.infer<typeof enqueueRenderRequestSchema>;

/**
 * Advisory notes on an accepted render (2026-12-08). Today one code:
 * `no_active_webhook_endpoint` — the workspace has no active webhook
 * endpoint, so this render's result will NOT be delivered by webhook (poll
 * GET /api/v1/renders/:id instead). Optional: absent means nothing to say,
 * and older dispatches never send it.
 */
export const enqueueWarningSchema = z.object({
  code: z.enum(['no_active_webhook_endpoint']),
  message: z.string(),
});
export type EnqueueWarning = z.infer<typeof enqueueWarningSchema>;

export const enqueueRenderResponseSchema = z.object({
  renderId: z.string(),
  status: z.literal('pending'),
  taskId: z.string(),
  creditsReserved: z.number().int().nonnegative(),
  warnings: z.array(enqueueWarningSchema).optional(),
});
export type EnqueueRenderResponse = z.infer<typeof enqueueRenderResponseSchema>;

const renderStatusBase = z.object({
  renderId: z.string(),
  progress: z.number().min(0).max(1).nullable(),
  creditsReserved: z.number().int().nonnegative().nullable(),
  /**
   * ACCRUED-COST PROTOCOL (F2): mid-flight accrued cost, priced by the
   * farm from the node's raw measurements (elapsedMs/framesSoFar on
   * jobProgress) — nullable, and OPTIONAL so responses from a dispatch
   * predating the field still parse during the deploy window. NULL (never
   * zero) while a pre-F2 node renders: an old node reports no measurements
   * and "no figure" is not "free". Terminal money stays creditsSettled.
   */
  accruedCredits: z.number().int().nonnegative().nullable().optional(),
  /** When accruedCredits was last computed (dispatch-side timestamp). */
  accruedAt: isoDateSchema.optional(),
  /**
   * CANCEL-ACK WITNESS (F4): when the node acknowledged the dispatch's
   * cancel — sent AFTER the job task (teardown + purge) joined, never on
   * cancel-frame receipt. Nullable, and OPTIONAL so responses from a
   * dispatch predating the field still parse during the deploy window.
   * NULL forever on rows canceled by a pre-F4 node (no ack ever arrives).
   */
  cancelAckedAt: isoDateSchema.optional(),
  /**
   * The node-measured teardown duration (ms): cancel-frame receipt →
   * process tree dead + workdir purge done (F4). Nullable + optional for
   * the same deploy-window reason as cancelAckedAt.
   */
  cancelTeardownMs: z.number().int().nonnegative().nullable().optional(),
  error: z.string().nullable(),
  createdAt: isoDateSchema,
  completedAt: isoDateSchema,
  verification: verificationStatusSchema,
});
const nonCompleteStatus = renderStatusBase.extend({
  status: z.enum(['pending', 'assigned', 'rendering', 'failed', 'canceled']),
  outputUrl: z.null(),
  creditsSettled: z.number().int().nonnegative().nullable(),
});
const completeStatus = renderStatusBase.extend({
  status: z.literal('complete'),
  progress: z.literal(1),
  /**
   * Farm-hosted short-lived link to the output. NULL when the output was
   * delivered to the caller's own storage (`outputDelivered: true`).
   */
  outputUrl: z.string().url().nullable(),
  /**
   * True when the file went to the caller's storage (the enqueue `output`
   * destination); outputUrl is then null. Optional: absent on dispatches
   * predating output destinations — read absent as false.
   */
  outputDelivered: z.boolean().optional(),
  // packet-48 OWED: rows completed before measured settlement existed
  // (pre-migration-0016) settle nothing — null, not zero.
  creditsSettled: z.number().int().nonnegative().nullable(),
  /**
   * MEASURED object size (dispatch HEADs the output before completing the
   * job). Nullable — mirrors the nullable column for rows whose HEAD
   * reported no size — never optional: the R2 deploy-window hedge is gone
   * (no legacy dispatches matter). `renderStillOnFarm` requires a NUMBER
   * and throws a client-kind error on null.
   */
  outputSizeInBytes: z.number().int().nonnegative().nullable(),
});
export const renderStatusResponseSchema = z.discriminatedUnion('status', [completeStatus, nonCompleteStatus]);
export type RenderStatusResponse = z.infer<typeof renderStatusResponseSchema>;

export const cancelRenderResponseSchema = z.object({renderId: z.string(), status: z.literal('canceled')});
export type CancelRenderResponse = z.infer<typeof cancelRenderResponseSchema>;

export const balanceResponseSchema = z.object({
  balance: z.number().int(),
  holds: z.number().int().nonnegative(),
  available: z.number().int(),
});
export type BalanceResponse = z.infer<typeof balanceResponseSchema>;

export const bundleUploadRequestSchema = z.object({
  sha256: sha256Schema,
  remotionVersion: remotionVersionSchema,
  sizeBytes: z.number().int().positive(),
});
export type BundleUploadRequest = z.infer<typeof bundleUploadRequestSchema>;
export const bundleUploadResponseSchema = z.object({
  sha256: sha256Schema,
  uploadUrl: z.string().url().nullable(),
  expiresAt: z.string().datetime().nullable(),
  alreadyRegistered: z.boolean(),
});
export type BundleUploadResponse = z.infer<typeof bundleUploadResponseSchema>;

export const latestBundleResponseSchema = z.object({sha256: sha256Schema});
export type LatestBundleResponse = z.infer<typeof latestBundleResponseSchema>;

export const workerAvailabilityResponseSchema = z.object({anyConnected: z.boolean()});
export type WorkerAvailabilityResponse = z.infer<typeof workerAvailabilityResponseSchema>;
export const bundleCompleteResponseSchema = z.object({
  sha256: sha256Schema,
  remotionVersion: remotionVersionSchema,
  registered: z.literal(true),
});
export type BundleCompleteResponse = z.infer<typeof bundleCompleteResponseSchema>;

export const versionsResponseSchema = z.object({
  supportedRemotionVersions: z.array(z.object({
    remotionVersion: remotionVersionSchema,
    payloadVersion: z.string().min(1),
  })),
});
export type VersionsResponse = z.infer<typeof versionsResponseSchema>;

export const webhookEndpointSchema = z.object({
  id: z.string(), url: z.string().url(), isActive: z.boolean(), createdAt: isoDateSchema,
});
export const webhookListResponseSchema = z.object({endpoints: z.array(webhookEndpointSchema)});
export const webhookCreateRequestSchema = z.object({url: z.string().url()});
export const webhookCreateResponseSchema = webhookEndpointSchema.extend({secret: z.string().startsWith('whsec_')});
export const webhookUpdateRequestSchema = z.object({url: z.string().url().optional(), isActive: z.boolean().optional()}).refine((value) => Object.keys(value).length > 0);
export const webhookDeleteResponseSchema = z.object({deleted: z.literal(true)});
export type WebhookEndpoint = z.infer<typeof webhookEndpointSchema>;

export const webhookEventSchema = z.object({
  event: z.enum(['render.complete', 'render.failed', 'render.canceled', 'render.verification']),
  renderId: z.string(),
  status: z.enum(['complete', 'failed', 'canceled']),
  outputUrl: z.string().url().nullable(),
  error: z.string().nullable(),
  creditsReserved: z.number().int().nonnegative().nullable(),
  creditsSettled: z.number().int().nonnegative().nullable(),
  verification: verificationStatusSchema,
  composition: z.object({
    width: z.number().int().positive(),
    height: z.number().int().positive(),
    fps: z.number().positive(),
    durationFrames: z.number().int().positive(),
    // Nullable for still jobs (FARM-STILL): a still has no video codec —
    // the honest value is null, never a fake 'h264'. Not optional: dispatch
    // always sends the key (the R2 deploy-window hedge is gone).
    codec: z.enum(['h264', 'vp8']).nullable(),
  }),
  ts: z.string().datetime(),
});
export type WebhookEvent = z.infer<typeof webhookEventSchema>;

export const apiErrorSchema = z.object({
  error: z.string(),
  code: z.string().optional(),
  supportedRemotionVersions: z.array(z.string()).optional(),
}).passthrough();

// ── Model tasks (decent 0.1.0) ──────────────────────────────────────────────
//
// A task job runs a model task (for example photo to splat) on the farm for
// every item of one job: up to 200 items, each with the tenant's own
// presigned GET (the input) and presigned PUTs (the named outputs) into the
// tenant's storage. Nothing passes through farm storage. The farm checks the
// full rules (id and output name formats, public https hosts, lengths); these
// schemas check the shape before sending.

/** An item id: lowercase letters, digits, `.`, `_`, `-`; at most 64 characters. */
export const TASK_ITEM_ID = /^[a-z0-9][a-z0-9._-]{0,63}$/;

export const taskItemSchema = z.object({
  id: z.string().regex(TASK_ITEM_ID),
  inputGetUrl: z.string().url().startsWith('https://'),
  outputPutUrls: z
    .record(z.string().regex(TASK_ITEM_ID), z.string().url().startsWith('https://'))
    .refine((o) => Object.keys(o).length >= 1 && Object.keys(o).length <= 8, {message: '1 to 8 outputs'}),
});
export type TaskItem = z.infer<typeof taskItemSchema>;

export const submitTaskRequestSchema = z.object({
  /** `name@version`, for example `photo-splat-layers@1`. */
  task: z.string().regex(/^[a-z0-9][a-z0-9.-]*@[0-9]+$/),
  /** Interactive jobs (a customer waiting) go before batch jobs. Default batch. */
  priority: z.enum(['interactive', 'batch']).optional(),
  params: z.record(z.string(), z.string().max(1024)).optional(),
  items: z
    .array(taskItemSchema)
    .min(1)
    .max(200)
    .refine((items) => new Set(items.map((i) => i.id)).size === items.length, {message: 'item ids must be unique'}),
});
export type SubmitTaskRequest = z.infer<typeof submitTaskRequestSchema>;

export const submitTaskResponseSchema = z.object({
  taskJobId: z.string(),
  status: z.literal('pending'),
  creditsReserved: z.number().int().nonnegative(),
});
export type SubmitTaskResponse = z.infer<typeof submitTaskResponseSchema>;

export const taskItemResultSchema = z.object({
  id: z.string(),
  ok: z.boolean(),
  error: z.string().optional(),
});
export type TaskItemResult = z.infer<typeof taskItemResultSchema>;

export const taskStatusResponseSchema = z.object({
  taskJobId: z.string(),
  task: z.string(),
  priority: z.enum(['interactive', 'batch']),
  status: z.enum(['pending', 'assigned', 'running', 'complete', 'failed', 'canceled']),
  itemCount: z.number().int().positive(),
  itemsDone: z.number().int().nonnegative(),
  /** One result per item once complete; null before. */
  results: z.array(taskItemResultSchema).nullable(),
  creditsReserved: z.number().int().nonnegative(),
  creditsSettled: z.number().int().nonnegative().nullable(),
  wallMs: z.number().int().nonnegative().nullable(),
  error: z.string().nullable(),
  createdAt: z.string().nullable(),
  completedAt: z.string().nullable(),
});
export type TaskStatusResponse = z.infer<typeof taskStatusResponseSchema>;

export const cancelTaskResponseSchema = z.object({taskJobId: z.string(), status: z.literal('canceled')});
export type CancelTaskResponse = z.infer<typeof cancelTaskResponseSchema>;
