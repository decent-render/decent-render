import {readFileSync} from 'node:fs';
import {expect, it} from 'vitest';
import {taskStatement, TaskAssignMessageSchema} from '../index';

const fixture = (name: string) => JSON.parse(readFileSync(new URL(`../../fixtures/${name}.json`, import.meta.url), 'utf8'));
const vector = fixture('task-signature-v1');
const {wire} = fixture('v2').cases.find((c: {name: string}) => c.name === 'taskAssign signed ordered weights');
const frame = TaskAssignMessageSchema.parse(wire);
const release = {
	task: frame.task, os: 'macos', arch: 'aarch64', gpuCompute: 'mps' as const,
	sha256: frame.payload.sha256, weightsSha256: frame.weights.map((w) => w.sha256),
};

it('agrees with the signed publisher vector and binds weight order', () => {
	expect(frame.payloadSignature).toEqual(vector.signature);
	expect(taskStatement(release)).toBe(vector.statement);
	expect(taskStatement({...release, weightsSha256: [...release.weightsSha256].reverse()})).not.toBe(vector.statement);
});

it('refuses ambiguous fields before signing', () => {
	for (const change of [{task: 'a@1\nx'}, {os: 'x/y'}, {arch: 'z\n'}, {sha256: 'a'}, {weightsSha256: Array(9).fill(release.sha256)}]) {
		expect(() => taskStatement({...release, ...change})).toThrow();
	}
});
