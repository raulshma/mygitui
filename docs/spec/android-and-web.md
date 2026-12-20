# Android and web Clients for local network access

Confirmed scope · One complete release · Local specification

## Problem Statement

I want to leave my desk and keep working on the same Checkout from a phone, tablet or another computer. My unsaved changes, terminal processes and AI conversations are on the original computer. I need to reach them without copying the repository, exposing my computer to the internet or granting every paired device access to everything I can do.

The existing desktop Host daemon and Browser Client provide a starting point. Mobile installation, reliable reconnection, permissions that survive reconnects and a touch interface still need end-to-end verification.

## Solution

Enable Remote Access on the computer that owns the Checkout. Connect from the Android app or open the Host’s HTTPS address in a browser. Verify its identity, pair once and approve the Client’s permissions on the Host. Work in the same live Session from multiple devices, each with its own navigation. Leave jobs running on the Host and return to their results after a disconnection.

The LAN workflow works without a cloud account or internet connection. External Git remotes, GitHub and hosted AI providers still require connectivity to those services.

## User Stories

### Setup and trust

1. As a desktop user, I want LAN access off initially, so that installing mygitui keeps my work local.
2. As a Host owner, I want to choose private interfaces, port and discovery settings, so that I control where the Host is reachable.
3. As a Host owner, I want separate QR codes for installation, Pairing and web access, so that opening the app cannot grant permissions.
4. As an Android user, I want to install a signed APK from the Host, GitHub Releases or desktop ADB, so that I can choose a convenient distribution channel.
5. As a browser user, I want a friendly hostname or IP address with guided HTTPS trust, so that I can connect without installing an app.
6. As a browser user, I want an installable web app with update prompts and offline interface assets, so that I can launch it from my home screen.
7. As an Android user, I want discovery, QR scanning, manual entry and saved Hosts, so that I can connect even when discovery is blocked.
8. As a remote user, I want to connect over a reachable private VPN, so that I can use my own network outside the house.
9. As a Host owner, I want to see Client identity, platform and requested permissions before approval, so that I can reject unexpected requests.
10. As a headless Host owner, I want to approve Pairing and inspect status without opening a GUI, so that I can operate a standalone daemon.
11. As a Host owner, I want Viewer, Developer, Full access and custom grants with repository scope and expiry, so that I can share just one project.
12. As an existing user, I want to retain local access and review legacy remote pairings, so that upgrading preserves identities without silently extending trust.
13. As a Host owner, I want separate unattended access permission, so that only selected Clients can work while my computer is locked.
14. As a Host owner, I want immediate revocation, disconnect-all and emergency lockdown, so that I can respond to a lost phone without losing local access.
15. As an administrator, I want redacted diagnostics, firewall guidance and searchable audit history, so that I can explain failures and investigate changes.

### Working across devices

16. As a phone user, I want a dashboard with Host resources, favorites, recents, running work and approvals, so that I can quickly resume a task.
17. As an Android user, I want to switch saved Hosts and rediscover them after IP changes, so that I can work across several computers.
18. As a desktop user, I want the daemon to keep running after I close the window, so that remote work can continue while my computer is awake.
19. As a developer, I want independent tabs and optional Follow device navigation, so that I can compare two views or follow a walkthrough.
20. As an editor, I want live unsaved buffers with explicit editing handoff, so that switching devices does not overwrite another Client’s changes.
21. As a terminal user, I want scrollback, input ownership and mobile control keys, so that I can continue a running shell safely.
22. As an AI user, I want streaming responses, tool activity, cancellation, follow-ups and generated diffs, so that I can supervise work from any permitted Client.
23. As an approver, I want a synchronized countdown and a fresh request after expiry, so that a delayed notification cannot approve an obsolete action.
24. As a commuter, I want automatic reconnection and recovery of missed events, so that an interrupted connection cannot cause a duplicate push.
25. As a reviewer, I want an optional encrypted cache with stale indicators, so that I can read previously opened files, diffs and history offline.
26. As a developer, I want Session recovery after a restart with interrupted work labelled, so that I know which commands need attention.
27. As an Android user, I want battery saver, active-task and persistent connection choices, so that I can balance responsiveness and battery use.
28. As an Android user, I want configurable alerts for approvals, tasks, Git failures, conflicts and disconnections, so that I can respond without watching the app.

### Repository workflows

29. As a phone user, I want customizable bottom navigation and visible alternatives to gestures, so that I can work one-handed.
30. As a tablet or foldable user, I want adaptive split views and keyboard shortcuts, so that I can use the available space.
31. As a desktop browser user, I want the full workspace and familiar theme, so that I can use my existing workflow.
32. As a reviewer, I want unified and side-by-side diffs with word highlights, sticky headers and text sizing, so that I can inspect changes on a small screen.
33. As a contributor, I want file, hunk and line staging with multiple selection, so that I can build a focused commit.
34. As a contributor, I want a commit sheet with staged summary, message history, AI drafting, amend, sign-off and push, so that I can finish work from my phone.
35. As a maintainer, I want history, branches, merges, rebases, cherry-picks, reverts, resets, tags, stashes, remotes, worktrees and conflict resolution, so that I can manage the Checkout remotely.
36. As a maintainer, I want confirmations showing the affected branch, remote, paths or changes, so that I can catch destructive mistakes.
37. As a developer, I want multiple files, highlighting, line numbers, search, replacement, indentation, bracket matching and undo, so that I can make precise edits.
38. As a GitHub user, I want issues, pull requests, reviews, comments, workflows, logs, checks and merges through the Host, so that I can finish reviews without copying credentials.
39. As a developer with a large repository, I want paginated history, lazy diffs and cancellation, so that expensive work leaves navigation responsive.

### Files, Android and privacy

40. As an Android user, I want system pickers and background file and folder transfers, so that I can exchange selected content without broad storage access.
41. As a browser user, I want uploads, drag-and-drop, downloads and ZIP folder export, so that I can move files to and from the serving Host.
42. As a transfer user, I want progress, speed, integrity checks, pause, resume, cancellation and history, so that interrupted work is recoverable where supported.
43. As an Android user, I want to share files, text, images, snippets and links with a chosen destination, so that I can move content between apps.
44. As a terminal user, I want deliberate clipboard transfers and multiline paste confirmation, so that private text or commands are never sent accidentally.
45. As an Android user, I want shortcuts, widgets and notification actions, so that I can reach a repository or stop a task quickly.
46. As an Android developer, I want separately authorized control of the Host’s ADB targets, so that I can install, launch, inspect logs, reboot and pair test devices.
47. As a phone owner, I want app locking, private previews and permissions requested when needed, so that sensitive information stays protected.
48. As a repository owner, I want cache expiry, manual deletion and purge on detected revocation, so that cached material has a limited lifetime.
49. As a privacy-conscious user, I want local diagnostics and deliberate export, so that repository contents and credentials stay out of telemetry.
50. As an operator, I want signed updates, release notes and compatibility guidance, so that different Client and Host versions remain usable where compatible.

### Hosts and AI (added 2026-12)

51. As a desktop user, I want to set up another computer as a Host over SSH from this app — install, Remote Access, start at login, pairing — so that my other devices can reach it without my signing in there by hand.
52. As a user, I want Hosts on my network listed when I allow it, so that pairing is one tap; discovery never pairs or trusts anything for me.
53. As an AI user with a repository on several machines, I want to choose which machine's opencode runs the assistant and see which one is in use, so that tools run where the work is.

## Implementation Decisions

- Follow ADRs 0014–0016, and 0017–0019 for the phone shell with one System Back decision, discovery that offers candidates and follows a moved Host by fingerprint, and the assistant on a machine the user chooses (a Full-access-only `ai.http` Host stream). Share Svelte application logic across desktop, Android and web. Package Android with Tauri v2 and Kotlin plugins. Serve the Browser Client from its single Host. Keep execution, credentials, Sessions and Checkouts on the Host under the Host user’s privileges.
- Separate daemon lifetime, autostart and network exposure. Enable direct TLS connections only on selected interfaces, using configurable port 9410 by default. Advertise discovery only when enabled. Require approval for scoped firewall changes. Preserve existing desktop transports.
- Cover configured addresses with generated or supplied trusted certificates. Verify identity independently of discovery. Android pins the verified Host. Guide browser trust before relying on delivered code. Require renewed trust on identity change. Never fall back to plaintext.
- Use a single-use five-minute QR challenge or six-digit code plus explicit Host approval. Keep the existing five-failure, fifteen-minute lockout. Preserve legacy keys but suspend unreviewed remote grants. Trusted local desktop access continues automatically.
- Persist the Access grant per Client. Default new approvals to Viewer. Developer adds editing, Git mutations and AI conversations. Full access adds terminal, arbitrary Host files and administration. Enforce scope, overrides, expiry and unattended access across requests, events, transfers, hooks, actions and AI tools. Session roles can only narrow permissions. Deny operations whose effects cannot be confined to a restricted grant.
- Keep a single editor lock per buffer and explicit terminal input ownership. Persist per-Client presentation state independently. Replay missed events or refresh from a snapshot. Reconcile unknown outcomes before offering retries. Preserve recorded state after restart without rerunning commands.
- Give remote AI approvals a configurable five-minute default. The Host resolves the first authorized answer, rejects expiry and late responses, and allows a fresh request. Keep local-only behavior unchanged.
- Default Android background behavior to Active tasks. Deliver alerts directly while connected. Require authenticated access for sensitive approvals. Keep offline repository caching opt-in, encrypted and separate from the web interface cache. Revocation can purge offline data only once detected.
- Retain searchable, redacted audit events for 30 days by default. Exclude file and terminal contents and secrets. Keep diagnostics local until exported.
- Support Windows, Linux and macOS Hosts, Android 10 and later, and current and previous major Chrome, Edge, Firefox and Safari versions where applicable. Support browser and available PWA capabilities on iPhone, iPad and ChromeOS. Label capability limitations.
- Automate debug, signed universal and architecture-specific APKs and an Android App Bundle. Keep signing credentials outside the repository. Verify update signatures and request installation confirmation.

## Testing Decisions

Use real Client-to-Host workflows as the primary test boundary. Assert what users can see and what changed on the Host. Avoid tests tied to component state, internal call order or storage layout.

1. Extend the existing browser-to-daemon Playwright pairing test and desktop GUI workflows. Build the daemon in CI and fail required jobs on unexpected skips. Pair, edit, stage, commit and verify the resulting Checkout from another Client.
2. Extend existing protocol authorization tests with direct requests from restricted Clients. Verify denials even without a Session, across reconnects, after expiry or live revocation, and through indirect execution. Verify that a legacy pairing cannot read data before review and local access still works.
3. Exercise two Clients against the same Session. Transfer edit and terminal ownership, race approval answers, let one expire and reconnect after a lost Git response. Verify one outcome, preserved buffers and no duplicate mutation.
4. Use physical Android hardware and an emulator for installation, QR scanning, rotation, backgrounding, process recreation, notifications, privacy, storage and update behavior. Check browser trust and PWA installation on supported devices.
5. Extend existing transfer proofs with interrupted copies, integrity failures, cancellation and recovery. Use the conflicted, signed, detached, worktree, large-file-tree and 100,000-commit fixtures for Git and responsiveness checks.
6. Benchmark healthy LAN discovery within 3 seconds, trusted reconnect within 2 seconds, live synchronization within 300 ms, terminal response within 100 ms, cached navigation within 200 ms and basic status within 2 seconds. Measure idle cost and repeat under slow network conditions.
7. Record actual hardware, OS, browser, build, network and results. Exercise desktop regression checks and release artifacts. List unverified combinations explicitly and require runtime evidence for completion.

## Out of Scope

- Native iOS development, Android acting as a Host and automatic clone replication.
- A required cloud account, hosted relay, mandatory analytics or cloud push infrastructure.
- Browser SSH or Relay transports, unrestricted shell access for repository-restricted Clients and simultaneous co-typing in one buffer.
- Automatic replay of interrupted commands, remote erasure of disconnected devices and silent installation of updates.

## Further Notes

Deliver one complete release through eight engineering milestones covering Host security, Pairing, browser and PWA, responsive UI, Android integration, Session continuity, background transfers and release verification. The companion LAN and mobile requirements and release plan define detailed controls and exit checks. Include installation, troubleshooting, permissions, privacy, headless deployment, architecture and test documentation with the release.

This is an approved design. Runtime acceptance remains outstanding.
