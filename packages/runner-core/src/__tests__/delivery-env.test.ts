/**
 * driffs SDK-A2 — the job's per-attempt delivery env (jobAssign
 * `delivery.envVariables`) reaches every Remotion call the runner makes
 * (selectComposition, renderMedia, renderStill), so the render page can fetch
 * its granted artifacts; it is never logged; and a job without delivery
 * passes no envVariables at all (byte-identical to before).
 */

/**
 * FARM-STILL — the still branch of renderJob.
 *
 * Contract pinned here:
 * - a job with `still` renders ONE frame via the injected renderStill and
 *   writes `still-f<frame>.png` into the per-job workdir;
 * - verify-before-upload is NEVER skipped: PNG signature + IHDR geometry
 *   against the resolved composition — a wrong-geometry or non-PNG output
 *   refuses the upload (the runner invariant, now for stills too);
 * - the upload is a PUT with `content-type: image/png`, carrying the bytes
 *   that were verified;
 * - the packet-25 retry is MIRRORED: exactly one retry of the whole still
 *   render on a delayRender timeout, never for other failures, never after
 *   a cancel, and the retry log line names the still path;
 * - progress is a single step, 0 → 1, with framesSoFar ∈ {0, 1} — never
 *   the composition's full duration;
 * - the workdir purge (invariant 1) holds on success AND on failure;
 * - the frame < durationFrames bound is re-checked in the runner even
 *   though the wire parse already refuses it (defense in depth);
 * - the video path is untouched: its assign→calls sequence is pinned
 *   option-for-option so a still regression cannot leak into it.
 */
import {writeFileSync} from 'node:fs';
import {afterEach, describe, expect, it, vi} from 'vitest';

import {BUNDLE_URL, jobAssign, makeBundleArchive, PROPS_URL} from './helpers.js';

vi.mock('node:os', async (importOriginal) => {
	const actual = await importOriginal<typeof import('node:os')>();
	const homedir = () => `${actual.tmpdir()}/runner-core-home-delivery-env`;
	return {...actual, homedir, default: {...actual, homedir}};
});

const {renderJob, resetJobCanceledForTests} = await import('../render-job.js');

const bundle = makeBundleArchive();

/** A minimal STRUCTURALLY valid PNG (signature + IHDR + IEND; no pixel data). */
function pngBytes(width: number, height: number): Buffer {
	const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
	const ihdr = Buffer.alloc(4 + 4 + 13 + 4); // length + 'IHDR' + data + crc
	ihdr.writeUInt32BE(13, 0);
	ihdr.write('IHDR', 4, 'ascii');
	ihdr.writeUInt32BE(width, 8);
	ihdr.writeUInt32BE(height, 12);
	ihdr.writeUInt8(8, 16); // bit depth
	ihdr.writeUInt8(6, 17); // colour type RGBA
	// bytes 18–20 stay zero: compression, filter, interlace
	const iend = Buffer.alloc(8);
	iend.write('IEND', 4, 'ascii');
	return Buffer.concat([signature, ihdr, iend]);
}

type RecordedCall = {options: Record<string, unknown>};

function stubNetwork(putBodies: Buffer[] = []) {
	const puts: Array<{url: string; contentType: string | undefined}> = [];
	vi.spyOn(globalThis, 'fetch').mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		if (init?.method === 'PUT') {
			const bytes = Buffer.from(await new Response(init.body as never).arrayBuffer());
			putBodies.push(bytes);
			puts.push({url, contentType: (init.headers as Record<string, string>)?.['content-type']});
			return new Response('', {status: 200});
		}
		if (url === BUNDLE_URL) return new Response(new Uint8Array(bundle.bytes));
		if (url === PROPS_URL) return new Response(JSON.stringify({compositionId: 'c', inputProps: {}}), {status: 200});
		return new Response('', {status: 404});
	}) as typeof fetch);
	return puts;
}

/** Renderer double that writes a still PNG of the given geometry. */

const SECRET = 'grant-token-that-must-never-be-logged';
const ENV = {DRIFFS_COMPONENT_DELIVERY: `{"grants":{"a":"${SECRET}"}}`};

function recordingRenderer() {
	const calls: Record<string, Array<Record<string, unknown>>> = {select: [], media: [], still: []};
	return {
		calls,
		selectComposition: async (options: Record<string, unknown>) => {
			calls.select.push(options);
			return {durationInFrames: 24, width: 64, height: 36};
		},
		renderMedia: async (options: {outputLocation: string; onProgress?: (p: {progress: number}) => void}) => {
			calls.media.push(options as never);
			options.onProgress?.({progress: 1});
			writeFileSync(options.outputLocation, Buffer.alloc(48 * 1024, 7));
		},
		renderStill: async (options: {output: string}) => {
			calls.still.push(options as never);
			writeFileSync(options.output, pngBytes(64, 36));
		},
	};
}

afterEach(() => {
	vi.restoreAllMocks();
	resetJobCanceledForTests();
});

describe('the delivery env reaches the render page (driffs SDK-A2)', () => {
	it('a video job: selectComposition and renderMedia both carry envVariables; nothing logs it', async () => {
		stubNetwork();
		const logs: string[] = [];
		const renderer = recordingRenderer();
		await renderJob(
			jobAssign({bundleSha256: bundle.sha256, delivery: {envVariables: ENV}} as never),
			renderer as never,
			{binariesDirectory: null, log: (m: string) => logs.push(m)},
		);
		expect(renderer.calls.select[0]?.envVariables).toEqual(ENV);
		expect(renderer.calls.media[0]?.envVariables).toEqual(ENV);
		expect(logs.join('\n')).not.toContain(SECRET);
	});

	it('a still job: selectComposition and renderStill both carry envVariables', async () => {
		stubNetwork();
		const renderer = recordingRenderer();
		await renderJob(
			jobAssign({
				bundleSha256: bundle.sha256,
				jobId: 'job-delivery-still',
				outputKey: 'renders/t1/attempt-1/still-f5.png',
				still: {frame: 5, format: 'png'},
				delivery: {envVariables: ENV},
			} as never),
			renderer as never,
			{binariesDirectory: null, log: () => {}},
		);
		expect(renderer.calls.select[0]?.envVariables).toEqual(ENV);
		expect(renderer.calls.still[0]?.envVariables).toEqual(ENV);
	});

	it('a job without delivery passes no envVariables key at all', async () => {
		stubNetwork();
		const renderer = recordingRenderer();
		await renderJob(jobAssign({bundleSha256: bundle.sha256}), renderer as never, {
			binariesDirectory: null,
			log: () => {},
		});
		expect('envVariables' in (renderer.calls.select[0] ?? {})).toBe(false);
		expect('envVariables' in (renderer.calls.media[0] ?? {})).toBe(false);
	});
});
