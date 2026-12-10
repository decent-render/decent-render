# @decent-render/client

Type-safe Remotion farm client. It uses the public HTTP API only: no database or object-storage credentials.

```bash
bun add @decent-render/client @remotion/bundler
```

```ts
import {bundleAndUpload, renderMediaOnFarm} from '@decent-render/client';

const auth = {apiKey: process.env.DECENT_API_KEY!};
const uploaded = await bundleAndUpload({
  ...auth,
  entryPoint: './src/remotion/index.ts',
  remotionVersion: '4.0.548',
});
const result = await renderMediaOnFarm({
  ...auth,
  bundleSha256: uploaded.sha256,
  compositionId: 'Main',
  inputProps: {},
  compositionWidth: 1920,
  compositionHeight: 1080,
  fps: 30,
  durationFrames: 90,
  codec: 'h264',
});
console.log(result.outputUrl);
console.log(result.verification); // pending, passed, or flagged
```

## Your own storage (`output`)

Like Remotion Lambda's `outName`, you can say where the finished file lands.
The farm then keeps no copy. A render runs on someone's Mac, so you never hand
over storage keys: `s3Destination()` signs two links for exactly one object,
in your own process, and only the links travel.

```ts
import {renderMediaOnFarm, s3Destination} from '@decent-render/client';

const output = await s3Destination({
  endpoint: 'https://<account>.r2.cloudflarestorage.com', // any S3-compatible store
  bucket: 'renders',
  key: 'videos/main.mp4',
  accessKeyId: process.env.R2_ACCESS_KEY_ID!,
  secretAccessKey: process.env.R2_SECRET_ACCESS_KEY!,
  // region 'auto' (R2), expiresInSeconds 24 h (max 7 days), path style by default
});
const result = await renderMediaOnFarm({...auth, /* as above */ output});
result.outputDelivered; // true: the file is in your bucket
result.outputUrl;       // null: the farm holds no file
```

- `uploadUrl` is a signed PUT; the Mac uploads with one plain PUT
  (`content-type` and `content-length` only). The link must stay valid through
  queue time and the render, so give long renders a longer `expiresInSeconds`.
- `checkUrl` is a signed GET for the same object; the farm reads only its size
  (`Range: bytes=0-0`). Both links must name the same object.
- Both links must be https to a public host.
- Billing: a render is charged once the Mac's upload to your storage
  succeeded. Cancelling while it is rendering is charged for the work done;
  cancelling before it starts is free.
- Without `output` the farm stores the file and `outputUrl` is a short-lived
  link (the old model, being phased out).

You can also pass your own `{uploadUrl, checkUrl}` from any signer.

## Model tasks (decent 0.1.0): photo to splat

A model task runs a model on the farm for every item of one job, for
example every photo of one listing turned into a splat scene. One job per
listing (1 to 200 items); the farm loads the model once.

Photos never pass through the farm: each item names a presigned GET for its
input and a presigned PUT per output, in **your** storage. The Mac fetches
and writes them directly. `s3TaskItem()` signs those links for an S3 or R2
bucket (Web Crypto only, so it runs in a Worker):

```ts
import {runTaskOnFarm, s3TaskItem} from '@decent-render/client';

const storage = {endpoint: 'https://<account>.r2.cloudflarestorage.com', bucket: 'my-bucket',
  accessKeyId: env.R2_ACCESS_KEY_ID, secretAccessKey: env.R2_SECRET_ACCESS_KEY, expiresInSeconds: 6 * 3600};

const items = await Promise.all(photos.map((key, i) => s3TaskItem({
  ...storage, id: `p${i}`, inputKey: key,
  outputKeys: {'scene.sog': `${listing}/splat/p${i}.sog`, 'meta.json': `${listing}/splat/p${i}.json`},
})));

const result = await runTaskOnFarm({apiKey, task: 'photo-splat-layers@1', priority: 'interactive', items});
// result.succeeded: ['p0', 'p2', ...]; result.failed: [{id: 'p1', error: 'bad input: ...'}]
```

- **Outputs of `photo-splat-layers@1`:** `scene.sog` (the splat scene, 2 to 4
  MB, for Spark), `meta.json` (`camera {w, h, vfov, pivot, cx, cy}`, splat
  counts, timings, model ids), `preview.jpg`. Ask only for what you use.
  Param: `maxSide` (256 to 2048, default 1152).
- **Price:** 2 credits per photo that succeeds. Credits for every item are
  held at submit; failed items, and failed or canceled jobs, cost nothing.
- **Time:** about 5 s per photo on an 8 GB Mac mini beside a render; the
  first job after a new runner version takes about 30 s longer.
- **Partial results are results:** `runTaskOnFarm` resolves when the job
  completes, even if some items failed. It throws `TASK_FAILED` (nothing
  could be done, or the job ran out of attempts or time), `TASK_CANCELED`, or
  `TASK_TIMEOUT` (it then cancels the job).
- **Priority:** `interactive` (a customer waiting) goes before `batch`.
- **Failures you do not have to handle:** a farm redeploy or a dropped
  connection while waiting is retried (`pollRetries`, default 5). A Mac that
  disappears mid-job: the farm runs the job again elsewhere (at most 3
  attempts in all).
- **Not retried:** `submitTask` itself, so a lost answer never submits a
  listing twice. On a network error, check before resubmitting.

Lower-level: `submitTask()`, `getTaskProgress()`, `cancelTask()`.

## Functions

Public functions:

- `s3Destination()` — see above.

- `bundleAndUpload()` — validates `remotionVersion` (strict semver,
  `major.minor.patch`) BEFORE archiving; a malformed version throws a
  `FarmApiError` with `kind: 'client'` and no fs/network work done.
- `renderMediaOnFarm()` — a status poll that fails transiently (a farm
  redeploy, a dropped connection, 429/502/503/504) is retried (`pollRetries`,
  default 5) instead of failing the wait.
- `renderStillOnFarm()` — ONE frame of the composition as a **lossless PNG**
  (FARM-STILL): `renderStillOnFarm({apiKey, bundleSha256, inputProps, frame,
  compositionId?, chromiumOptions?, compositionWidth, compositionHeight,
  fps, durationFrames, kind?, selfRender?, output?})` → `{url, outputDelivered,
  sizeInBytes, renderId, frame, verification, creditsSettled}` (`url` is null
  when the PNG went to your `output`). Same route, schema and
  walk-away-cancel contract as `renderMediaOnFarm`; `durationFrames` is the
  composition's REAL duration (`frame` must be < it — the schema refuses
  otherwise, on the client AND the farm). `verification` stays `pending` —
  no off-node referee exists, so re-verify the PNG yourself (sha256 +
  parity). `chromiumOptions.gl` is honored only as `'angle'` today; other
  values are refused before any network call.
- `enqueueRender()` — enqueue a render and return immediately with its
  `renderId`; poll with `getRenderProgress()` and cancel with
  `cancelRender()`. `renderMediaOnFarm()` is this loop done for you. Accepts
  the optional `still: {frame, format: 'png'}` directive (FARM-STILL) to
  enqueue a single-frame PNG job.
- `getRenderProgress()`
- `cancelRender()`
- `getBalance()`
- `getLatestBundle()`
- `getWorkerAvailability()` — which workers behind an `operator` are
  currently available.
- `getVersions()`
- `verifyWebhookSignature()` — HMAC check **and** a replay window: deliveries whose
  `X-Decent-Timestamp` is more than `toleranceSeconds` (default 300) from now are
  rejected before the signature is compared. Dedupe retries on `X-Decent-Delivery-Id`.
- `listWebhooks()`, `createWebhook()`, `updateWebhook()`, `deleteWebhook()`

`renderMediaOnFarm()` cancels what it abandons: if its `timeoutMs` (default
30 minutes) elapses or the `signal` you pass aborts, it POSTs the render's
cancel endpoint before throwing, so the farm stops rendering (and billing) a
job nobody is waiting for. The cancel is best-effort and never masks the
original timeout/abort error. Renders that finish, fail, or get canceled on
their own are left alone; a network error while polling does not cancel
either, because the render may still complete — use `getRenderProgress()` or
`cancelRender()` with the `renderId` to resume or stop it yourself.

`getVersions()` returns the active farm-managed runner matrix. Unsupported
bundle registration or enqueue requests fail with
`UNSUPPORTED_REMOTION_VERSION` and the supported version names. Completed
renders expose their output immediately (a link, or `outputDelivered: true`
for your own storage); verification can later be `passed` or `flagged` without
removing it. A complete status with neither throws `OUTPUT_MISSING`. On complete statuses
`creditsSettled` is `number | null` — null when the job completed before
measured settlement existed (pre-migration-0016 rows), not a zero.

`@remotion/bundler` is an optional peer dependency used only by `bundleAndUpload()`. The package's only runtime dependency is Zod. Response types are inferred from the exported Zod schemas that the farm handlers also use.

Exported alongside the functions: the `FarmApiError` class — thrown for every
non-2xx API response, carrying the HTTP `status`, the farm's error `code`, and
the raw `details` body; the per-call option/result types (`GetRenderProgressOptions`,
`CancelRenderOptions`, `RenderMediaOnFarmOptions`, `RenderMediaOnFarmResult`,
`EnqueueRenderOptions`, `BundleAndUploadOptions`, `BundleAndUploadResult`);
and a re-export of the response/request TYPES the function signatures use.

**`FarmApiError.kind`** — `'http' | 'client'` tells you where an error came
from. `kind: 'http'` means `status` is a REAL HTTP status code from a farm or
storage response. `kind: 'client'` means the failure happened off the HTTP
path (poll timeout, abort, a terminal render state delivered inside a 200
poll, a client-side precondition like the `remotionVersion` check) and the
`status` is SYNTHETIC — an HTTP-shaped hint no server sent. Use the
`isFarmApiError(e)` type guard to distinguish these from other errors.

**`./schemas` subpath** — the Zod request/response schemas are importable
from `@decent-render/client/schemas`. The root entry point no longer
re-exports them: it exports only the response/request types the function
signatures use. If you imported schemas from the root, move those imports to
the subpath.
