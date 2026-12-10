import {afterEach, describe, expect, it, vi} from 'vitest';
import {
  FarmApiError,
  cancelTask,
  getTaskProgress,
  isTransientFarmError,
  renderMediaOnFarm,
  runTaskOnFarm,
  submitTask,
} from '../index.js';

vi.mock('@remotion/bundler', () => ({bundle: vi.fn()}));

const API = 'https://farm.test';
const auth = {apiUrl: API, apiKey: 'dk_test_secret'};
const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), {status, headers: {'content-type': 'application/json'}});

const items = (n: number) =>
  Array.from({length: n}, (_, i) => ({
    id: `p${i}`,
    inputGetUrl: `https://store.example.com/in/p${i}.jpg?sig=x`,
    outputPutUrls: {'scene.sog': `https://store.example.com/out/p${i}.sog?sig=y`},
  }));

const status = (over: Record<string, unknown> = {}) => ({
  taskJobId: 'task-1', task: 'photo-splat-layers@1', priority: 'interactive', status: 'running',
  itemCount: 2, itemsDone: 0, results: null, creditsReserved: 4, creditsSettled: null, wallMs: null,
  error: null, createdAt: null, completedAt: null, ...over,
});

const submitted = () => json({taskJobId: 'task-1', status: 'pending', creditsReserved: 4}, 202);
const cancels = (m: {mock: {calls: unknown[][]}}) =>
  m.mock.calls.filter(([u, i]) => String(u).endsWith('/cancel') && (i as RequestInit)?.method === 'POST').length;

afterEach(() => vi.restoreAllMocks());

describe('model tasks', () => {
  it('submitTask posts the job and never sends the key in the body', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValueOnce(submitted());
    const res = await submitTask({...auth, task: 'photo-splat-layers@1', priority: 'interactive', items: items(2)});
    expect(res).toEqual({taskJobId: 'task-1', status: 'pending', creditsReserved: 4});
    const [url, init] = fetchMock.mock.calls[0]!;
    expect(url).toBe(`${API}/api/v1/tasks`);
    const body = JSON.parse(String((init as RequestInit).body));
    expect(body).toEqual({task: 'photo-splat-layers@1', priority: 'interactive', items: items(2)});
    expect(JSON.stringify(body)).not.toContain('dk_test');
    expect((init as RequestInit).headers).toMatchObject({authorization: 'Bearer dk_test_secret'});
  });

  it('submitTask refuses a malformed job before sending it', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch');
    const bad = [
      {task: 'photo-splat-layers@1', items: []},
      {task: 'photo-splat-layers@1', items: [...items(1), ...items(1)]},
      {task: 'photo-splat-layers@1', items: items(1).map((i) => ({...i, inputGetUrl: 'http://store.example.com/a.jpg'}))},
      {task: 'photo-splat-layers@1', items: items(1).map((i) => ({...i, id: 'P 1'}))},
      {task: 'Splat', items: items(1)},
    ];
    for (const b of bad) await expect(submitTask({...auth, ...b} as never)).rejects.toThrow();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('submitTask surfaces the farm error code (no retry)', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch').mockResolvedValueOnce(
      json({error: 'Insufficient credits', code: 'INSUFFICIENT_CREDITS', required: 4, available: 1}, 402),
    );
    const error = await submitTask({...auth, task: 'photo-splat-layers@1', items: items(2)}).catch((e) => e);
    expect(error).toBeInstanceOf(FarmApiError);
    expect(error.status).toBe(402);
    expect(error.code).toBe('INSUFFICIENT_CREDITS');
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('runTaskOnFarm resolves with partial failures as a result, not an error', async () => {
    vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(submitted())
      .mockResolvedValueOnce(json(status({itemsDone: 1})))
      .mockResolvedValueOnce(json(status({
        status: 'complete', itemsDone: 1, creditsSettled: 2, wallMs: 9000,
        results: [{id: 'p0', ok: true}, {id: 'p1', ok: false, error: 'bad photo'}],
      })));
    const progress: number[] = [];
    const result = await runTaskOnFarm({
      ...auth, task: 'photo-splat-layers@1', items: items(2), pollIntervalMs: 0,
      onProgress: (s) => progress.push(s.itemsDone),
    });
    expect(result).toEqual({
      taskJobId: 'task-1',
      results: [{id: 'p0', ok: true}, {id: 'p1', ok: false, error: 'bad photo'}],
      succeeded: ['p0'],
      failed: [{id: 'p1', error: 'bad photo'}],
      creditsSettled: 2,
      wallMs: 9000,
    });
    expect(progress).toEqual([1, 1]);
  });

  it('runTaskOnFarm throws TASK_FAILED with the status when the job failed', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(submitted())
      .mockResolvedValueOnce(json(status({status: 'failed', error: 'No Mac for this task became available'})));
    const error = await runTaskOnFarm({...auth, task: 'photo-splat-layers@1', items: items(2), pollIntervalMs: 0}).catch((e) => e);
    expect(error.code).toBe('TASK_FAILED');
    expect(error.kind).toBe('client');
    expect(error.message).toBe('No Mac for this task became available');
    expect(cancels(fetchMock)).toBe(0);
  });

  it('a poll that hits a farm redeploy is retried, not fatal', async () => {
    vi.useFakeTimers({shouldAdvanceTime: true, advanceTimeDelta: 50});
    try {
      vi.spyOn(globalThis, 'fetch')
        .mockResolvedValueOnce(submitted())
        .mockResolvedValueOnce(json({error: 'Service Unavailable'}, 503))
        .mockRejectedValueOnce(new TypeError('fetch failed'))
        .mockResolvedValueOnce(json(status({status: 'complete', results: [{id: 'p0', ok: true}, {id: 'p1', ok: true}], creditsSettled: 4})));
      const promise = runTaskOnFarm({...auth, task: 'photo-splat-layers@1', items: items(2), pollIntervalMs: 0});
      await vi.advanceTimersByTimeAsync(5000);
      const result = await promise;
      expect(result.succeeded).toEqual(['p0', 'p1']);
    } finally {
      vi.useRealTimers();
    }
  });

  it('a poll that keeps failing gives up after the retries, and a 4xx is not retried', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(submitted())
      .mockResolvedValueOnce(json({error: 'Not found', code: 'NOT_FOUND'}, 404));
    const error = await runTaskOnFarm({...auth, task: 'photo-splat-layers@1', items: items(2), pollIntervalMs: 0}).catch((e) => e);
    expect(error.status).toBe(404);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(isTransientFarmError(new FarmApiError(503, 'x'))).toBe(true);
    expect(isTransientFarmError(new FarmApiError(503, 'x', undefined, undefined, 'client'))).toBe(false);
    expect(isTransientFarmError(new FarmApiError(400, 'x'))).toBe(false);
    expect(isTransientFarmError(new TypeError('fetch failed'))).toBe(true);
    const aborted = new AbortController();
    aborted.abort();
    expect(isTransientFarmError(new TypeError('fetch failed'), aborted.signal)).toBe(false);
  });

  it('runTaskOnFarm cancels the job it stops waiting for (timeout)', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(submitted())
      .mockResolvedValueOnce(json(status()))
      .mockResolvedValueOnce(json({taskJobId: 'task-1', status: 'canceled'}));
    const error = await runTaskOnFarm({...auth, task: 'photo-splat-layers@1', items: items(2), pollIntervalMs: 0, timeoutMs: 0}).catch((e) => e);
    expect(error.code).toBe('TASK_TIMEOUT');
    expect(cancels(fetchMock)).toBe(1);
  });

  it('getTaskProgress and cancelTask hit the task routes', async () => {
    const fetchMock = vi.spyOn(globalThis, 'fetch')
      .mockResolvedValueOnce(json(status()))
      .mockResolvedValueOnce(json({taskJobId: 'task-1', status: 'canceled'}));
    expect((await getTaskProgress({...auth, taskJobId: 'task-1'})).status).toBe('running');
    expect(await cancelTask({...auth, taskJobId: 'task-1'})).toEqual({taskJobId: 'task-1', status: 'canceled'});
    expect(fetchMock.mock.calls.map(([u]) => String(u))).toEqual([`${API}/api/v1/tasks/task-1`, `${API}/api/v1/tasks/task-1/cancel`]);
  });
});

describe('render polling', () => {
  it('renderMediaOnFarm survives one 502 while polling', async () => {
    vi.useFakeTimers({shouldAdvanceTime: true, advanceTimeDelta: 50});
    try {
      vi.spyOn(globalThis, 'fetch')
        .mockResolvedValueOnce(json({renderId: 'job-1', status: 'pending', taskId: 'render-1', creditsReserved: 5}, 202))
        .mockResolvedValueOnce(json({error: 'Bad Gateway'}, 502))
        .mockResolvedValueOnce(json({renderId: 'job-1', status: 'complete', progress: 1, outputUrl: 'https://cdn.test/v.mp4', creditsReserved: 5, creditsSettled: 5, error: null, createdAt: null, completedAt: null, verification: 'passed', outputSizeInBytes: 1}));
      const promise = renderMediaOnFarm({
        ...auth, bundleSha256: 'a'.repeat(64), inputProps: {}, compositionId: 'Main',
        compositionWidth: 1080, compositionHeight: 1920, fps: 30, durationFrames: 90, codec: 'h264', pollIntervalMs: 0,
      });
      await vi.advanceTimersByTimeAsync(3000);
      expect((await promise).outputUrl).toBe('https://cdn.test/v.mp4');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('s3TaskItem', () => {
  it('signs a GET for the input and a PUT per output, in the caller bucket', async () => {
    const {s3TaskItem} = await import('../index.js');
    const item = await s3TaskItem({
      endpoint: 'https://acct.r2.cloudflarestorage.com', bucket: 'kommerz-ads',
      accessKeyId: 'AKID', secretAccessKey: 'secret', expiresInSeconds: 6 * 3600,
      now: new Date('2026-12-10T12:00:00Z'),
      id: 'p1', inputKey: 'listing-1/photos/p1.jpg',
      outputKeys: {'scene.sog': 'listing-1/splat/p1/scene.sog', 'meta.json': 'listing-1/splat/p1/meta.json'},
    });
    expect(item.id).toBe('p1');
    const input = new URL(item.inputGetUrl);
    expect(input.pathname).toBe('/kommerz-ads/listing-1/photos/p1.jpg');
    expect(input.searchParams.get('X-Amz-Expires')).toBe('21600');
    expect(Object.keys(item.outputPutUrls)).toEqual(['scene.sog', 'meta.json']);
    expect(new URL(item.outputPutUrls['scene.sog']!).pathname).toBe('/kommerz-ads/listing-1/splat/p1/scene.sog');
    // The GET and the PUT for different objects carry different signatures.
    expect(input.searchParams.get('X-Amz-Signature')).not.toBe(new URL(item.outputPutUrls['scene.sog']!).searchParams.get('X-Amz-Signature'));
    expect(item.inputGetUrl).not.toContain('secret');
  });
});
