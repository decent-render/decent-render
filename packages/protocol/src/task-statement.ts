import {z} from 'zod';
import {MAX_ID_LENGTH} from './limits.js';

const digest = z.string().regex(/^[0-9a-f]{64}$/);
const platform = z.string().regex(/^[a-z0-9_]{1,32}$/);
const release = z.object({
	task: z.string().max(MAX_ID_LENGTH).regex(/^[a-z0-9][a-z0-9.-]*@[0-9]+$/),
	os: platform,
	arch: platform,
	gpuCompute: z.enum(['mps', 'cuda', 'none']),
	sha256: digest,
	weightsSha256: z.array(digest).max(8),
});
export type TaskRelease = z.infer<typeof release>;

/** ASCII, one field per line, no trailing newline. Never sign per-job links. */
export function taskStatement(input: TaskRelease): string {
	const r = release.parse(input);
	return [
		'decent-task-v1', r.task, 'light', `${r.os}/${r.arch}`, r.gpuCompute,
		r.sha256, String(r.weightsSha256.length), ...r.weightsSha256,
	].join('\n');
}
