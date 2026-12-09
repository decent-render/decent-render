#!/usr/bin/env bun
/**
 * Subprocess fixture for chrome-health.test.ts: runRunner with a fake
 * Remotion that injects openBrowser. FIXTURE_LAUNCH_FAILS=1 makes the
 * Chrome start fail; the payload root (this file's directory under bun) has
 * no self-test project, so the self-test reports `missing`.
 */
import {readFileSync} from 'node:fs';
import {runRunner} from '../../index.js';

globalThis.fetch = (async (input: RequestInfo | URL) => {
	const url = String(input);
	if (url.includes('render-bundles')) return new Response(readFileSync(process.env.FIXTURE_BUNDLE_PATH as string) as unknown as BodyInit);
	if (url.includes('input-props')) return new Response(JSON.stringify({compositionId: 'Main', inputProps: {}}));
	throw new Error(`unexpected fetch: ${url}`);
}) as typeof fetch;

await runRunner({
	openBrowser: async () => {
		if (process.env.FIXTURE_LAUNCH_FAILS === '1') throw new Error('Failed to launch the browser process!');
		return {close: async () => {}};
	},
	selectComposition: async () => ({durationInFrames: 24}),
	renderMedia: async () => {
		throw new Error('not reached in these tests');
	},
	renderStill: async () => {
		throw new Error('not reached in these tests');
	},
});
