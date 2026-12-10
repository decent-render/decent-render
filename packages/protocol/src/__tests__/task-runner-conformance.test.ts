import {readFileSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

import {describe, expect, it} from 'vitest';

import {TASK_RUNNER_CONTRACT_VERSION, TaskRunnerEventSchema} from '../index';

const here = path.dirname(fileURLToPath(import.meta.url));
const fixtures = JSON.parse(
	readFileSync(path.resolve(here, '../../fixtures/task-runner-stdout-v1.json'), 'utf8'),
) as {
	contractVersion: number;
	accept: Array<{name: string; line: unknown}>;
	reject: Array<{name: string; line: unknown}>;
};

describe('task runner stdout contract v1 (shared fixtures)', () => {
	it('pins the contract version', () => {
		expect(fixtures.contractVersion).toBe(TASK_RUNNER_CONTRACT_VERSION);
	});
	for (const c of fixtures.accept) {
		it(`accepts: ${c.name}`, () => {
			const parsed = TaskRunnerEventSchema.safeParse(c.line);
			expect(parsed.success, JSON.stringify(parsed.error?.issues)).toBe(true);
		});
	}
	for (const c of fixtures.reject) {
		it(`rejects: ${c.name}`, () => {
			expect(TaskRunnerEventSchema.safeParse(c.line).success).toBe(false);
		});
	}
});
