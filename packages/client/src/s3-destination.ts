/**
 * OUTPUT DESTINATION — sign the two links the farm needs to deliver a
 * finished render into the CALLER's own S3/R2 bucket.
 *
 * Signing is local AWS SigV4 query signing over Web Crypto (`crypto.subtle`,
 * HMAC-SHA256), so it runs unchanged in Node, Bun and Workers with no SDK
 * dependency.
 */

/** The two links for exactly one object, as `enqueueRender({output})` takes them. */
export type OutputDestination = {
  /** Presigned PUT for the object (SignedHeaders=host, UNSIGNED-PAYLOAD). */
  uploadUrl: string;
  /** Presigned GET for the same object; dispatch reads it with `Range: bytes=0-0`. */
  checkUrl: string;
};

export type S3DestinationOptions = {
  /** Storage endpoint origin, e.g. `https://<account>.r2.cloudflarestorage.com`. Must be https. */
  endpoint: string;
  bucket: string;
  /** Object key; `/` separates path segments. */
  key: string;
  accessKeyId: string;
  secretAccessKey: string;
  /** SigV4 region. Default `'auto'` (R2). */
  region?: string;
  /** Link lifetime in seconds. Default 24 h; capped at 604800 (7 days, the SigV4 maximum). */
  expiresInSeconds?: number;
  /** `true` (default): `${endpoint}/${bucket}/${key}`. `false`: `https://${bucket}.${host}/${key}`. */
  forcePathStyle?: boolean;
  /** Signing time — injectable for tests. Default `new Date()`. */
  now?: Date;
};

/** SigV4 presigned-URL lifetime ceiling (7 days). */
export const MAX_PRESIGN_EXPIRES_SECONDS = 604800;

const encoder = new TextEncoder();

/** RFC 3986 encoding as SigV4 wants it: only A-Z a-z 0-9 - _ . ~ stay literal. */
function rfc3986(value: string): string {
  return encodeURIComponent(value).replace(/[!'()*]/g, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`);
}

/** Encode an S3 object key: every segment RFC 3986-encoded, `/` kept. */
function encodeKey(key: string): string {
  return key.split('/').map(rfc3986).join('/');
}

function toHex(buffer: ArrayBuffer): string {
  return Array.from(new Uint8Array(buffer), (b) => b.toString(16).padStart(2, '0')).join('');
}

async function sha256Hex(value: string): Promise<string> {
  return toHex(await crypto.subtle.digest('SHA-256', encoder.encode(value)));
}

async function hmac(key: ArrayBuffer | Uint8Array, value: string): Promise<ArrayBuffer> {
  const cryptoKey = await crypto.subtle.importKey('raw', key as BufferSource, {name: 'HMAC', hash: 'SHA-256'}, false, ['sign']);
  return crypto.subtle.sign('HMAC', cryptoKey, encoder.encode(value));
}

function amzDate(now: Date): string {
  // 2013-05-24T00:00:00.000Z → 20130524T000000Z
  return now.toISOString().replace(/[-:]/g, '').replace(/\.\d{3}/, '');
}

async function presign(
  method: 'GET' | 'PUT',
  base: {host: string; origin: string; path: string},
  options: Required<Pick<S3DestinationOptions, 'accessKeyId' | 'secretAccessKey' | 'region'>> & {expires: number; now: Date},
): Promise<string> {
  const datetime = amzDate(options.now);
  const date = datetime.slice(0, 8);
  const scope = `${date}/${options.region}/s3/aws4_request`;
  const params: Array<[string, string]> = [
    ['X-Amz-Algorithm', 'AWS4-HMAC-SHA256'],
    ['X-Amz-Credential', `${options.accessKeyId}/${scope}`],
    ['X-Amz-Date', datetime],
    ['X-Amz-Expires', String(options.expires)],
    ['X-Amz-SignedHeaders', 'host'],
  ];
  const query = params
    .map(([k, v]) => [rfc3986(k), rfc3986(v)] as const)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([k, v]) => `${k}=${v}`)
    .join('&');
  const canonicalRequest = [method, base.path, query, `host:${base.host}`, '', 'host', 'UNSIGNED-PAYLOAD'].join('\n');
  const stringToSign = ['AWS4-HMAC-SHA256', datetime, scope, await sha256Hex(canonicalRequest)].join('\n');
  let signingKey = await hmac(encoder.encode(`AWS4${options.secretAccessKey}`), date);
  for (const part of [options.region, 's3', 'aws4_request']) signingKey = await hmac(signingKey, part);
  const signature = toHex(await hmac(signingKey, stringToSign));
  return `${base.origin}${base.path}?${query}&X-Amz-Signature=${signature}`;
}

/**
 * Sign an output destination in the caller's own S3-compatible bucket (R2,
 * S3, MinIO, …) for {@link renderMediaOnFarm} / {@link renderStillOnFarm}
 * `output`.
 *
 * **Your storage keys never leave your process.** Both links are signed
 * locally; only the two signed URLs go to the farm, and each grants exactly
 * one operation (PUT or GET) on exactly one object until it expires. The
 * untrusted render node sees the PUT link only.
 *
 * - `uploadUrl`: presigned PUT, `X-Amz-SignedHeaders=host` with
 *   `UNSIGNED-PAYLOAD` — the node's plain PUT may send any `content-type`
 *   (video/mp4, video/webm, image/png) and `content-length`.
 * - `checkUrl`: presigned GET for the same object — dispatch reads it with
 *   `Range: bytes=0-0` to confirm the file exists and learn its size.
 *
 * Expiry defaults to 24 h and is capped at 7 days (604800 s).
 */
export async function s3Destination(options: S3DestinationOptions): Promise<OutputDestination> {
  const endpoint = new URL(options.endpoint);
  if (endpoint.protocol !== 'https:') throw new TypeError('s3Destination: endpoint must be https://');
  if (!options.bucket) throw new TypeError('s3Destination: bucket is required');
  if (endpoint.pathname !== '/' || endpoint.search || endpoint.hash) {
    throw new TypeError('s3Destination: endpoint must be an origin only (no path or query); put the folder in key');
  }
  // Leading slashes are dropped; a key that is ONLY slashes would sign the
  // bucket itself (PUT = create bucket, GET = list objects), so refuse it.
  const objectKey = (options.key ?? '').replace(/^\/+/, '');
  if (!objectKey) throw new TypeError('s3Destination: key is required');
  const region = options.region ?? 'auto';
  const requested = options.expiresInSeconds ?? 24 * 3600;
  if (!Number.isFinite(requested) || requested < 1) throw new RangeError('s3Destination: expiresInSeconds must be >= 1');
  const expires = Math.min(Math.floor(requested), MAX_PRESIGN_EXPIRES_SECONDS);
  const encodedKey = encodeKey(objectKey);
  const forcePathStyle = options.forcePathStyle ?? true;
  const host = forcePathStyle ? endpoint.host : `${options.bucket}.${endpoint.host}`;
  const base = {
    host,
    origin: `https://${host}`,
    path: forcePathStyle ? `/${rfc3986(options.bucket)}/${encodedKey}` : `/${encodedKey}`,
  };
  const signing = {accessKeyId: options.accessKeyId, secretAccessKey: options.secretAccessKey, region, expires, now: options.now ?? new Date()};
  const [uploadUrl, checkUrl] = await Promise.all([presign('PUT', base, signing), presign('GET', base, signing)]);
  return {uploadUrl, checkUrl};
}

/** What `s3TaskItem` signs: one task item in the caller's own S3/R2 bucket. */
export type S3TaskItemOptions = Omit<S3DestinationOptions, 'key'> & {
  /** The item id the farm reports results under (lowercase, digits, `.`, `_`, `-`). */
  id: string;
  /** Key of the input object (for example the listing photo). */
  inputKey: string;
  /** Output name to the key it is written to, for example `{'scene.sog': 'l1/p1/scene.sog'}`. */
  outputKeys: Record<string, string>;
};

/**
 * Sign one MODEL TASK item (decent 0.1.0) in the caller's own bucket: a
 * presigned GET for the input and a presigned PUT per named output, for
 * `submitTask` / `runTaskOnFarm`. Runs in Workers, Node and Bun (Web Crypto
 * only). Give the links hours: a job can wait for a free Mac before it
 * runs (default 24 h, at most 7 days).
 */
export async function s3TaskItem(options: S3TaskItemOptions): Promise<{
  id: string;
  inputGetUrl: string;
  outputPutUrls: Record<string, string>;
}> {
  const {id, inputKey, outputKeys, ...storage} = options;
  const names = Object.keys(outputKeys);
  if (names.length === 0) throw new TypeError('s3TaskItem: at least one output is required');
  const [input, ...outputs] = await Promise.all([
    s3Destination({...storage, key: inputKey}),
    ...names.map((name) => s3Destination({...storage, key: outputKeys[name]!})),
  ]);
  return {
    id,
    inputGetUrl: input!.checkUrl,
    outputPutUrls: Object.fromEntries(names.map((name, i) => [name, outputs[i]!.uploadUrl])),
  };
}
