/**
 * OUTPUT DESTINATION — the caller names where the finished file lands.
 *
 * Pinned here:
 * - `enqueueRenderRequestSchema.output` is optional, https-only, <= 2048 chars;
 * - `renderMediaOnFarm` / `renderStillOnFarm` pass `output` through to the
 *   enqueue body and report `outputDelivered` with a null url;
 * - `s3Destination` reproduces the AWS SigV4 presigned-URL example from the
 *   S3 docs exactly, signs PUT and GET differently, and caps expiry at 7 days.
 */
import {afterEach, describe, expect, it, vi} from 'vitest';
import {FarmApiError, renderMediaOnFarm, renderStillOnFarm, s3Destination} from '../index.js';
import {enqueueRenderRequestSchema} from '../schemas.js';

const API = 'https://farm.test';
const auth = {apiUrl: API, apiKey: 'dk_test_secret'};
const response = (body: unknown, status = 200) => new Response(JSON.stringify(body), {status, headers: {'content-type': 'application/json'}});
afterEach(() => vi.restoreAllMocks());

const baseRequest = {
  bundleSha256: 'a'.repeat(64),
  compositionWidth: 1920,
  compositionHeight: 1080,
  fps: 30,
  durationFrames: 300,
};
const output = {
  uploadUrl: 'https://bucket.r2.test/renders/out.mp4?X-Amz-Signature=put',
  checkUrl: 'https://bucket.r2.test/renders/out.mp4?X-Amz-Signature=get',
};

describe('enqueue request output destination', () => {
  it('absent is fine and adds no key', () => {
    const parsed = enqueueRenderRequestSchema.parse(baseRequest);
    expect('output' in parsed).toBe(false);
  });

  it('accepts two https links', () => {
    expect(enqueueRenderRequestSchema.parse({...baseRequest, output}).output).toEqual(output);
  });

  it('rejects http:// links', () => {
    expect(enqueueRenderRequestSchema.safeParse({...baseRequest, output: {...output, uploadUrl: 'http://bucket.r2.test/out.mp4'}}).success).toBe(false);
    expect(enqueueRenderRequestSchema.safeParse({...baseRequest, output: {...output, checkUrl: 'http://bucket.r2.test/out.mp4'}}).success).toBe(false);
  });

  it('rejects links longer than 2048 chars, accepts exactly 2048', () => {
    const at = (length: number) => {
      const prefix = 'https://bucket.r2.test/o?x=';
      return prefix + 'a'.repeat(length - prefix.length);
    };
    expect(enqueueRenderRequestSchema.safeParse({...baseRequest, output: {...output, uploadUrl: at(2048)}}).success).toBe(true);
    expect(enqueueRenderRequestSchema.safeParse({...baseRequest, output: {...output, uploadUrl: at(2049)}}).success).toBe(false);
  });

  it('rejects a half destination', () => {
    expect(enqueueRenderRequestSchema.safeParse({...baseRequest, output: {uploadUrl: output.uploadUrl}}).success).toBe(false);
  });
});

describe('renderMediaOnFarm / renderStillOnFarm with output', () => {
  const pending = {renderId: 'job-1', status: 'pending', taskId: 'render-1', creditsReserved: 5};
  const delivered = {
    renderId: 'job-1', status: 'complete', progress: 1, outputUrl: null, outputDelivered: true,
    creditsReserved: 5, creditsSettled: 5, error: null, createdAt: null,
    completedAt: '2026-12-08T10:00:00.000Z', verification: 'passed', outputSizeInBytes: 1234,
  };

  it('passes output through to enqueue and reports a delivered result', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(response(pending, 202))
      .mockResolvedValueOnce(response(delivered));
    const result = await renderMediaOnFarm({...auth, ...baseRequest, codec: 'h264', kind: 'standard', tier: 'cloud', communityConsented: false, inputAssetKeys: [], compositionId: 'Main', output, pollIntervalMs: 0});
    expect(result).toMatchObject({outputUrl: null, outputDelivered: true, outputSizeInBytes: 1234});
    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(JSON.parse(String(init.body)).output).toEqual(output);
  });

  it('a complete status with neither outputUrl nor delivery is a named client error', async () => {
    vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(response(pending, 202))
      .mockResolvedValueOnce(response({...delivered, outputDelivered: undefined}));
    const error = await renderMediaOnFarm({...auth, ...baseRequest, codec: 'h264', kind: 'standard', tier: 'cloud', communityConsented: false, inputAssetKeys: [], compositionId: 'Main', pollIntervalMs: 0}).catch((e: unknown) => e);
    expect(error).toBeInstanceOf(FarmApiError);
    expect((error as FarmApiError).code).toBe('OUTPUT_MISSING');
  });

  it('renderStillOnFarm passes output and keeps the measured size when url is null', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(response(pending, 202))
      .mockResolvedValueOnce(response({...delivered, verification: 'pending'}));
    const result = await renderStillOnFarm({
      ...auth, ...baseRequest, inputProps: {}, frame: 3, output, pollIntervalMs: 0,
    });
    expect(result).toMatchObject({url: null, outputDelivered: true, sizeInBytes: 1234, frame: 3});
    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(JSON.parse(String(init.body)).output).toEqual(output);
  });
});

describe('s3Destination', () => {
  // AWS example: "Authenticating Requests: Using Query Parameters (AWS
  // Signature Version 4)" — GET examplebucket/test.txt, us-east-1.
  const awsExample = {
    endpoint: 'https://s3.amazonaws.com',
    bucket: 'examplebucket',
    key: 'test.txt',
    accessKeyId: 'AKIAIOSFODNN7EXAMPLE',
    secretAccessKey: 'wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY',
    region: 'us-east-1',
    expiresInSeconds: 86400,
    forcePathStyle: false,
    now: new Date('2013-05-24T00:00:00Z'),
  };

  it('reproduces the AWS SigV4 presigned GET example exactly', async () => {
    const {checkUrl} = await s3Destination(awsExample);
    expect(checkUrl).toBe(
      'https://examplebucket.s3.amazonaws.com/test.txt'
      + '?X-Amz-Algorithm=AWS4-HMAC-SHA256'
      + '&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request'
      + '&X-Amz-Date=20130524T000000Z'
      + '&X-Amz-Expires=86400'
      + '&X-Amz-SignedHeaders=host'
      + '&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404',
    );
  });

  it('PUT and GET sign differently for the same object', async () => {
    const {uploadUrl, checkUrl} = await s3Destination(awsExample);
    const sig = (url: string) => new URL(url).searchParams.get('X-Amz-Signature');
    expect(sig(uploadUrl)).toMatch(/^[0-9a-f]{64}$/);
    expect(sig(uploadUrl)).not.toBe(sig(checkUrl));
    expect(uploadUrl.split('?')[0]).toBe(checkUrl.split('?')[0]);
    expect(new URL(uploadUrl).searchParams.get('X-Amz-SignedHeaders')).toBe('host');
  });

  it('refuses a key of only slashes (would sign the bucket) and an endpoint with a path', async () => {
    await expect(s3Destination({...awsExample, key: '/'})).rejects.toThrow('key is required');
    await expect(s3Destination({...awsExample, key: '///'})).rejects.toThrow('key is required');
    await expect(s3Destination({...awsExample, endpoint: 'https://s3.amazonaws.com/prefix'})).rejects.toThrow('origin only');
    await expect(s3Destination({...awsExample, endpoint: 'https://s3.amazonaws.com/'})).resolves.toBeTruthy();
  });

  it('caps expiry at 7 days and defaults to 24 h', async () => {
    const capped = await s3Destination({...awsExample, expiresInSeconds: 30 * 24 * 3600});
    expect(new URL(capped.uploadUrl).searchParams.get('X-Amz-Expires')).toBe('604800');
    expect(new URL(capped.checkUrl).searchParams.get('X-Amz-Expires')).toBe('604800');
    const {expiresInSeconds: _ignored, ...rest} = awsExample;
    const byDefault = await s3Destination(rest);
    expect(new URL(byDefault.checkUrl).searchParams.get('X-Amz-Expires')).toBe('86400');
  });

  it('path style by default, region auto, key segments encoded with / kept, and passes the enqueue schema', async () => {
    const destination = await s3Destination({
      endpoint: 'https://acct.r2.cloudflarestorage.com/',
      bucket: 'renders',
      key: 'tenant a/job (1)/out+final.mp4',
      accessKeyId: 'AK',
      secretAccessKey: 'SK',
    });
    const url = new URL(destination.uploadUrl);
    expect(url.host).toBe('acct.r2.cloudflarestorage.com');
    expect(url.pathname).toBe('/renders/tenant%20a/job%20%281%29/out%2Bfinal.mp4');
    expect(url.searchParams.get('X-Amz-Credential')).toMatch(/^AK\/\d{8}\/auto\/s3\/aws4_request$/);
    expect(destination.uploadUrl).not.toContain('SK');
    expect(enqueueRenderRequestSchema.parse({...baseRequest, output: destination}).output).toEqual(destination);
  });

  it('refuses a non-https endpoint', async () => {
    await expect(s3Destination({...awsExample, endpoint: 'http://s3.amazonaws.com'})).rejects.toThrow(/https/);
  });
});
