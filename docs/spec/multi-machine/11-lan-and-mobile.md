# LAN and mobile requirements

Agreed product scope for [ADR 0014](../../adr/0014-android-and-web-clients.md). These requirements describe planned behavior.

## Access and continuity

- Support the Android APK, ordinary browsers and an installable progressive web app. Use touch navigation, bottom tabs, full-screen diffs and mobile editing controls on phones, with adaptive layouts for tablets.
- Allow direct connections over Wi-Fi, Ethernet and hotspots without internet access, a cloud service or an external account. Preserve existing optional connection methods on supported Clients.
- Keep Checkouts and execution on the Host. While the Host is awake and reachable, closing the desktop window leaves the Host daemon available. Make daemon autostart configurable.
- Allow desktop, Android and Browser Clients to share a live Session concurrently. Synchronize changes across attached Clients and retain Driver and Observer roles.

## Remote workflows

Support staging, commits, push and pull, history, diffs, browsing and editing Host files, terminals, AI conversations and tool approvals, running actions, monitoring output and inspecting Host resources. Require explicit permissions for sensitive operations.

## Remote Access

- Require explicit initial activation of LAN access. Keep local operation and daemon autostart independent of network exposure. Desktop Remote Access settings show the switch, network addresses, QR code, daemon status, connected Clients, permissions and connection history.
- Android supports local discovery, QR scanning, manual address and port entry, and reconnection to saved Hosts. Show reachability, machine name, OS, active Sessions and recent repositories for authorized Hosts. Support switching Hosts.
- A Browser Client opens the serving Host's HTTPS URL without installation. Guide first-time certificate trust and offer PWA installation where supported. Each Browser Client connects only to its serving Host.
- Start Pairing by scanning a QR code or entering a six-digit code. A code requires separate Host approval showing the requesting Client's name, platform and requested permissions; a QR challenge is approved by the Host owner who minted it. Remember approved Clients and retain mutual key pinning under ADR 0003.

## Access grants

[ADR 0015](../../adr/0015-host-enforced-client-access.md) qualifies the default Driver behavior in [Session roles](03-sessions.md). New remote Clients default to Viewer. Reattaching never expands an Access grant. See [remote safeguards](07-security.md#9-remote-safeguards).

| Preset | Included capabilities |
| --- | --- |
| Viewer | Read repository files, history and diffs |
| Developer | Viewer plus editing, Git mutations and AI conversations |
| Full access | Developer plus terminal execution, arbitrary Host files and machine administration within the Host user's privileges |

- Allow individual overrides and scope access to selected repositories or the whole Host. Never grant unrestricted shell access to a repository-restricted Client. Enforce scope and permissions on the Host, including indirect paths through hooks, actions and AI tools.
- Support immediate individual revocation with disconnection, disconnecting all Clients, and temporary grants with expiry. Offer optional Android biometric locking.
- Only previously trusted Clients explicitly granted unattended access may continue while the Host computer is locked. New Clients always require Host approval.

## Session continuity

- Automatically reconnect after a network interruption or return to the foreground. Reattach to the previous Session, replay missed events and refresh from a snapshot if needed. Reconcile uncertain operation outcomes with the Host. Never blindly retry a Git mutation.
- Offer an opt-in encrypted cache for previously viewed history, diffs and files. Label offline data as stale and disable operations requiring the Host.
- Keep navigation, tabs, layout and scroll positions independent per Client. Offer Follow device for optional synchronized navigation. Following never grants access or editing control.
- Share unsaved buffers live under [ADR 0005](../../adr/0005-session-owned-editor-buffers.md). Support explicit transfer of the single edit lock. Other permitted Clients see a read-only view.
- Reattach to live terminals with scrollback and explicit input ownership. Provide mobile controls for Ctrl, Esc, Tab, arrows and common shortcuts.
- Share AI conversations, streaming output, follow-ups, tool approvals, cancellation and review of generated changes within each Client’s permissions.
- After a Host restart, restore pairings, Sessions, unsaved buffers, per-Client tabs, chat history and recorded results. Mark interrupted terminals and jobs and never restart their commands automatically.

## Android background activity and alerts

Default to **Active tasks**, keeping the connection while tasks run. **Battery saver** reconnects on reopening. **Always connected** requests a persistent background connection with an ongoing notification.

Offer independent alerts for AI approvals, AI completion, build and action outcomes, Git failures, merge conflicts, terminal process completion and Host disconnection. Deliver live events over the LAN while connected, detect disconnection locally and recover missed events on reconnect. No cloud push service is required.

## Adaptive interface

Use the existing Material 3 visual language, consistent icons, dynamic colors, light and dark themes, configurable density and Android system colors where available.

The Android launch dashboard shows connected computers and resource usage, recent and favorite repositories, running tasks and terminals, pending AI approvals and recent activity. Offer Resume last Session and configurable automatic restoration.

Use a single panel with bottom navigation in phone portrait, optional split view in landscape, a navigation rail and two panels on tablets, and the full workspace in desktop browsers. Adapt foldables to usable screen space.

| Customizable phone destination | Contents |
| --- | --- |
| Changes | Staged, unstaged and untracked files, commit |
| Files | File tree, search and editor |
| History | Commit graph, branches and diffs |
| Terminal | Active terminals and running actions |
| More | GitHub, remotes, stashes, worktrees and settings |

Keep the Floating assistant accessible throughout the repository. Open it full-screen on phones and in a resizable panel on tablets. Preserve streaming, Markdown, code blocks, tool activity, approval cards and generated diffs.

## Touch and Git workflows

- Swipe right to stage or unstage and left to reveal actions. Long press for selection and context menus, pull down to refresh, pinch to resize diff and editor text, and support Android back navigation. Provide visible alternatives and require confirmation for destructive gestures.
- Default to unified diffs with optional side-by-side comparison. Include word highlights, collapsed unchanged sections, hunk staging, individual line selection, file navigation and sticky headers.
- Use an expandable commit sheet with a staged summary, title, description, AI message generation, amend, sign-off, commit and push, recent messages, validation and error feedback.
- Support branch creation, checkout, merge, rebase, cherry-pick, revert, reset, stash, tags, worktrees, remotes and conflict resolution. Add confirmation for destructive operations and history rewrites.
- Include syntax highlighting, line numbers, search and replace, undo and redo, indentation, bracket matching, multiple files, unsaved indicators, an accessory keyboard and external keyboard shortcuts on tablets.
- Support GitHub pull requests, reviews, comments, issues, workflow status, CI logs, checks and merges through Host credentials within the Client’s Access grant.

## Installation and updates

- Package the Android Client with [Tauri v2 and Kotlin plugins](../../adr/0016-tauri-android-client.md). Distribute signed APKs through GitHub Releases, direct LAN download from the Host and desktop ADB installation. Keep the build compatible with future Play Store distribution.
- Check automatically for updates through the paired Host and GitHub Releases. Show release notes, verify package signatures and require confirmation before installation.
- Provide a web app manifest, icons, standalone display, offline interface assets, update prompts and reconnection. Keep sensitive repository data out of the ordinary service worker cache. The opt-in encrypted offline cache is separate.

## File exchange

- Support multi-select file and folder transfers in both directions between Android and the Host. Use system pickers and user-authorized locations. Include background progress, speed, pause, resume, cancellation, interruption recovery, checksum verification and persistent history.
- Extend Browser Clients with upload, drag-and-drop, download, ZIP folder download and progress. Support resuming where the browser permits it. These operations stay within the serving Host's Access grant.
- Accept files, images, text, URLs and code snippets through Android sharing. Let users choose a repository, Host folder or AI conversation as the destination and share content back to other apps.
- Offer explicit clipboard send and retrieve actions, terminal output copying and multiline paste confirmation. Disable automatic clipboard synchronization by default.

## Android system integration

- Offer pinned repository shortcuts and shortcuts to resume a Session, open a terminal or open the assistant. Provide widgets for running tasks, pending approvals and Host connection status. Respect configured authentication before exposing sensitive content.
- Notifications can open the relevant Session, stop tasks or navigate to approvals. Require an unlocked, authenticated app to approve sensitive operations.
- Request permissions when needed, including camera access for QR scanning, notification access for alerts and network permissions for discovery. Avoid broad storage access.
- Require a separate explicit privilege to control the Host's ADB targets from Android. Support listing devices, installing and launching apps, logcat, reboot and wireless pairing where available. The existing desktop Android mini menu remains a desktop surface.

## Network configuration and trust

- Provide simple and advanced Remote Access settings. Start with LAN access off. When enabled, listen on selected private interfaces on configurable port 9410 and enable discovery by default. Keep public network access and internet port forwarding off by default. Require encryption.
- Support friendly addresses such as `https://mygitui-desktop.local:9410` and direct IP addresses. Refresh advertisements when addresses change. Android rediscovers a paired Host by verifying its pinned identity before updating endpoints. Guide browser users through origin and stored identity changes.
- Generate certificates covering configured Host addresses. Support user-supplied trusted certificates and renewal. Pin Android connections through verified Pairing. Require explicit handling of identity changes, guide browser trust setup and label unavailable PWA features. Never fall back to HTTP.
- Provide separate QR codes for signed APK download, the web URL and Android Pairing. Only the Pairing QR includes the Host address, identity fingerprint, TLS certificate pin and single-use challenge expiring after five minutes; the Client dials pinned to that certificate and refuses it when the machine at that address presents another fingerprint.
- Support direct Android connections over reachable private VPN addresses including Tailscale and WireGuard. No centralized service or vendor account is required for LAN use.
- Diagnose reachability and offer firewall changes only with explicit approval, scoped to selected private networks and ports. Provide manual instructions when automation is unavailable.
- Show daemon health, listeners, interfaces, discovery, certificate validity, latency, throughput, connected Clients and firewall troubleshooting. Allow redacted diagnostic export.

## Performance and deployment

Use incremental updates, paginated history, lazy diffs and files, streaming terminal and AI output, adaptive compression, configurable transfer bandwidth limits, reduced background polling and a low-bandwidth mode.

Bundle the web application and Host daemon with desktop releases. Support autostart, headless operation and standalone daemon installation without requiring Node.js, Docker or an external web server. Negotiate protocol versions and capabilities across releases. Keep compatible features usable and explain unavailable features and upgrade paths.

## Local privacy and recovery

Disable offline repository caching by default. Offer per-repository controls, configurable expiry, optional biometric protection and manual clear-all. Purge cached data on unpairing or detected revocation. Explain that the Host cannot erase an offline device’s local data immediately.

Support Android locking with biometrics or device credentials immediately, after 1, 5 or 15 minutes, or never. Privacy mode hides sensitive notification previews and recent-app thumbnails.

On connection loss let Host-owned Git operations finish and retain their results. Checkpoint resumable transfers and reconcile on reconnection without repeating uncertain operations.

## Release verification requirements

Automate coverage of Pairing, expiry, live revocation, repository isolation, restricted operations, disconnection and address changes, reconnection, concurrent Git operations and conflicts, transfer interruption and integrity, Android backgrounding, rotation and process recreation, browser installation, storage, refresh and offline behavior, large repositories, slow networks and version skew.

Require runtime verification on a physical Android phone, an emulator, desktop browsers and supported Host operating systems. Record unverified combinations explicitly. These are requirements, separate from the [existing evidence record](09-verification-matrix.md).

## Upgrade and approval behavior

Preserve existing paired identities and suspend remote access until the Host owner assigns permissions to legacy pairings. Preserve trusted local desktop access automatically.

Remote AI tool approvals have a configurable five-minute default deadline. Show a countdown across Clients. Reject expired requests automatically, refuse late answers and offer a new request. Never approve automatically.

## Amendments (2026-12)

Recorded as built, with the decision in each ADR. Requirements above that differ are superseded to the extent stated here; the rest stand.

- **Phone shell and System Back** ([ADR 0017](../../adr/0017-phone-shell-and-system-back.md)). The app-level destinations on a phone are Home, Machines and Settings on a bottom navigation bar, each a screen with an up arrow; dialogs are bottom sheets; there is no title bar or panel dock. A repository keeps the shared views under a top app bar with the stacked view bar at the bottom, rather than the destination table under *Adaptive interface*. The assistant stays a floating card above that bar — not yet full-screen on phones (open). System Back is one decision for every screen; at a root screen the app moves behind the launcher instead of finishing, so open repositories, terminals and streams survive.
- **Discovery** ([ADR 0018](../../adr/0018-discovery-offers-pairing-verifies.md)). The desktop and Android apps browse the LAN while *Find Hosts on this network* is on (default) and the app is visible, and list paired and unpaired Hosts alike. Discovery never pairs. A paired Host's literal-IP TCP endpoint follows an announcement made under the recorded fingerprint; nothing else about a record changes. On Android 17 and later, local-network access is a runtime permission that both discovery and connections to LAN Hosts need; the app asks in context.
- **Remote Host setup** ([spec 05.4.1](05-platform-lifecycle.md)). A desktop Client sets up a registered SSH machine as a Host: install or update its own binary (same CPU architecture required), switch on Remote Access, register autostart, start the daemon, then pair over the network with a challenge minted over SSH. That Client is the Host's owner and holds Full access.
- **Assistant on a chosen Host** ([ADR 0019](../../adr/0019-assistant-on-a-chosen-host.md)). The assistant runs on whichever machine's opencode the user picks — this device or any paired Host that advertises `streams.aihttp.v1` — with a default and per-repository pins; the assistant shows the machine in use. The `ai.http` stream is open to an unrestricted Full grant only, so Developer's *AI conversations* do not reach another machine's opencode.
