# Resource utilization audit (2026-12-14)

Why did resource utilization appear to jump 2×+, and what actually costs
CPU/RAM at idle? Measured on this machine (debug build; GUI launch was not
possible headless here — root-owned Xorg, no cookie — so the Rust GUI
process itself is the one unmeasured component; see Limitations).

## Measurements (idle, no interaction)

| Component | CPU (idle, % of one core) | RSS |
|---|---|---|
| Host daemon (`mygitui host daemon`, debug) | **0.07%** over 30 s | 74 MiB |
| Frontend (Chromium + mocked backend, repo open, 20 s) | **0.20%** total tree; renderer 0.10% | JS heap stable ≈31 MB (+72 KB/20 s — no leak) |
| Vite dev server (dev only, not shipped) | 0.00% | **213 MiB** |

Method: `/proc/<pid>/stat` utime+stime deltas for the daemon; Chromium
process-tree deltas via Playwright (mocked Tauri IPC). Debug-build numbers
overstate release-build cost.

## Lane inventory (always-on candidates, audited in code)

| Lane | Cadence | Gating |
|---|---|---|
| Daemon resources sampler (`host/resources.rs`) | 5 s forever | **Was:** full disk re-enumeration per sample. **Now:** disks cached 60 s |
| Client host-resources poll | 15 s | PollScheduler (hidden-pause built in) |
| Forge chips (active repo / inactive repos) | 60 s default / 5 min | PollScheduler + settings-gated |
| Git autofetch | per-repo setting (default off) | PollScheduler |
| Remote device repo polling | `poll_secs` (default 5 s) per open device repo | Pauses when tab hidden (backend mirror) |
| FS watcher per repo | event-driven (inotify) | Poll fallback (2 s full-tree scan) only when the recommended backend is unusable — UI-labelled (`watch: poll`) |
| Render-clock tickers (1 s elapsed labels, 5 s overview stamps) | while mounted | Mostly activity-gated already; Overview stamp ticker + ADB poll now skip writes/fetches while `document.hidden` |
| Machine-files transfers tray | 1 s | **Was:** state writes every second even with zero transfers. **Now:** idle tick is a no-op |
| ADB mini-menu poll | 2 s | **Only while its popover is open**; hidden-window ticks defer |

## Hypotheses for the perceived 2×, ranked by evidence

1. **Dev-mode measurement (biggest factor).** `tauri dev` = vite dev
   server (213 MiB RSS measured) + unoptimized debug binary (+ sourcemaps,
   HMR). Comparing that against a release build inflates both CPU and RAM
   several-fold. The shipped release has neither.
2. **A new always-resident process.** Since the multi-machine work
   (0.6.0), every launch also autostarts the Local Host daemon
   (measured 74 MiB RSS debug, ~0.07% CPU idle). Client+daemon+webview
   totals read higher than the old client-only process did, structurally.
   Its only perpetual loop is the 5 s sampler — now disk-cached.
3. **Active-use, not idle.** Watcher-triggered status recomputation
   during builds, per-repo lanes × open tabs, and machine-files scans
   dominate real CPU; idle steady-state was measured at <0.3% aggregate.
   The poll-fallback watcher (2 s full-tree scans) is the one pathological
   mode, already surfaced in the footer when active.
4. **Not the cause:** frontend timer/render loops (measured ~0.1%
   renderer CPU, stable heap) and the daemon sampler's sample math
   (measured 0.07% total daemon CPU).

## Changes landed with this audit

- `host/resources.rs`: disk list + free space cached for 60 s (was:
  `Disks::new_with_refreshed_list()` every 5 s sample).
- `MachineTransfersTray.svelte`: the 1 s sampler skips all state writes
  when no transfer is active (was: two state writes/sec forever while
  Machine Files was open).
- `OverviewView.svelte` stamp ticker and `adb.svelte` poll: skip while
  `document.hidden` (labels/snapshots catch up within one tick).

## Limitations / next measurements

- Release GUI process + WebKitGTK web process could not be launched in
  the audit environment (no usable display). Re-measure on a desktop:
  `pidstat -p <main,webprocess,daemon> 5` at idle with N repos open,
  once minimized and once visible, and compare against v0.5.0.
- Active-use profiling (builds touching thousands of files) remains
  event-driven by design; `docs/` perf gates (`src-tauri/benches/perf.rs`,
  nightly baseline) cover the hot paths that regress silently.
