import {z} from 'zod';

/**
 * The runner→supervisor stdout contract (v1), as a zod schema.
 *
 * The runner (this package) emits NDJSON lines on stdout; the supervisor
 * (crates/supervisor-core/src/runner.rs, `RunnerEvent`) parses them. Both
 * sides are pinned by the shared fixture set
 * `packages/protocol/fixtures/runner-stdout-v1.json`:
 *
 * - TS: src/__tests__/runner-stdout-conformance.test.ts (this schema parses
 *   every accept case and rejects every reject case; the EMITTER's own tests
 *   assert everything written to stdout passes this schema).
 * - Rust: runner.rs `runner_stdout_fixtures_round_trip` (same file, same
 *   accept/reject split, `serde_json` into `RunnerEvent`).
 *
 * Bounds mirror the supervisor: `progress` is a fraction in [0, 1]
 * (protocol v2's jobProgress carries the identical bound — dispatch refuses
 * to persist anything outside it), and `done` ALWAYS carries
 * `outputSizeInBytes` (the supervisor stamps it onto the metrics it
 * persists). `metrics` inside `done` is optional: current runners always
 * send it, legacy runners never did, and the supervisor fills the envelope
 * values in either way.
 *
 * ACCRUED-COST PROTOCOL (F2): `progress` optionally carries `elapsedMs`
 * (integer ms since render start) and `framesSoFar` (integer frames done,
 * derived from progress × composition.durationInFrames). RAW MEASUREMENTS
 * ONLY — never money, never a price. Pricing is the dispatch service's
 * private concern; the runner must not compute or carry it. Both fields are
 * optional so frames from runners predating them still parse (an old node
 * simply reports nothing and dispatch leaves accrued null).
 */
export const runnerEventSchema = z.discriminatedUnion('type', [
	z.object({
		type: z.literal('progress'),
		progress: z.number().min(0).max(1),
		/** Integer milliseconds since render start (Date.now() - started). */
		elapsedMs: z.number().int().nonnegative().optional(),
		/** Integer frames rendered so far — floor(progress × durationInFrames). */
		framesSoFar: z.number().int().nonnegative().optional(),
	}),
	z.object({
		type: z.literal('heartbeat'),
	}),
	z.object({
		type: z.literal('done'),
		outputSizeInBytes: z.number().int().nonnegative(),
		wallTimeMs: z.number().int().nonnegative(),
		metrics: z
			.object({
				wallMs: z.number().int().nonnegative(),
				frames: z.number().int().nonnegative(),
				outputSizeInBytes: z.number().int().nonnegative().optional(),
			})
			.optional(),
	}),
	/**
	 * POST-UPLOAD RECEIPT. Emitted the instant the output PUT is confirmed
	 * durable, BEFORE metrics assembly and process exit.
	 *
	 * `done` already exists but is emitted at the very end and is lost if the
	 * process dies during teardown — observed 2026-09-15, where a verified
	 * 48,138-byte still reached R2 and the runner then crashed (Bun bus
	 * error), so the supervisor saw only a non-zero exit and dispatch
	 * reported a failure for a render that had completed.
	 *
	 * The receipt is NOT "the object exists": it binds the job, the attempt
	 * and the exact key the supervisor was told to expect, so a stale
	 * attempt's object, a foreign key, or an upload after cancellation can
	 * never complete a job.
	 */
	z.object({
		type: z.literal('uploaded'),
		jobId: z.string().min(1),
		attempt: z.number().int().positive(),
		outputKey: z.string().min(1),
		sizeInBytes: z.number().int().nonnegative(),
	}),
	/**
	 * `kind` (0.3.0, optional): `browser-launch` = Chrome could not be
	 * started, before any customer code ran — the machine's fault, so the
	 * node hands the job back instead of failing it. Absent = the job's own
	 * failure (and every runner before 0.3.0).
	 */
	z.object({
		type: z.literal('error'),
		message: z.string().min(1),
		kind: z.literal('browser-launch').optional(),
	}),
	/**
	 * SELF-TEST (0.3.0): the one event of `DECENT_RUNNER_SELF_TEST=1` —
	 * a tiny render through the real path (see self-test.ts). `webgpu` is
	 * informational (null = the project could not tell).
	 */
	z.discriminatedUnion('ok', [
		z.object({
			type: z.literal('selfTest'),
			ok: z.literal(true),
			wallMs: z.number().int().nonnegative(),
			webgpu: z.boolean().nullable(),
		}),
		z.object({
			type: z.literal('selfTest'),
			ok: z.literal(false),
			kind: z.enum(['browser-launch', 'render', 'missing']),
			message: z.string().min(1),
			wallMs: z.number().int().nonnegative(),
		}),
	]),
]);

export type RunnerEvent = z.infer<typeof runnerEventSchema>;
