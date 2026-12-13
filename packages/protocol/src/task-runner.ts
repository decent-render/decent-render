import {z} from 'zod';

import {ITEM_ID, MAX_TASK_ITEMS} from './limits.js';
import {taskError} from './wire-string.js';

/**
 * TASK RUNNER CONTRACT v1 (decent 0.1.0) — between the node supervisor and a
 * task runner package (for example the depth runner). The render runner has
 * its own contract in runner-core; this one is for model tasks.
 *
 * Start: the node verifies and unpacks the pinned payload and weights, makes
 * a fresh working folder, and starts the payload's `decent-task-runner`
 * executable with the working folder as its current directory. It writes
 * the `taskAssign` frame (every field the node's schema knows) as one JSON
 * line on stdin.
 * Environment (an allowlist; nothing else is inherited):
 *
 * - `DECENT_TASK_WORKDIR`: the working folder (also the cwd); purged after.
 * - `DECENT_WEIGHTS_DIRS`: the unpacked weights folders, in the order of
 *   `taskAssign.weights`, separated by `:`.
 * - `DECENT_GPU_COMPUTE`: `mps` | `cuda` | `none` (the node's probe).
 * - `DECENT_MEMORY_MB`: the task's memory budget; the node stops the
 *   runner's process group when its memory exceeds it.
 * - `TMPDIR`: inside the working folder.
 *
 * The runner downloads each item's input from `inputGetUrl`, writes and
 * uploads each named output to its `outputPutUrls` entry (HTTP PUT), and
 * reports on stdout, one JSON object per line (anything else on stdout is
 * ignored and counted). It must never contact anything but those URLs.
 *
 * - `progress`: items finished so far, of the total.
 * - `item`: one item's result. Every item gets exactly one `item` line.
 * - `done`: all items reported; exit 0 after it.
 * - `error`: a fatal error; the task stops. `kind` is a closed set.
 *
 * How the node reports the job: when the runner said `done` and exited 0,
 * one `taskComplete` with every item's result (an item it never reported
 * counts as failed). When the task stopped early (an `error`, a crash, the
 * deadline, silence, the disk cap, or the memory guard), items already
 * reported keep their result and the rest fail with the reason, still in
 * one `taskComplete`, as long as at least one item succeeded; otherwise the
 * job ends in `jobFailed`. A canceled task always ends in `jobFailed`.
 * Limits the node enforces: the deadline is `budget.maxSeconds` (never more
 * than the node's own one-hour ceiling), five minutes without a stdout line
 * is silence, and memory above twice `budget.memoryMb` or half the Mac's
 * memory, whichever is more (the macOS footprint of the runner's process
 * group, which includes GPU memory), stops the task,
 * as does critical memory pressure on the whole Mac. The footprint counts
 * compressed memory at its compressed size, so it differs by Mac (the
 * photo-to-splat task on ten photos: 3.45 GB on an 8 GB Mac mini, 6.6 GB on
 * a 128 GB Mac); `budget.memoryMb` is what the task needs on the smallest
 * Mac it is meant for.
 *
 * Both sides are pinned by `fixtures/task-runner-stdout-v1.json`: this
 * schema in TS, `crates/supervisor-core/src/task_runner.rs` in Rust.
 */
export const TASK_RUNNER_CONTRACT_VERSION = 1;

export const TaskRunnerEventSchema = z.discriminatedUnion('type', [
	z.object({
		type: z.literal('progress'),
		itemsDone: z.number().int().nonnegative().max(MAX_TASK_ITEMS),
		itemsTotal: z.number().int().positive().max(MAX_TASK_ITEMS),
	}),
	z.object({
		type: z.literal('item'),
		id: z.string().regex(ITEM_ID),
		ok: z.boolean(),
		error: taskError.optional(),
		/** Milliseconds this item took, if the runner measured it. */
		ms: z.number().int().nonnegative().optional(),
	}),
	z.object({
		type: z.literal('done'),
		wallMs: z.number().int().nonnegative(),
	}),
	z.object({
		type: z.literal('error'),
		kind: z.enum(['bad-input', 'out-of-memory', 'model', 'upload', 'internal']),
		message: taskError,
	}),
]);
export type TaskRunnerEvent = z.infer<typeof TaskRunnerEventSchema>;
