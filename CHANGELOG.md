# Changelog

All notable user-facing changes to `decent` are recorded here. The node,
Tauri app, npm protocol package, and wire protocol have independent versions.
Protocol-package history lives in `packages/protocol/CHANGELOG.md`.

The format follows Keep a Changelog and semantic versioning.

## [Unreleased]

## [0.1.0] - 2026-12-14

### Added

- **Signed model tasks.** The supervisor checks the publisher signature before
  accepting each task, including cached runners and weights. The node rejects
  unsigned tasks and unknown publishers. Existing renders are unchanged.
- **Model tasks beside renders.** Eligible Macs offer a light slot for one
  model task, such as generating depth maps, alongside the render slot.
  Each task runs in its own folder and process group. The node limits
  runtime, silence, disk use and memory, and purges the folder on exit.
  Completed photos keep their results if the rest of a batch fails.
- `DECENT_LIGHT_SLOTS=0` makes a render-only Mac, `DECENT_RENDER_SLOTS=0` a
  model-tasks-only Mac, `DECENT_LIGHT_SLOTS=1` forces the light slot on.
  `decent doctor` and `decent status` say what this Mac takes; status and
  the TUI show the running model task.

### Changed

- **Model tasks do not need Chrome.** If either slot is ready, the Mac stays
  awake across reconnects. Pausing locally or from the dashboard still
  releases the hold while connected.
- Heartbeats report busy slots and model task availability (`busy` and
  `lightAvailable`). Older dispatches ignore both.

### Fixed

- Send readiness changes before handing a render back, so dispatch does
  not keep offering a job to a Mac that cannot start Chrome.
- Stop a silent render after two minutes. Disk checks no longer reset the
  silence timer.
- While Chrome is blocked, check for a desktop session every five seconds
  and check Chrome when the operator logs in.

## [0.0.20] - 2026-12-12

### Fixed

- `decent install --system` on a Mac that already runs the node: it now waits until launchd has unloaded the old service before loading the new one, and retries once. Before, it loaded straight away while the old node was still stopping and failed with `launchctl bootstrap system failed: Bootstrap failed: 5: Input/output error`. The service file is also set to root:wheel and checked with `plutil -lint` before it is loaded, and a failure now says what is wrong and what to run.

## [0.0.19] - 2026-12-11

### Fixed

- **Renders run at full speed as a service: about 3x faster on a Mac.** The
  service `decent install` writes had no `ProcessType`, so macOS applied its
  default background limits and throttled the node's CPU and I/O. On
  Mac-min-1 (M2) the same 15 s KOMMERZ video took 106-115 s as the installed
  service and 34 s at full speed. New installs set `ProcessType Interactive`.
  An existing install keeps its old service file until it is reinstalled:
  `decent doctor` now warns about it and prints the command
  (`sudo decent install --system` for a system service, `decent install`
  otherwise).
  Measured on the farm after the fix on Mac-min-1: the Fleet page's Test
  render took 8 s on the machine, 24 s before.
- `decent status`, `decent doctor` and `decent logs` piped into `head` end
  quietly instead of panicking with "failed printing to stdout: Broken pipe".

## [0.0.18] - 2026-12-10

### Fixed

- **A node no longer drops off the farm when dispatch restarts.** On
  2026-12-10 a dispatch redeploy closed Mac-min-1's connection; the node let
  go of its stay-awake hold while it reconnected, the idle Mac slept within
  seconds, and the connect it had started never returned after the Mac woke:
  the node showed "Connecting" with no log line until it was restarted by
  hand. Now the stay-awake hold is kept across reconnects for up to 10
  minutes (a pause still releases it at once), and every connect attempt
  gives up after 30 s and is retried like any unreachable dispatch.

## [0.0.17] - 2026-12-10

### Fixed

- **`decent upgrade` typed in Terminal no longer freezes.** On 2026-12-10
  on Mac-min-1 it asked to upgrade 0.0.15 to 0.0.16 and then hung: it ran
  Homebrew as a background job of the terminal, and macOS stops a
  background job the moment it touches the terminal, so Homebrew sat
  stopped until the 10-minute limit. The upgrade now hands Homebrew the
  terminal while it runs, as a shell does, and takes it back after; the
  10-minute limit still applies. Upgrades the node runs on its own have no
  terminal and are unchanged.

## [0.0.16] - 2026-12-09

### Fixed

- **A Mac whose Chrome can't start no longer fails customers' jobs.** On
  2026-12-09 Mac-min-1 restarted after a crash with nobody logged in; the
  node still took a job, Chrome could not start ("Failed to launch the
  browser process"), and the job failed for the customer.
  - With runner packages built on runner-core 0.3.0, the runner starts
    Chrome first, through Remotion's own `openBrowser` with the render's
    settings, and reports a failure there as its own error kind
    (`browser-launch`) — before any customer code runs, so a composition
    that merely throws the same text still fails normally.
  - The node then hands the job back (`jobRejected`): dispatch puts it back
    in line with the attempt refunded, and nobody is charged. A node hands a
    given job back at most once, so no job can circle the fleet for free.
  - The node then takes no jobs and tells dispatch so (heartbeat
    `available: false`). `decent status` says "Chrome can't start on this
    Mac … Logging in to the Mac's desktop usually fixes it", `decent doctor`
    shows a FAIL `chrome` line, and the TUI shows it in yellow.
  - It recovers by itself: it runs the runner package's self-test — one
    tiny frame through the real render path, same Chrome and settings as a
    job, nothing downloaded or uploaded — after 1, 2, 5, 10 and then every
    15 minutes, and takes jobs again on the first pass. The same self-test
    runs once when the node starts, before its first job. `decent status`
    and `doctor` show the last result (time, duration, WebGPU yes/no).
  - Older runner packages cannot self-test; the node then behaves as before.
  - Dispatch already requeues a refused job, including one that had started,
    so the hand-back itself needs no farm change.
- **The farm learns why a Mac takes no jobs, and about crashes.** The
  heartbeat carries an optional `notReadyReason` (`paused-here`,
  `nobody-logged-in`, `chrome-cannot-start`, `checking`) whenever it says
  `available: false`, and the register carries `restartedAfterCrashAt` when
  this boot followed a macOS kernel panic (read from the Mac's own panic
  reports in `/Library/Logs/DiagnosticReports`). Both are new optional
  fields: older dispatches ignore them.
- **`decent status` names a logged-out Mac**: "nobody is logged in to this
  Mac's desktop, so Chrome can't start…".

### Changed

- **`decent doctor` no longer says a system service needs no login.** The
  service stays connected without one, but Chrome cannot start without a
  logged-in desktop (Mac-min-1, 2026-12-09). New `desktop` check (FAIL while
  nobody is logged in); `auto-login` is now checked in system mode too (WARN
  when off, naming FileVault when that blocks it); `auto-logout` is a FAIL in
  both modes; the `filevault` line says it also rules out automatic login;
  new `crash` line when this Mac restarted after a kernel panic, with the
  UTC time and where the report is.

## [0.0.15] - 2026-12-08

Everything listed under 0.0.14 below. 0.0.14 was tagged but never published:
its release build was cancelled because GitHub retired the macOS 14 build
machine, and a published release tag cannot be moved. 0.0.15 is the same code
plus the build fix (Apple Silicon now builds on macOS 15).

## [0.0.14] - 2026-12-08 [YANKED: tagged, never published]

### Added

- **Run a Mac node unattended.** On the night of the first KOMMERZ order,
  Mac-min-1 stopped when the Mac logged out (the node ran as a login-session
  LaunchAgent) and twice went to sleep between jobs.
  - `decent install --system` installs the node as a LaunchDaemon that runs
    as the operator (never root), starts at boot with nobody logged in and
    survives logout. It asks for the administrator password once in the
    standard macOS dialog (no terminal `sudo`), removes the old agent and
    turns on "start up after a power failure" on desktop Macs. `status`,
    `pause`, `resume`, `restart` and `uninstall` handle both modes.
  - While the node is available for jobs it keeps the Mac awake on mains
    power (`caffeinate -s`; the display may sleep). Released when paused,
    disconnected or stopped. No `pmset` changes needed.
  - `decent available on|off` (and `p` in `decent tui`): pause the node
    without disconnecting it. The dashboard can pause it too
    (`ping.available`, needs the matching dispatch release); the node takes
    jobs only when both switches are on.
  - `decent status` prints `available` and `sleep` lines in plain words.
    `decent doctor` checks the service mode, sleep, automatic logout,
    automatic login (agent mode only), start-up after a power failure and
    FileVault, each with its fix.
  - A node that was asleep says so when it reconnects
    (`register.lastOfflineReason: "sleep"`), so the dashboard can show why
    it was offline.
  Protocol: three additive-optional fields; `PROTOCOL_VERSION` stays 2.
  Existing nodes: upgrade, then run `decent install --system` once.

### Fixed

- **Auto-upgrade on macOS daemons could not find `brew`.** Under the
  launchd daemon that `decent install` sets up, `decent auto-upgrade` (and
  `decent upgrade` run by the daemon) failed with "Could not complete
  `brew upgrade decent` (No such file or directory (os error 2))": launchd
  starts the daemon with a PATH that has no Homebrew folder. `decent` now
  runs `brew` by absolute path (`/opt/homebrew/bin/brew`, then
  `/usr/local/bin/brew`, then PATH) and says plainly when Homebrew is not
  found. `decent install` also writes a PATH into the launchd plist
  (`/opt/homebrew/bin`, `/opt/homebrew/sbin`, `/usr/local/bin`,
  `/usr/local/sbin`, then the system folders) so other tools resolve under
  the daemon too. The auto-upgrade safety model (ADR 0001) is unchanged.
  **Existing nodes:** the brew lookup works as soon as the node runs the new
  binary; the plist PATH arrives only when the operator runs `decent
  install` again after upgrading. Because the running 0.0.13 daemon cannot
  upgrade itself, upgrade such a node once by hand (`brew update && brew
  upgrade decent`, then `decent install`).
- **A render that finished uploading is no longer reported as failed** when
  the runner crashes during cleanup afterwards. The runner sends a receipt
  the moment the upload is confirmed (`uploaded`), bound to the job,
  attempt and assigned output key; a non-zero exit after a valid receipt
  completes the job. A foreign job, stale attempt, other key or duplicate
  receipt never completes it. Needs a runner payload built with the new
  `@decent-render/runner-core`.
- When the runner gives no measured frame count, a still is billed as one
  frame, not as the composition's length.
- A Mac that slept now reports it when the 1-second check notices the sleep
  first (the reason used to be lost on that path).
- A pause set from the dashboard is forgotten at every reconnect; dispatch
  re-sends it after the register (`ping{available:false}`). Before, a resume
  made while the node was offline never arrived and the node stayed paused
  until restarted.
- The keep-awake helper (`caffeinate -w`) exits with the node, so a node
  killed with `kill -9` outside launchd no longer leaves the Mac held awake.

## [0.0.13] - 2026-09-10

### Added

- **Still directive (optional `still{frame,format}`, `codec`
  optional-iff-still)** — the wire change a node needs to RECEIVE still
  jobs (FARM-STILL): `jobAssign` carries an OPTIONAL `still
  {frame, format: 'png'}` directive, and `codec` is optional-iff-video
  (a still job omits it; a video job must carry it — parse-enforced on
  both sides). The supervisor's role is payload-agnostic (invariant 5):
  it parses the fields for the wire round-trip and forwards them to the
  runner unchanged; the render itself is the runner payload's concern (a
  new `@decent-render/runner-core` still branch — one frame, lossless
  PNG, verified before upload, purged after). `still.frame <
  durationFrames` is enforced at parse on both sides, with shared
  reject fixtures pinning the boundary and the closed `format` set.
  `PROTOCOL_VERSION` stays 2. Dispatch (farm-web) gates still
  assignments on `supervisorVersion >= 0.0.13` — an older node is
  skipped for stills (video unaffected) and the job queues.

### Added

- **FARM-STILL — still renders**: `jobAssign` carries an OPTIONAL `still
  {frame, format: 'png'}` directive. The supervisor's role is
  payload-agnostic (invariant 5): it parses the field for the wire
  round-trip and forwards it to the runner unchanged; the render itself is
  the runner payload's concern (a new `@decent-render/runner-core` still
  branch — one frame, lossless PNG, verified before upload, purged after).
  Parse-time enforcement is cross-language: `still.frame < durationFrames`
  is a hand-written `Deserialize` bound in `protocol.rs` and a refine in
  the TS schema, with shared reject fixtures pinning the boundary and the
  closed `format` set. `PROTOCOL_VERSION` stays 2 — additive-optional
  field, ignored by supervisors that predate it.

- **R2 legacy cut**: `jobAssign.codec` is OPTIONAL — a still job omits it
  (a still has no video codec; the R1 `'h264'` stand-in rode the wire only
  for old-schema compatibility and is gone), a video job must carry it
  (parse-time enforced on both sides + shared reject fixture). The runner
  matrix is cut to ONE active Remotion version (4.0.523) — see the farm-web
  deploy docs for the single-runner release order.

- **F4 cancel-ack witness**: `jobCanceledAck {tenant, jobId, attempt,
  teardownMs?}` — a new worker→server frame acknowledging a
  dispatch-initiated cancel. Emitted by the supervisor AFTER the job task
  (teardown + purge) is joined (the suppression site in connection.rs),
  never on cancel-frame receipt; `attempt` is REQUIRED (the provenance key
  — dispatch's write is idempotent by (jobId, attempt)), `teardownMs`
  (int ≥ 0) measures cancel receipt → process tree dead + purge done.
  At-least-once across socket death (queued on the dead-socket drain,
  flushed after the next register). `PROTOCOL_VERSION` stays 2 — an old
  dispatch ignores the unknown type; an old node never sends it.

### Fixed

- **F4 verify fix (F-2)**: the disconnect-drain's ack gate and the live
  suppression site's gate are now ONE shared `cancel_ack_predicate`
  (only a FAILED terminal is an ack). The drain's copy of that decision
  was previously a second, unpinned implementation: letting the drain ack
  a job that COMPLETED during the disconnect (the cancel-after-done race
  from the drain side — a fabricated teardown witness) left all 156 tests
  green. Now pinned from BOTH call sites: direct unit tests drive the
  drain (Complete → nothing queued, Failed → queued, panic → nothing,
  not-canceled → nothing), and the existing live-path race test pins the
  suppression site; mutating the shared predicate reddens all of them.

- **F4 verify fix (F-4)**: every `loop { timeout(d, next_text) }` wait in
  the connection tests is now wall-bounded through one helper,
  `next_text_before(ws, want, deadline, others)` — previously only ONE of
  the two identical ack waits had the wall bound: with the ack emission
  dropped, `cancel_ack_defaults_attempt_one_for_attemptless_lease` never
  terminated (50 ms heartbeats reset the per-read timeout forever), held
  the `PROCESS_TREE_TESTS` mutex, and froze every test queued behind it
  (two orphaned test binaries ran 2–4 h before being killed). Binary-level
  proof with the emission disabled: both ack tests now FAIL in 34 s and
  30 s wall respectively (was: one red at ~33 s, one eternal hang); the
  six `jobAccepted` waits and the drain-flush wait share the same helper.

- **F2 verify fix, residual (F-3)**: the unpinned call site — the spot in
  the runner-stdout read loop that hands each parsed `progress` event to
  the wire-frame builder — is now pinned end-to-end by a test that drives
  a real job (`run_job`) against a scripted fake runner and asserts the
  serialized `jobProgress` frames carry exactly the `elapsedMs` /
  `framesSoFar` values the runner printed (and omit the keys for an
  old-runner line without them). Previously halving the values at that
  call site left every test green; the earlier F-3 pin covered only the
  builder helper.

- **F2 verify fix (F-3)**: the supervisor's forwarding of the accrued-cost
  raw measurements (`elapsedMs`/`framesSoFar`) from the runner's stdout
  `progress` event onto the wire `jobProgress` frame is now pinned by a
  test (values asserted untouched on the serialized frame). Previously
  halving or dropping them there left every test and clippy green while
  dispatch priced accrued NULL fleet-wide.

- `decent upgrade` / `decent status` now treat a daemon that reports no
  version (pre-0.0.11) as stale whenever the installed binary is 0.0.11 or
  newer, and restart it. Previously the stale check only fired when dispatch
  offered exactly the installed version, which is false during a canary
  window (stable nodes are offered the stable pin), so `brew upgrade` +
  `decent upgrade` on the Air left the 0.0.10 daemon running.

## [0.0.12] - 2026-09-04

### Added

- **Opt-in unattended node upgrades.** `decent auto-upgrade on|off|status`
  controls a 0600 machine-local opt-in (default off). An installed daemon acts
  on `updateAvailable` only after 15 continuously idle minutes; the connection
  core closes the socket at the idle boundary before Homebrew/the Linux
  installer runs, preventing an assignment race and never canceling a render
  for maintenance. Attempts are durably recorded, failures are suppressed for
  24 hours, and package-manager subprocesses have a 10-minute process-group
  timeout rather than leaving a node disconnected forever.

### Changed

- The public `supervisor-core::connection::run()` API remains compatible;
  process owners that need lifecycle reasons can use `run_until_exit()`.
- `decent status` reports the live auto-upgrade opt-in and last unattended
  attempt.

## [0.0.11] - 2026-09-02

The two things the first real 0.0.10 rollout found in `decent upgrade`.

### Fixed

- **`decent upgrade` claimed success on a no-op and restarted the daemon
  for nothing.** It ran `brew upgrade decent` without refreshing the tap, so
  on a node where brew's 24-hour auto-update had not fired it saw the old
  formula, printed "Upgraded decent via Homebrew" and kicked the daemon
  (which would have killed an in-flight render) while the binary stayed on
  the old version. It now pulls the `decent-render/tap` checkout first,
  compares the formula's version with the running one, and treats only a
  CHANGED on-disk binary as success: "Already on X — nothing to upgrade"
  (no restart) when current, and an error naming the channel version and
  the installed one when brew delivered nothing.
- **A daemon left running an older binary was reported as "update
  available".** After `brew upgrade decent` on its own (which swaps the
  file but restarts nothing), `decent doctor` said "0.0.10 — 0.0.10
  available — run `decent upgrade`" and `decent status` agreed, while
  `decent upgrade` had nothing to install. The daemon now writes its own
  version into the status snapshot; doctor, status and upgrade compare it
  with the installed binary and say "daemon still running 0.0.10 — run
  `decent install` to restart it" (for a daemon older than 0.0.11 the
  same is inferred when dispatch offered it exactly the version now
  installed). `decent upgrade` restarts such a daemon instead of
  reporting "nothing to upgrade".

## [0.0.10] - 2026-09-02

Operator tooling, a locked-down runner environment, and owner-only files.

### Added

- **`decent doctor`** — one-screen health check: token shape, expiry and
  file modes, daemon, status freshness, dispatch reachability, free disk on
  the worker root, version. Exits 1 if any check FAILED.
- **`decent logs`** — the daemon log, last 50 lines by default (`-n`),
  `-f` to follow.
- `decent status` prints the log path and a `decent doctor` hint when
  something needs attention; the TUI footer shows the update sentence.

### Changed

- **The render runner child starts from an allowlisted environment**
  (`PATH`, `HOME`, `TMPDIR`, locale, TLS/proxy variables and the
  `DECENT_`/`REMOTION_`/`CHROME_`/`PUPPETEER_` prefixes) instead of
  inheriting the daemon's — a tenant bundle cannot read whatever else was
  in the operator's session.
- Job working directories are created exclusively with mode 0700; the
  worker root and the daemon log are owner-only (`decent install` tightens
  an existing 0644 log).
- The daemon log file no longer contains ANSI escape codes.
- The Tauri console defaults to the production `wss://` dispatch URL and
  refuses malformed tokens and non-TLS URLs off localhost, using the same
  checks as the CLI.

### Fixed

- `decent status` never said "up to date": it compared the snapshot's
  connection state to the wrong word, so a healthy node printed "unknown
  (daemon not connected)".


## [0.0.9] - 2026-08-26

The first-run release: a fresh `brew install` now reaches the real farm,
refuses to leak your token, and tells you the truth about what it knows.

### Fixed

- **`decent start` and `decent tui` defaulted to `ws://localhost:8790/ws`**
  while `decent install` defaulted to the production dispatch. Following the
  documented command retried 15× against nothing and exited 1. All three now
  default to the production URL; `--dispatch-url` / `DISPATCH_URL` override.
- **A remote `ws://` URL shipped the worker token in CLEARTEXT.** Non-`wss://`
  URLs to a non-local host are now refused, with a message saying why.
  Localhost stays plaintext for local development.
- **A 401 from dispatch was reported as "Dispatch unreachable"**, sending
  operators to debug their network when their token was invalid or revoked.
  Auth failure is now named as such and fails fast in under a second instead
  of climbing a retry ladder a bad credential can never satisfy.
- **`decent status` printed `update: up to date` when it had no snapshot at
  all.** It now reports an honest unknown.
- **The worker token was written 0644 and then chmod'd to 0600**, leaving a
  window where the fleet credential was world-readable; the migration from
  `~/.config/decent-node/` never chmod'd at all. The file is now created 0600.
- **`decent install` opened with `Load failed: 5: Input/output error`** on
  every first install — a best-effort unload of a unit that did not exist yet.
  It is only attempted when a plist is actually present.
- **`decent login` did not take effect while the daemon was running.**
- **The launchd legacy label check could never match** (`LEGACY_LABEL`
  contains `LABEL` as a substring), so `decent pause` contradicted
  `decent status` on a legacy-only install. Service units are also XML-escaped
  now, so a dispatch URL containing `&` no longer writes an invalid plist.

### Security

- **Artifact downloads are bounded and streamed.** They previously had no
  connect, read, or total timeout and buffered the entire artifact in memory
  (~340 MB for a browser) before the sha check. They are now timed, streamed
  to disk while hashing, size-capped, and cancellable. The sha is still
  verified before anything is extracted or executed.
- **Tar extraction is size-capped** on both the Rust and TypeScript paths, and
  traversal containment (`..` members, absolute paths, symlink write-through)
  is now pinned by tests against both bsdtar and GNU tar.

### Changed

- **A failed workdir purge is no longer silent.** It is retried, recorded, and
  surfaced to the operator — the purge is the property this crate is public to
  prove, and its failure mode must be visible.
- No exit path can skip the in-flight drain, and every in-progress teardown is
  awaited rather than only the most recent one. A draining node no longer
  advertises itself as idle.
- The supervisor echoes the optional assignment-attempt lease on accepted,
  progress, complete, and failed messages, so lifecycle-aware dispatch can
  reject delayed messages from an older retry. Protocol-v2 compatible with
  attempt-less assignments.
- `DECENT_MAX_CONCURRENT_JOBS` is removed. It was inert: the ceiling was
  ignored and the connection loop only ever holds one in-flight slot.

## [0.0.8] - 2026-08-26

Recorded retroactively — 0.0.8 shipped without a changelog entry.

### Fixed

- Reconnect after abrupt TLS closes instead of exiting, with jittered
  exponential backoff and a healthy-session reset.
- Size-capped LRU sweep over the node caches, ending the ~1 GB-per-job growth.
- `max_concurrent_jobs` is declared honestly on the wire.
- An idle-sleep assertion is held for exactly the job's lifetime.
- Honest operator surfaces across the CLI, TUI, and Tauri app.

### Changed

- Release builds use `precise-builds`, keeping the Tauri app's GTK stack out
  of the Linux builders.

## [0.0.7] - 2026-07-11

### Changed

- `decent login` now defaults to `https://decent-render.farm/devices` for
  pairing (was driffs `/settings/devices`). The `--app-url` flag overrides.
- Removed hardcoded `tenant: "driffs"` from the register message. The farm
  dispatch identifies workers by token (account → workspace), not tenant.
- Added `MIN_DISPATCH_VERSION` constant for future version-compat guard.

## [0.0.6] - 2026-07-11

### Fixed

- **Token migration was dead** — `token_path()` checked the same path for both
  old and new (`~/.config/decent/` instead of `~/.config/decent-node/`), so the
  migration condition was always false. Fixed: old path is now correctly
  `~/.config/decent-node/worker-token`. The token copies on the first command
  run after upgrade (status, start, install — any command that reads the token).
- **Legacy daemon detection in `decent status`** — when the old
  `com.decent-render.decent-node` daemon is still running, status now shows a
  warning: "Run `decent install` to migrate the token + daemon label."
- **Legacy plist cleanup** — `decent install` now removes the old plist file
  after installing the new one, so the legacy daemon doesn't reload on next
  login.
- Migration prints a confirmation message: "Migrated token from
  ~/.config/decent-node/ → ~/.config/decent/"

### Migration from v0.0.5 (broken) or v0.0.4

The v0.0.5 release had the dead migration bug. If `decent status` reports no
token but the old daemon is still running, the fix is:

```bash
brew upgrade decent-render/tap/decent    # installs v0.0.6
decent status                             # auto-migrates token, shows legacy warning
decent install                            # migrates daemon: unloads old label, loads new
decent status                             # confirms: token=yes, daemon=running
```

The old daemon keeps running until `decent install` — no gap in render capacity.

## [0.0.5] - 2026-07-11

### Changed

- **CLI renamed from `decent-node` to `decent`.** The binary, crate, and all
  user-facing command references use `decent` now. A `decent-node` compatibility
  shim is published alongside `decent` — it prints a deprecation warning and
  forwards all arguments to `decent`. The shim will be removed in v0.1.
- **Config/log path migration:** `~/.config/decent-node/` → `~/.config/decent/`.
  The token file is auto-migrated on first run if the new path doesn't exist.
- **Launchd label migration:** `com.decent-render.decent-node` →
  `com.decent-render.decent`. The legacy agent is automatically unloaded during
  `decent install`; status checks recognize both labels during transition.
- Removed misleading post-install login tip (the token guard already catches
  missing tokens before reaching that line).

### Migration for existing v0.0.4 installs

```bash
brew upgrade decent-render/tap/decent    # installs the new `decent` binary
decent status                             # token auto-migrated, daemon label updated
```

The old `decent-node` command continues to work via the shim.

## [0.0.4] - 2026-07-10

### Added

- `pause` and `resume` controls for the installed launchd daemon.
- Live terminal dashboard via `decent tui`.
- Live daemon status snapshot with connection state, active job, progress, and
  session counters.
- Running `decent` without a subcommand now opens status.

### Changed

- Consolidated CLI helpers and improved TUI/operator copy.

### Release integrity

- v0.0.4 must ship through the complete cargo-dist pipeline and restore the
  installer/checksum/manifest asset contract after partial historical releases.
- The connection-state transition test now synchronizes on status events instead
  of racing the release suite against its heartbeat shutdown timer.

## [0.0.3] - 2026-07-09

### Added

- Token login/logout, install guard, status, upgrade, and real version reporting.

### Known release issue

- Published manually with only the Apple Silicon archive after the cargo-dist
  plan job was not acquired. Installer, checksums, and dist manifest are absent.

## [0.0.2] - 2026-07-09

### Known release issue

- Tag exists, but no GitHub Release was produced because the macOS build job was
  not acquired.

## [0.0.1] - 2026-07-08

### Added

- First cargo-dist release of the Apple Silicon node CLI.
- Homebrew installation path and protocol compatibility guard.
