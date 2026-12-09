import {afterEach, beforeEach, describe, expect, it, vi} from 'vitest';
import {mkdirSync, mkdtempSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import path from 'node:path';
import {spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';

import {BUNDLE_URL, jobAssign, makeBundleArchive, PROPS_URL} from './helpers.js';
import {runnerEventSchema} from '../runner-stdout-schema.js';

/**
 * CHROME HEALTH (0.3.0): every render attempt starts ONE Chrome through the
 * injected Remotion `openBrowser` (render settings), shares it with every
 * Remotion call of that attempt, and closes it. A Chrome that cannot start
 * is a BrowserLaunchError (reported as `kind: 'browser-launch'`), raised
 * before any customer code runs. The self-test renders one frame of the
 * payload's own project through the same path.
 */

vi.mock('node:os', async (importOriginal) => {
	const actual = await importOriginal<typeof import('node:os')>();
	const homedir = () => `${actual.tmpdir()}/runner-core-home-chrome-health`;
	return {...actual, homedir, default: {...actual, homedir}};
});

const cacheDir = path.join(tmpdir(), 'runner-core-home-chrome-health', '.decent-worker', 'bundles');
const {renderJob, BrowserLaunchError} = await import('../render-job.js');
const {runSelfTest, SELF_TEST_COMPOSITION_ID} = await import('../self-test.js');

const here = path.dirname(fileURLToPath(import.meta.url));
const bundle = makeBundleArchive();

function pngBytes(width: number, height: number): Buffer {
	const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
	const ihdr = Buffer.alloc(25);
	ihdr.writeUInt32BE(13, 0);
	ihdr.write('IHDR', 4, 'ascii');
	ihdr.writeUInt32BE(width, 8);
	ihdr.writeUInt32BE(height, 12);
	ihdr.writeUInt8(8, 16);
	ihdr.writeUInt8(6, 17);
	const iend = Buffer.alloc(8);
	iend.write('IEND', 4, 'ascii');
	return Buffer.concat([signature, ihdr, iend]);
}

function stubNetwork() {
	vi.spyOn(globalThis, 'fetch').mockImplementation((async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		if (init?.method === 'PUT') {
			await new Response(init.body as never).arrayBuffer();
			return new Response('', {status: 200});
		}
		if (url === BUNDLE_URL) return new Response(new Uint8Array(bundle.bytes));
		if (url === PROPS_URL) return new Response(JSON.stringify({compositionId: 'Main', inputProps: {}}), {status: 200});
		return new Response('', {status: 404});
	}) as typeof fetch);
}

/** A fake Remotion: records every call and which Chrome it was given. */
function fakeRemotion(opts: {launchFails?: boolean; firstRenderTimesOut?: boolean} = {}) {
	const log: string[] = [];
	let opened = 0;
	let renders = 0;
	const api = {
		openBrowser: async (_name: 'chrome', options: Record<string, unknown>) => {
			if (opts.launchFails) throw new Error('Failed to launch the browser process!');
			opened += 1;
			const id = `chrome-${opened}`;
			log.push(`open ${id} ${JSON.stringify(options)}`);
			return {id, close: async () => void log.push(`close ${id}`)};
		},
		selectComposition: async (options: {puppeteerInstance?: {id: string}}) => {
			log.push(`select ${options.puppeteerInstance?.id ?? 'own-chrome'}`);
			return {durationInFrames: 24, width: 64, height: 36};
		},
		renderMedia: async (options: {puppeteerInstance?: {id: string}; outputLocation: string}) => {
			renders += 1;
			log.push(`render ${options.puppeteerInstance?.id ?? 'own-chrome'}`);
			if (opts.firstRenderTimesOut && renders === 1) {
				throw new Error('A delayRender() "x" was called but not cleared after 28000ms. See https://remotion.dev/docs/timeout');
			}
			writeFileSync(options.outputLocation, Buffer.alloc(8, 1));
		},
		renderStill: async (options: {puppeteerInstance?: {id: string}; output: string}) => {
			log.push(`still ${options.puppeteerInstance?.id ?? 'own-chrome'}`);
			writeFileSync(options.output, pngBytes(64, 36));
		},
	};
	return {api, log};
}

// renderJob's verify step probes the MP4 with ffprobe; these tests are about
// Chrome, so stub verification out the same way verify-before-upload does.
vi.mock('../verify-output.js', async (importOriginal) => {
	const actual = await importOriginal<typeof import('../verify-output.js')>();
	return {...actual, verifyRenderedOutput: () => ({frames: 24, width: 64, height: 36, codec: 'h264'})};
});

beforeEach(() => rmSync(cacheDir, {recursive: true, force: true}));
afterEach(() => vi.restoreAllMocks());

describe('one Chrome per render attempt, started through Remotion', () => {
	it('opens Chrome with the render settings, shares it with select + render, then closes it', async () => {
		stubNetwork();
		const {api, log} = fakeRemotion();
		await renderJob(jobAssign({bundleSha256: bundle.sha256}), api as never, {browserExecutable: '/x/chrome'});
		expect(log).toEqual([
			'open chrome-1 {"browserExecutable":"/x/chrome","chromeMode":"chrome-for-testing","chromiumOptions":{"gl":"angle"}}',
			'select chrome-1',
			'render chrome-1',
			'close chrome-1',
		]);
	});

	it('the delayRender retry gets a FRESH Chrome (packet 25: the hung adapter dies with its Chrome)', async () => {
		stubNetwork();
		const {api, log} = fakeRemotion({firstRenderTimesOut: true});
		await renderJob(jobAssign({bundleSha256: bundle.sha256}), api as never, {log: () => {}});
		expect(log.filter((l) => !l.startsWith('open'))).toEqual([
			'select chrome-1',
			'render chrome-1',
			'close chrome-1',
			'select chrome-2',
			'render chrome-2',
			'close chrome-2',
		]);
	});

	it('a still shares one Chrome the same way', async () => {
		stubNetwork();
		const {api, log} = fakeRemotion();
		await renderJob(jobAssign({bundleSha256: bundle.sha256, still: {frame: 3, format: 'png'}, codec: undefined}), api as never);
		expect(log.filter((l) => !l.startsWith('open'))).toEqual(['select chrome-1', 'still chrome-1', 'close chrome-1']);
	});

	it('a Chrome that cannot start is a BrowserLaunchError, raised before any customer code runs', async () => {
		stubNetwork();
		const {api, log} = fakeRemotion({launchFails: true});
		const error = await renderJob(jobAssign({bundleSha256: bundle.sha256}), api as never).catch((e: unknown) => e);
		expect(error).toBeInstanceOf(BrowserLaunchError);
		expect(String((error as Error).message)).toContain('Failed to launch the browser process');
		expect(log).toEqual([]); // select/render never ran
	});

	it('a customer composition throwing the same TEXT is not a launch failure', async () => {
		stubNetwork();
		const {api} = fakeRemotion();
		api.selectComposition = async () => {
			throw new Error('Failed to launch the browser process!');
		};
		const error = await renderJob(jobAssign({bundleSha256: bundle.sha256}), api as never).catch((e: unknown) => e);
		expect(error).toBeInstanceOf(Error);
		expect(error).not.toBeInstanceOf(BrowserLaunchError);
	});

	it('without an injected openBrowser, each Remotion call starts its own Chrome (pre-0.3.0)', async () => {
		stubNetwork();
		const {api, log} = fakeRemotion();
		const {openBrowser: _omitted, ...withoutOpen} = api;
		await renderJob(jobAssign({bundleSha256: bundle.sha256}), withoutOpen as never);
		expect(log).toEqual(['select own-chrome', 'render own-chrome']);
	});
});

describe('runSelfTest', () => {
	function payloadWithSelfTest(): string {
		const root = mkdtempSync(path.join(tmpdir(), 'runner-core-payload-'));
		mkdirSync(path.join(root, 'self-test'));
		writeFileSync(path.join(root, 'self-test', 'index.html'), '<!doctype html>');
		return root;
	}

	it('renders frame 0 of the self-test project through the shared Chrome and reports WebGPU', async () => {
		const {api, log} = fakeRemotion();
		let selected: Record<string, unknown> = {};
		api.selectComposition = async (options: Record<string, unknown> & {puppeteerInstance?: {id: string}}) => {
			selected = options;
			log.push(`select ${options.puppeteerInstance?.id}`);
			return {durationInFrames: 1, width: 64, height: 36, props: {webgpu: true}} as never;
		};
		const payloadRoot = payloadWithSelfTest();
		const result = await runSelfTest(api as never, {payloadRoot, browserExecutable: '/x/chrome', binariesDirectory: null});
		expect(result).toMatchObject({ok: true, webgpu: true});
		expect(selected.id).toBe(SELF_TEST_COMPOSITION_ID);
		expect(selected.serveUrl).toBe(path.join(payloadRoot, 'self-test'));
		expect(log.filter((l) => !l.startsWith('open'))).toEqual(['select chrome-1', 'still chrome-1', 'close chrome-1']);
	});

	it('reports a Chrome that cannot start as browser-launch', async () => {
		const {api} = fakeRemotion({launchFails: true});
		const result = await runSelfTest(api as never, {payloadRoot: payloadWithSelfTest(), browserExecutable: '/x/chrome', binariesDirectory: null});
		expect(result).toMatchObject({ok: false, kind: 'browser-launch'});
	});

	it('reports a failed render as render', async () => {
		const {api} = fakeRemotion();
		api.renderStill = async () => {
			throw new Error('boom');
		};
		const result = await runSelfTest(api as never, {payloadRoot: payloadWithSelfTest(), browserExecutable: '/x/chrome', binariesDirectory: null});
		expect(result).toMatchObject({ok: false, kind: 'render', message: 'boom'});
	});

	it('reports a payload without a self-test project as missing', async () => {
		const {api} = fakeRemotion();
		const result = await runSelfTest(api as never, {payloadRoot: mkdtempSync(path.join(tmpdir(), 'p-')), browserExecutable: null, binariesDirectory: null});
		expect(result).toMatchObject({ok: false, kind: 'missing'});
	});

	it('never downloads a browser: no browser resolved is missing, and Chrome is not started', async () => {
		const {api, log} = fakeRemotion();
		const result = await runSelfTest(api as never, {payloadRoot: payloadWithSelfTest(), browserExecutable: null, binariesDirectory: null});
		expect(result).toMatchObject({ok: false, kind: 'missing', message: 'no browser is available to the self-test'});
		expect(log).toEqual([]);
	});

	it('every result is a valid selfTest event', async () => {
		const {api} = fakeRemotion();
		const ok = await runSelfTest(api as never, {payloadRoot: payloadWithSelfTest(), browserExecutable: '/x/chrome', binariesDirectory: null});
		runnerEventSchema.parse({type: 'selfTest', ...ok});
		const missing = await runSelfTest(api as never, {payloadRoot: mkdtempSync(path.join(tmpdir(), 'p-')), browserExecutable: null, binariesDirectory: null});
		runnerEventSchema.parse({type: 'selfTest', ...missing});
	});
});

describe('runner stdout (subprocess, like the compiled payload)', () => {
	const run = (fixture: string, env: Record<string, string>, input = '') => {
		const home = mkdtempSync(path.join(tmpdir(), 'runner-core-subproc-home-'));
		const result = spawnSync('bun', [path.join(here, 'fixtures', fixture)], {
			input,
			encoding: 'utf8',
			env: {...process.env, HOME: home, ...env},
		});
		if (result.error) throw result.error;
		const frames = result.stdout.trim().split('\n').filter(Boolean).map((l) => runnerEventSchema.parse(JSON.parse(l)));
		return {status: result.status, frames};
	};

	it('DECENT_RUNNER_SELF_TEST=1 emits exactly one selfTest event and does not read stdin', () => {
		const {status, frames} = run('harness-self-test.ts', {DECENT_RUNNER_SELF_TEST: '1'});
		expect(frames).toHaveLength(1);
		expect(frames[0]).toMatchObject({type: 'selfTest', ok: false, kind: 'missing'});
		expect(status).toBe(1);
	});

	it('a Chrome that cannot start is reported with kind browser-launch', () => {
		const {status, frames} = run(
			'harness-self-test.ts',
			{FIXTURE_LAUNCH_FAILS: '1', FIXTURE_BUNDLE_PATH: writeBundleFile()},
			JSON.stringify(jobAssign({bundleSha256: bundle.sha256})),
		);
		expect(status).toBe(1);
		expect(frames.at(-1)).toMatchObject({type: 'error', kind: 'browser-launch'});
	});
});

function writeBundleFile(): string {
	const file = path.join(mkdtempSync(path.join(tmpdir(), 'bundle-')), 'bundle.tar.gz');
	writeFileSync(file, bundle.bytes);
	return file;
}
