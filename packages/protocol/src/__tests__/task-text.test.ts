import {expect, it} from 'vitest';

import {TaskAssignMessageSchema, TaskCompleteMessageSchema, TaskRunnerEventSchema} from '../index';

// Pin the wire units, not the string length convention of the installed Zod version.
const assignment = {
	type: 'taskAssign', tenant: 'example', jobId: 'job', task: 'depth@1', slot: 'light',
	payload: {sha256: 'a'.repeat(64), getUrl: 'https://example.test/runner'}, weights: [],
	items: [{id: 'p0', inputGetUrl: 'https://example.test/in', outputPutUrls: {'depth.jpg': 'https://example.test/out'}}],
	budget: {memoryMb: 1500, maxSeconds: 120}, purgeAfter: true,
};

const complete = {
	type: 'taskComplete', tenant: 'example', jobId: 'job', items: [{id: 'p0', ok: false}],
	metrics: {wallMs: 1, itemsDone: 0},
};

const fields: Array<[string, number, (s: string) => boolean]> = [
	['assignment tenant', 128, (tenant) => TaskAssignMessageSchema.safeParse({...assignment, tenant}).success],
	['completion job id', 128, (jobId) => TaskCompleteMessageSchema.safeParse({...complete, jobId}).success],
	['artifact URL', 4096, (getUrl) => TaskAssignMessageSchema.safeParse({
		...assignment, payload: {...assignment.payload, getUrl},
	}).success],
	['parameter', 1024, (value) => TaskAssignMessageSchema.safeParse({...assignment, params: {value}}).success],
	['completion error', 500, (error) => TaskCompleteMessageSchema.safeParse({
		...complete, items: [{id: 'p0', ok: false, error}],
	}).success],
	['item error', 500, (error) => TaskRunnerEventSchema.safeParse({type: 'item', id: 'p0', ok: false, error}).success],
	['fatal error', 500, (message) => TaskRunnerEventSchema.safeParse({type: 'error', kind: 'model', message}).success],
];

it.each(fields)('%s accepts exactly %i UTF-16 units, but not one more', (_, limit, accepts) => {
	const atLimit = '😀'.repeat(limit / 2);
	expect(accepts(atLimit)).toBe(true);
	expect(accepts(atLimit + 'x')).toBe(false);
});
