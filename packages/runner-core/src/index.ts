import {ServerMessageSchema} from '@decent-render/protocol';
import {existsSync, readFileSync} from 'node:fs';
import path from 'node:path';
import type {MinimalComposition, RendererApi} from './renderer-api.js';
import {renderJob, purgeActiveWorkDir, jobCanceled, markJobCanceled, BrowserLaunchError} from './render-job.js';
import {runSelfTest} from './self-test.js';

/**
 * How often the runner proves it is alive when no progress is being reported.
 *
 * Only emitted during genuine silence — any progress report resets the timer —
 * so a normally-progressing render never sends one. Sized against the
 * supervisor's SILENCE_TIMEOUT (120s, supervisor-core/src/runner.rs:18): 30s
 * leaves a 4x margin, so three consecutive heartbeats can be lost or delayed
 * before a healthy job is killed.
 *
 * `DECENT_RUNNER_HEARTBEAT_MS` overrides it (floor 50ms) so tests can exercise
 * the path in milliseconds instead of waiting out the real interval.
 */
const DEFAULT_HEARTBEAT_INTERVAL_MS = 30_000;

/**
 * Hard ceiling on how long the SIGTERM/SIGINT handler may take before the
 * process force-exits (9). The handler's only synchronous work is an rmSync
 * of the workdir, which is normally sub-second; the ceiling exists so a
 * pathological dir (or a wedged event loop) can never leave a canceled job's
 * process lingering after the operator asked twice.
 */
const SIGNAL_EXIT_DEADLINE_MS = 5_000;

function heartbeatIntervalMs(): number {
  const override = Number(process.env.DECENT_RUNNER_HEARTBEAT_MS ?? '');
  return Number.isFinite(override) && override >= 50 ? override : DEFAULT_HEARTBEAT_INTERVAL_MS;
}

export {renderJob, BrowserLaunchError} from './render-job.js';
export {runSelfTest, selfTestBundleDir, SELF_TEST_COMPOSITION_ID} from './self-test.js';
export type {SelfTestResult} from './self-test.js';
export {verifyRenderedOutput, verifyStillOutput} from './verify-output.js';
export {purgeActiveWorkDir, jobCanceled, markJobCanceled} from './render-job.js';
export type {OutputProbe, StillProbe, VerifyOptions, VerifyStillOptions} from './verify-output.js';
export type {ClosableBrowser, MinimalComposition, OpenBrowserOptions, RendererApi} from './renderer-api.js';

/**
 * Where the browser is, in preference order.
 *
 * 1. `DECENT_BROWSER_EXECUTABLE` — the supervisor fetched a standalone,
 *    sha-verified browser artifact and resolved it to a local path. This is the
 *    production path: the browser is ~170MB and identical across Remotion
 *    versions pinning the same Chrome, so it is cached once per Chrome version
 *    instead of being re-shipped inside every payload.
 * 2. `chrome/executable` next to the runner binary — a payload that bundles its
 *    own browser. The manifest holds the path relative to the payload root, so
 *    the runner never guesses a platform-specific nested layout. Kept for
 *    payloads published before the split, and used by the bench harness.
 *
 * Returning null is a correctness hazard, not a fallback: Remotion would then
 * download ~1GB into the per-job workdir and lose it to the purge on every job
 * (measured 2026-08-19). Callers must treat null as a broken setup, not a
 * default.
 *
 * Exported so the tests exercise this function rather than a copy of it.
 */
export function resolveBrowserExecutable(
  payloadRoot: string,
  env: Record<string, string | undefined> = process.env,
): string | null {
  const injected = env.DECENT_BROWSER_EXECUTABLE;
  // An injected path that does not exist falls through to the payload rather
  // than failing: the supervisor already verified the artifact, so a stale or
  // hand-set variable should not take a working payload offline.
  if (injected && existsSync(injected)) return injected;
  const manifest = path.join(payloadRoot, 'chrome', 'executable');
  if (!existsSync(manifest)) return null;
  const relative = readFileSync(manifest, 'utf8').trim();
  if (!relative) return null;
  const resolved = path.join(payloadRoot, relative);
  return existsSync(resolved) ? resolved : null;
}

/**
 * Full runner main loop: reads a jobAssign frame from stdin, renders it with
 * the injected `@remotion/renderer` functions, emits protocol frames on
 * stdout, and exits. Each versioned runner app's entry point is just:
 *
 *   import {openBrowser, renderMedia, renderStill, selectComposition} from '@remotion/renderer';
 *   import {runRunner} from '@decent-render/runner-core';
 *   await runRunner({openBrowser, renderMedia, renderStill, selectComposition});
 *
 * The renderer import MUST stay in the app entry file so that
 * `bun build --compile` resolves it against the app's own pinned version.
 * `renderStill` (FARM-STILL) rides the same injection: the still branch in
 * renderJob calls it only when the jobAssign carries `still`; video jobs
 * never touch it.
 */
export async function runRunner<TComposition extends MinimalComposition>(renderer: RendererApi<TComposition>): Promise<never> {
  const protocolWrite = process.stdout.write.bind(process.stdout);
  const stderrWrite = process.stderr.write.bind(process.stderr);
  process.stdout.write = ((chunk: unknown, ...args: unknown[]) => stderrWrite(chunk as string | Uint8Array, ...(args as []))) as typeof process.stdout.write;
  const writeEvent = (event: Record<string, unknown>) => protocolWrite(`${JSON.stringify(event)}\n`);
  const readStdin = async () => {
    const chunks: Uint8Array[] = [];
    for await (const chunk of Bun.stdin.stream()) chunks.push(chunk);
    return Buffer.concat(chunks).toString('utf8');
  };
  const binariesDirectory = () => {
    const dir = path.join(path.dirname(process.execPath), 'remotion-binaries');
    return existsSync(path.join(dir, 'remotion')) ? dir : null;
  };

  // Cancel containment: the supervisor terminates the whole process group on
  // cancel, which delivers SIGTERM to this process. Without a handler, the
  // default disposition kills Bun instantly and renderJob's `finally` (which
  // purges the mkdtemp workdir — customer content) never runs. Handling the
  // signal makes the purge happen, then we exit non-zero as a canceled job
  // must. The supervisor ignores our exit status after a cancel (its
  // canceled_job marker suppresses the spurious jobFailed), so a clean
  // non-zero exit is correct here.
  //
  // Hardened against re-entry and hangs:
  // - a second signal force-exits immediately (the purge may be slow on a
  //   huge dir; the operator's second Ctrl-C must always win);
  // - purge errors are swallowed-and-logged — exiting is still more urgent
  //   than a perfect purge;
  // - a watchdog ARMED ONLY ON SIGNAL RECEIPT force-exits if the handler
  //   somehow exceeds SIGNAL_EXIT_DEADLINE_MS. Arming at startup would kill
  //   every render longer than the deadline, which is why it lives inside
  //   the handler.
  let handlingSignal = false;
  const exitFromSignal = (signal: NodeJS.Signals, code: number) => {
    if (handlingSignal) {
      process.exit(9);
    }
    handlingSignal = true;
    // Cancel containment, upload leg: record the cancel BEFORE anything else
    // so renderJob's pre-PUT guard (if the process is between verify and
    // upload) sees it. The handler exits the process below; on the rare path
    // where the purge throws and stderr is gone, the flag is still set — it
    // is the one piece of cancel state that must never be lost.
    markJobCanceled();
    setTimeout(() => process.exit(9), SIGNAL_EXIT_DEADLINE_MS);
    try {
      purgeActiveWorkDir();
    } catch (error) {
      process.stderr.write(`workdir purge on ${signal} failed: ${String(error)}\n`);
    }
    process.exit(code);
  };
  process.on('SIGTERM', () => exitFromSignal('SIGTERM', 143));
  process.on('SIGINT', () => exitFromSignal('SIGINT', 130));

  // CHROME HEALTH (0.3.0): `DECENT_RUNNER_SELF_TEST=1` runs the self-test
  // (one tiny frame through the real render path) instead of a job, emits
  // ONE `selfTest` event and exits 0 (passed) or 1. stdin is not read. A
  // runner predating this ignores the variable, waits for a jobAssign on a
  // closed stdin and exits with an `error` event — the node reads "no
  // selfTest event" as "this payload cannot self-test".
  if (process.env.DECENT_RUNNER_SELF_TEST === '1') {
    // runSelfTest reports its own failures; anything it throws anyway (a
    // temp dir that cannot be made) is still a `render` failure, never a
    // silent exit the node could mistake for an old runner.
    const started = Date.now();
    const result = await runSelfTest(renderer, {
      payloadRoot: path.dirname(process.execPath),
      browserExecutable: resolveBrowserExecutable(path.dirname(process.execPath)),
      binariesDirectory: binariesDirectory(),
    }).catch((error: unknown) => ({
      ok: false as const,
      kind: 'render' as const,
      message: (error instanceof Error ? error.message : String(error)) || 'self-test failed',
      wallMs: Date.now() - started,
    }));
    writeEvent({type: 'selfTest', ...result});
    process.exit(result.ok ? 0 : 1);
  }

  try {
    const frame = ServerMessageSchema.parse(JSON.parse((await readStdin()).trim()));
    if (frame.type !== 'jobAssign') throw new Error(`Expected jobAssign frame, got ${frame.type}`);
    const chrome = resolveBrowserExecutable(path.dirname(process.execPath));
    if (chrome === null) {
      console.error(
        'WARNING: no browser resolved (DECENT_BROWSER_EXECUTABLE unset and no chrome/executable in payload) — Remotion will download one into the per-job workdir and lose it to the purge on every job.',
      );
    }
    // Liveness, independent of render progress.
    //
    // The supervisor kills a job after SILENCE_TIMEOUT (120s) without a line on
    // stdout (runner.rs:18). Progress is throttled to 5% deltas, so a heavy
    // composition can legitimately exceed that between reports. Until
    // 2026-08-19 this was masked by an accident: Remotion's Chrome-download logs
    // leaked onto stdout and reset the timer. Shipping the browser in the
    // payload removed those lines (verified: 0 leaked lines warm), so liveness
    // has to be explicit or heavy renders would start dying.
    let sawActivity = true;
    const heartbeat = setInterval(() => {
      if (!sawActivity) writeEvent({type: 'heartbeat'});
      sawActivity = false;
    }, heartbeatIntervalMs());

    const metrics = await renderJob(frame, renderer, {
      binariesDirectory: binariesDirectory(),
      browserExecutable: chrome,
      log: (message) => console.error(message),
      // POST-UPLOAD RECEIPT: the artifact is durable at this point. Emitting
      // here rather than waiting for `done` means a crash during teardown
      // cannot turn a completed render into a reported failure. It binds the
      // job, attempt and the exact key the supervisor assigned — the
      // supervisor refuses anything that does not match, and cancellation
      // always wins over a receipt.
      onUploaded: ({sizeInBytes}) => {
        // `attempt` is optional on the assignment. A receipt that cannot name
        // its attempt cannot be bound to one, and an unbindable receipt must
        // never complete a job — so emit nothing and leave the pre-existing
        // exit-status behaviour untouched.
        if (frame.attempt === undefined) return;
        writeEvent({
          type: 'uploaded',
          jobId: frame.jobId,
          attempt: frame.attempt,
          outputKey: frame.outputKey,
          sizeInBytes,
        });
      },
      onProgress: (event) => {
        sawActivity = true;
        // ACCRUED-COST PROTOCOL (F2): forward the raw measurements
        // (elapsedMs/framesSoFar) alongside progress — computed by renderJob
        // on the existing 5 % throttled events. Raw numbers only; pricing
        // happens dispatch-side.
        writeEvent({type: 'progress', progress: event.progress, elapsedMs: event.elapsedMs, framesSoFar: event.framesSoFar});
      },
    }).finally(() => clearInterval(heartbeat));
    writeEvent({type: 'done', outputSizeInBytes: metrics.outputSizeInBytes, wallTimeMs: metrics.wallMs, metrics});
    process.exit(0);
  } catch (error) {
    // CHROME HEALTH: a Chrome that could not start is the machine's fault
    // (no customer code ran yet) — say so, so the node hands the job back
    // instead of failing it.
    writeEvent({
      type: 'error',
      message: error instanceof Error ? error.message : String(error),
      ...(error instanceof BrowserLaunchError ? {kind: 'browser-launch'} : {}),
    });
    process.exit(1);
  }
}
