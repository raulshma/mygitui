# Multi-machine specification — 04 Parity matrix (release gate)

Classes: **D** = via-daemon full parity (desktop + browser unless noted) · **C** = Client-local, labelled · **H** = Host-local by nature, labelled · **B** = browser-degraded, labelled (Host-executed behaviour preserved where possible) · **F** = legacy SSH fallback engine status (`full` today-equivalent / `degraded` known gaps / `absent`). Every feature not listed defaults to D. New exceptions enter this table deliberately; users never discover them. Existing payloads per `docs/contracts.md` sections cited.

## 1. Repository core

| Feature | Class | Browser | F | Notes / today's remote gap closed |
|---|---|---|---|---|
| Open/discover repo, bare rejected | D | D | full | daemon discovery incl. linked-worktree gitdir resolution |
| Status, diff (numstat/unified/hunks), blame, file history, describe-line | D | D | full | streamed `log.pages`; blame re-blame-at-parent daemon-side |
| Hunk/line staging, unstage, discard (+checkpoints) | D | D | full | fingerprint-verified patch apply (existing remote logic moves daemon-side) |
| Whole-file ops: commit/amend/author/signing/hooks | D acts, **H** credentials | D acts | full (B-side git) | signing identity/keys are Host user's (ADR 0004) |
| Branch create/switch/rename/delete, merged-guard, reset-to, remote-branch checkout/delete | D | D | full | dirty-choice dialog data daemon-supplied |
| Tags light/annotated/signed-push | D | D | full | signing Host-local |
| History graph (virtualised, 100k), regex/pickaxe filters, two-ref compare, bookmarks, archive | D | D | degraded (no cancel mid-page today) | archive destination: Host path **or** stream-to-Client download (§1.1) |
| Rebase interactive/autosquash/cherry-pick/revert sequencer, bisect stepper | D | D | degraded: reword+`exec` steps unsupported remotely today → **fixed** daemon-side | state files `<gitdir>/mygitui/*.json` Host-side as today |
| Merge (ff/squash/--no-commit/-X), conflict editor (built-in) | D | D | full | in-app 3-way editor operates on daemon DTOs |
| External mergetool | D-streamed (desktop), **B** built-in only | B | absent today → streamed per ADR 0006 | Client tool config local; result write-back daemon-mediated; "run on Host" = H option |
| Stash incl. rename | D | D | degraded: rename absent today → **fixed** | |
| Worktrees add/list/lock/remove/prune + open-as-tab | D | D | degraded: client-native picker bug today → **fixed** via in-app Host path picker (§1.1) | tab identity = CheckoutRef (remote-worktree open bug class eliminated) |
| Submodules panel/sync/diff | D | D | full | |
| Checkpoints/trash/reflog recovery, branch-trash restore | D | D | partial: per-ref reflog absent today → **fixed** | refs on Host as today |
| Clone (incl. blobless), clone-to-Host | D (destination picker = Host filesystem browser) | D upload-path only* | absent (clone-to-device) → **added** | *browser picks destination on Host; local-source clone via transfer stream. Clone-on-target shipped (ADR 0009 Phase 3): desktop "Add to <Host>" runs daemon-side `host.cloneCheckout` with progress/cancel, adopt-same-repo semantics, and capped ignored-env relay; clone-to-Device remains absent |
| Fetch/pull/push (force-with-lease, multi-ref, tags, ref deletion), LFS pull/push, sparse checkout | D | D | full | credentials Host-side (H) |

### 1.1 Path & destination picking (cross-cutting fix)

All filesystem destination choices in daemon context (clone dest, worktree add, archive/bundle/export dest, transfer dest) use an in-app **Host path picker** (daemon `list_dir` over WorkspaceService) or explicit Client-download stream; native OS dialogs are used only for Client-local destinations (class C). This eliminates the bug class where Client paths were sent to the Host.

## 2. Workspace & files

| Feature | Class | Browser | F | Notes |
|---|---|---|---|---|
| File tree, list/stat/index (gitignore-aware) | D | D | full | |
| Read/write/create/rename/delete, atomic save + hash guard | D | D | full | buffers §03.7 supersede mtime guard |
| Built-in editor (CodeMirror), dirty buffers | D | D | n/a per-Client today → Session buffers | ADR 0005 |
| External editor "open with" (detected + custom) | D-streamed desktop / **B** built-in | B | VS-Code-family only today; custom broken → streamed (ADR 0006) | VS Code `--remote` retained when Host has sshd + configured alias (paired record optional `sshAlias`); otherwise streamed copy |
| System-app open, Reveal in finder | C (desktop, streamed copy) | B (download) | gated off today | |
| Clipboard file lists (OS integration) | C | B (in-app transfer UI) | A-local today | copy-out to Client OS clipboard = desktop only |
| File transfer local↔remote, drag-drop | D via transfer streams | B in-app picker/drop onto window | full (desktop today) | OS-file drag **onto** browser window works; drag **from** OS into desktop Client = C |
| Machine files screen (dual-pane browsing across Machines, arbitrary paths, search) | D Host panes via sessionless daemon ops; C Client-local staging legs | B: paired-Host panes only; Local/Device/cross-Machine labelled desktop-only | full via SFTP lanes (ADR 0011 exception to §7 freeze) | ADR 0011; Observer panes read-only; Checkout Files panel behaviour unchanged (gains an “Open in Machine files” entry point) |
| Cross-Machine copy/cut/move with transfers tray (route labels, speed/ETA, cancel, durable pause/resume, SHA-256 verify, queued concurrency, persistent history) | D via transfer streams + Client staging (C) | B: same-Host transfers only | full (desktop) | nothing deferred; partials are `*.mygitui-partial-*` temp siblings with verify-then-atomic-rename landing |
| Archive create/extract (ZIP/tar/tar.gz, safe extraction) and permission editing (POSIX mode/owner/group, Windows ACLs) in Machine files | D per-Machine native execution | B: Host panes | per-entry labelled errors where the Device/user cannot perform the op | no automatic elevation; recursive application is a queued job |

## 3. Execution surfaces

| Feature | Class | Browser | F | Notes |
|---|---|---|---|---|
| Embedded terminal (reattachable, scrollback) | D | D | degraded: dies with Client today → **fixed** | daemon PTY §03.6 |
| Custom shell actions + snippets/keyboard shortcuts | D (definitions are Session config? no — Client prefs, §5) runs on Host | D runs | full | definitions stored per-Client (C), execution Host-side; snippet *themes* C |
| Forge: PRs/CI/issues via `gh`, pr checkout | D (`gh`+auth **H**) | D | full where gh on device | `forge_hosts` probe becomes daemon-side (today's A-probe bug fixed) |
| Project/script detection | D | D | full | daemon snapshot |
| AI single-shot features (all current + M13 six) | D | D | full (context via IPC today) | context gathered daemon-side (§03.6) |
| AI agentic runs + tool approvals + budgets | D | D | **absent today** (tools ran on Client FS) → **fixed** | Host opencode; approvals broadcast (§03.6) |
| AI chat panel/activity/jobs | D (Session Tier-1) | D | local-only today → **moved** | threads keyed by CheckoutId |
| Autofetch | D (daemon timers) | D | dies with Client today → **fixed** | |
| Host resources + pressure readout (footer chip/popover) | D | D | absent (no daemon; chip degraded, perf labelled unavailable) | sessionless `host.resources`, daemon-sampled (ADR 0010); Windows CPU/IO pressure `none` (no stall signal) — labelled in popover, gauges live |
| Bisect/rebase `exec`, hooks, custom actions shell | D | D | partial today → **fixed** | Host user shell/env |

## 4. Client-local (C) — labelled in UI, never proxied

Theme/appearance, keybinds, global settings, layouts *chrome* (popouts, split pane geometry is Session Tier-1 per-Checkout; window management itself C), OS notifications (§03.9), deep links (`mygitui://` desktop only), Client updater (Tauri; daemon upgrades are §05.3 assisted flow, never silent), clipboard OS integration, browser storage fragmentation (per-origin prefs).

## 5. Host-local (H) — labelled in UI

Git signing/GPG/SSH-signing identity, credential helpers & ssh-agent, `gh` auth, opencode provider auth + OpenRouter key (Host-configured, §07.5), file dialogs *on the Host's own GUI* when a user sits at the Host (Local Host desktop app still uses native dialogs for Local-Host destinations — the picker rule §1.1 applies to *remote* destinations), "run on Host" editor/mergetool launches, autostart registration, daemon logs/diagnostics export (streamed to Client on request, D-read).

## 6. Browser-degraded (B) — summary

Unavailable in browser, each labelled at point of use: popout windows, external editor/mergetool launch (built-in equivalents D), OS file-dialog/clipboard-file integration (in-app Host picker + transfer UI substitute), deep links, in-browser updater experience (host/pairing guidance shown instead), transport ≠ direct-TCP (Relay/SSH cells excluded per ADR 0003 consequence), WebCrypto key loss on profile clear = re-pair (§07.2). Everything Host-executed (all §1–3 D rows) works in browser.

## 7. Legacy SSH fallback (F) — frozen scope

Existing Device surface (`remote/*`, `ssh://` tabs) remains fully functional for unmigrated/unpaired Hosts, labelled "SSH fallback (legacy)". Known degraded/absent cells are exactly today's: polling watcher, no reattachable terminals/jobs, agentic AI absent, mergetool absent, stash-rename/rebase-reword absent, clone-to-device absent, per-Client session state. No new features land on F except the Machine files Device lane (ADR 0011 — SFTP file operations only, reusing existing lanes); migration (§06) remains the supported path off F for everything else. Devices UI carries a persistent upgrade affordance.
