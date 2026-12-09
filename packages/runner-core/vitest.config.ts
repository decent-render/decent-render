import {defineConfig} from 'vitest/config';

export default defineConfig({
	test: {
		include: ['src/**/*.test.ts'],
		environment: 'node',
		// The stdout/stderr discipline suite spawns real `bun` subprocesses.
		testTimeout: 30_000,
		// Tests upload to 127.0.0.1 and *.test hosts; the private-network rule
		// (upload-target.ts) has its own suite that sets env explicitly.
		env: {DECENT_RENDER_ALLOW_LOCAL_UPLOAD: '1'},
	},
});
