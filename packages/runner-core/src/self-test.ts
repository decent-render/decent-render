import {existsSync, mkdtempSync, rmSync, statSync} from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import type {MinimalComposition, RendererApi} from './renderer-api.js';
import {BrowserLaunchError, closeAttemptBrowser, openAttemptBrowser} from './render-job.js';
import {verifyStillOutput} from './verify-output.js';

/**
 * CHROME HEALTH (0.3.0) — the runner checks itself.
 *
 * The node needs to know "can this machine render right now?" without a
 * customer job: once when it starts, and while it waits after Chrome failed
 * to start. A hand-made `chrome --headless` command is NOT that answer —
 * Remotion starts Chrome with dozens of settings (graphics, sandbox,
 * keychain, memory) and any difference makes the check lie, or show the
 * operator keychain dialogs (seen 2026-12-09). So the self-test is a real,
 * tiny render through the same code path as a job:
 *
 *   openBrowser (Remotion, render settings)
 *     → selectComposition(self-test project shipped in the payload)
 *     → renderStill(frame 0, PNG)
 *     → verifyStillOutput (PNG signature + exact geometry)
 *
 * The self-test project is built into the payload at publish time
 * (`self-test/` next to the runner binary; `index.html` is its completion
 * marker). Its composition id is {@link SELF_TEST_COMPOSITION_ID}. Its
 * `calculateMetadata` asks for a WebGPU adapter and returns the answer as
 * the prop `webgpu`, so the report also says whether the GPU path works —
 * informational, never a failure (not every job needs WebGPU).
 *
 * Nothing is downloaded (no browser resolved = `missing`, never a Chrome
 * download) and nothing leaves the machine; the PNG is written to a private
 * temp dir and deleted.
 */

export const SELF_TEST_COMPOSITION_ID = 'DecentSelfTest';

export type SelfTestResult =
  | {ok: true; wallMs: number; webgpu: boolean | null}
  | {ok: false; kind: 'browser-launch' | 'render' | 'missing'; message: string; wallMs: number};

/** Where a payload keeps its self-test project. */
export function selfTestBundleDir(payloadRoot: string): string {
  return path.join(payloadRoot, 'self-test');
}

export async function runSelfTest<TComposition extends MinimalComposition & {props?: Record<string, unknown>}>(
  renderer: RendererApi<TComposition>,
  options: {
    payloadRoot: string;
    browserExecutable: string | null;
    binariesDirectory: string | null;
  },
): Promise<SelfTestResult> {
  const started = Date.now();
  const elapsed = () => Date.now() - started;
  const serveUrl = selfTestBundleDir(options.payloadRoot);
  if (!existsSync(path.join(serveUrl, 'index.html'))) {
    return {ok: false, kind: 'missing', message: 'this runner package has no self-test project', wallMs: elapsed()};
  }
  if (!renderer.openBrowser) {
    return {ok: false, kind: 'missing', message: 'this runner app does not inject openBrowser', wallMs: elapsed()};
  }
  // No browser resolved: Remotion would download ~1 GB of Chrome into the
  // temp dir. A self-test must never download anything, so it says it
  // cannot run instead (the node then does not block on it).
  if (!options.browserExecutable) {
    return {ok: false, kind: 'missing', message: 'no browser is available to the self-test', wallMs: elapsed()};
  }
  const workDir = mkdtempSync(path.join(os.tmpdir(), 'decent-self-test-'));
  let browser = null;
  try {
    browser = await openAttemptBrowser(renderer, options.browserExecutable);
    const shared = browser ? {puppeteerInstance: browser} : {};
    const renderOptions = {
      binariesDirectory: options.binariesDirectory,
      browserExecutable: options.browserExecutable,
      chromeMode: 'chrome-for-testing',
      chromiumOptions: {gl: 'angle'},
      ...shared,
    } as const;
    const composition = await renderer.selectComposition({serveUrl, id: SELF_TEST_COMPOSITION_ID, inputProps: {}, ...renderOptions});
    const output = path.join(workDir, 'self-test.png');
    await renderer.renderStill({serveUrl, composition, inputProps: {}, frame: 0, imageFormat: 'png', output, ...renderOptions});
    verifyStillOutput({outputLocation: output, expectedWidth: composition.width, expectedHeight: composition.height});
    if (statSync(output).size === 0) throw new Error('self-test produced an empty image');
    const webgpu = composition.props?.webgpu;
    return {ok: true, wallMs: elapsed(), webgpu: typeof webgpu === 'boolean' ? webgpu : null};
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    return {ok: false, kind: error instanceof BrowserLaunchError ? 'browser-launch' : 'render', message, wallMs: elapsed()};
  } finally {
    await closeAttemptBrowser(browser);
    rmSync(workDir, {recursive: true, force: true});
  }
}
