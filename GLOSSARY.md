# mygitui

Fast, configurable Git GUI with AI-assisted workflows.

## Language

### AI

**AI feature**:
A discrete, user-invocable AI capability declared in the feature registry (e.g. commit message, explain hunk, diagnose workflow).
_Avoid_: AI action, AI tool

**Single-shot run**:
An AI feature execution where all context is gathered up front and sent as one prompt; the model cannot request more data.
_Avoid_: quick run, simple mode

**Agentic run**:
An AI feature execution where the model may invoke repo tools to gather context or act, with tool approvals surfaced to the user.
_Avoid_: autonomous mode, agent run

**Repo tool**:
A discrete capability an agentic run may invoke — read a file, search, run a command, mutate git state.
_Avoid_: function, skill

**Tool approval**:
A user decision resolving a pending repo-tool invocation: allow once, allow always in this repo, or deny.
_Avoid_: permission grant

**Tool policy**:
The session rules an agentic run is launched with, built from the runtime mode: which repo tools are auto-allowed, which require approval, and which are denied — followed by saved "always" grants and the named agent's own preserved path rules.
_Avoid_: permission config, guardrails

**Feature mode**:
The per-feature execution preference: auto (agentic when available, otherwise single-shot), single-shot, or off.
_Avoid_: agentic toggle

**Runtime mode**:
The chat-wide permission posture for agentic turns: approval-required (shell/edit/outside-workspace ask), auto-accept-edits (edits allowed, shell still asks), or full-access (everything allowed). Persisted in AI settings; diagnose runs always use approval-required.
_Avoid_: permission mode, autonomy level

**AI-detected action**:
A runnable shell action proposed by the `detect-actions` **AI feature** from gathered project evidence (the static detector's summary, manifests, `scripts/` heads, CI `run:` lines), reviewed in a dialog before it becomes a custom action — duplicates of saved/detected commands start unticked, scope (this repo / global) is chosen per item, and saving dedupes again against the edited commands. Until saved it is only a proposal.
_Avoid_: AI script, generated action

**Context chip**:
An optional, user-toggled piece of repository context attached to a chat message.
_Avoid_: context block

**Backend**:
One of the two AI services features run against: opencode or OpenRouter.
_Avoid_: provider (overloaded — means the LLM provider inside a backend)

**Floating assistant**:
The single assistant surface for Chat and Activity available wherever a repository context exists. It opens over the workspace on desktop, full-screen on phones and in a resizable panel on tablets.
_Avoid_: assistant panel (as a layout panel), chat rail, sidebar chat

**Status pill**:
The floating assistant button's expanded form while collapsed: it surfaces a chat run's progress (configured segments — phase/tool, elapsed, stream or reasoning preview, tokens) and always overrides to pending tool approvals (from any agentic run, chat or diagnose) and unread errors. A finished-but-unseen run holds the pill briefly, then leaves only a dot on the button.
_Avoid_: progress bar, notification badge (the dot alone)

### UI

**Agent mode**:
A deleted workspace layout (changes / diff / PR columns) that formerly hosted the assistant chat. It is a layout, not an AI capability — nothing about it is agentic. The term survives only in legacy persisted data; the assistant now lives in the **Floating assistant** (ADR 0012).
_Avoid_: calling any AI capability "agent mode"

**Tab**:
A Client view onto one **Repository**, attached to one **Session** of its active **Checkout**; switching the active **Host** reattaches the tab to another **Checkout**'s **Session** without closing either.
_Avoid_: per-host tab, repo window

**Follow device**:
An optional mode in which one **Client** follows another **Client**’s navigation within its own **Access grant**.
_Avoid_: shared layout, remote control

**Library**:
The Client's explicit Overview membership: repositories the user opened (recents), favorited, or added via "Add folder…", plus currently open Tabs. Discovered Checkouts (Host cache, Device scans) are not Library members — they surface only as grouped siblings of a member Repository.
_Avoid_: all repositories on disk, discovered repos

**Library exclusion**:
A persisted per-Checkout tombstone recorded by "Remove from library" (for the row's root and every grouped sibling root). While excluded, no discovery path (Host cache, identity cache, open Tab, session restore) recreates the Overview row; only an explicit re-add (new Tab open, favorite, "Add folder…") clears it. The open Tab itself is never closed by an exclusion.
_Avoid_: hidden repo, removed checkout (the Checkout still exists on its Host)

**Android mini menu**:
The footer chip + popover implementing adb_helper's mini mode natively over this machine's adb daemon and Android targets: daemon lifecycle (Start / Restart / Kill), the device list with a persisted active target, state-gated quick actions (scrcpy, logcat and install-&-launch streamed through the action runner, TCP/IP, reboot, Prompt RSA), wireless connect + pair, and the last-command history footer. It polls the daemon only while open (2 s wire snapshot, no process spawn) and exists on the desktop Client only; Ctrl/Cmd+Shift+M toggles it.
_Avoid_: mini-mode window (no OS window resizing — the popover is the mini surface), ADB panel as the dialog title

### Files and diffs

**File kind**:
The content-detected type of a file — text, image, PDF, audio, video, font, archive, binary, … — shared across Clients, Hosts, and surfaces; it selects which **File preview** or **Diff viewer** rendering applies.
_Avoid_: extension type, MIME type alone

**Change kind**:
How a file changed in git — added, deleted, modified, renamed, copied, typechanged, untracked, conflicted, ignored — including non-content changes such as mode-only, symlink retarget, and submodule commit move.
_Avoid_: status letter, file state

**File workspace**:
The tabbed center-pane surface in a **Repository** where opened files live: **File previews** for every **File kind**, and the text editor for text files.
_Avoid_: editor pane, file viewer window

**File preview**:
A read-only rendering of a file's content by its **File kind** in a **File workspace** or Machine files; kinds without a renderer use a **Fallback preview** rather than an editable surface.
_Avoid_: inline view, quick view

**Fallback preview**:
The metadata card plus bounded hex view shown by a **File preview** or **Diff viewer** when a **File kind** has no renderer, content fails to load or decode, or the file exceeds the preview cap; it offers save-a-copy and, on desktop local lanes only, open-with-system-app.
_Avoid_: binary notice, unsupported-file card

**Media compare**:
The old/new rendering of a non-text, previewable **File kind** (image, PDF, audio, video, font) in the **Diff viewer**, using the same renderers as its **File preview** instead of text hunks.
_Avoid_: binary diff, image diff (only the image case)

**Diff viewer**:
The shared read-only surface that renders a file's change — text diff, **Media compare**, or **Fallback preview** — chosen from its **File kind** and **Change kind**, used by every diff host (Changes, commit detail, PR, stash, compare, overview, popout).
_Avoid_: patch panel, diff window

**Search panel**:
The repository-wide text search surface (Ctrl+Shift+F): a query with case/whole-word/regex toggles and include/exclude globs over the active **Checkout**, grouped results with match previews; opening a result reveals the match in the **File workspace** editor.
_Avoid_: grep view, grep panel

### Multi-machine

**Host**:
A machine running a **Host daemon**, paired to one or more **Clients**, that owns **Checkouts** and their **Sessions**.
_Avoid_: device, server, environment

**Local Host**:
The **Host** running on the same machine as a **Client** itself; that machine's own **Checkouts** are served by its **Host daemon** exactly like any other Host's.
_Avoid_: local mode, this computer

**Host daemon**:
The mygitui process running on a **Host**, holding live **Sessions** and executing repository operations on that machine.
_Avoid_: agent, server

**Client**:
A desktop app, **Android Client** or **Browser Client** that can attach to a **Host**'s **Session**. Disconnecting a **Client** leaves the **Session** running.
_Avoid_: frontend, window

**Android Client**:
The dedicated Android app that connects to a **Host** to work with its **Sessions**.
_Avoid_: Android mini menu, mobile Host

**Browser Client**:
A **Client** served by a **Host** and used in a browser tab or as an installed web app, including on Android.
_Avoid_: web Host, web server

**Machine files**:
The top-level screen for browsing and managing files across **Machines**, independent of any **Checkout** or **Session**; its primary job is copying and moving files between **Machines** with full transfer visibility, while general browsing and editing are secondary. Git-aware work inside a **Checkout** stays with the Checkout Files panel.
_Avoid_: hosts file, file explorer, Files panel

**Machine**:
One endpoint addressed by a pane in **Android Client**:
The dedicated Android app that connects to a **Host** to work with its **Sessions**.
_Avoid_: Android mini menu, mobile Host

**Browser Client**:
A **Client** served by a **Host** and used in a browser tab or as an installed web app, including on Android.
_Avoid_: web Host, web server

**Machine files**: the **Local Host**, a paired **Host**, or a legacy **Device**.
_Avoid_: endpoint, environment, host (unqualified as umbrella)

**Repository**:
A logical git repository identified by its canonical remote, realized as one **Checkout** on each **Host** that holds a working copy of it.
_Avoid_: project, environment

**Checkout**:
One working copy of a **Repository** at a specific path on a specific **Host**.
_Avoid_: replica, workspace

**Source Checkout**:
The **Checkout** selected for one **Repository** in a **Checkout alignment** whose selected state the **Target Checkout**s are made to match. Each **Repository** in a run has its own **Source Checkout**.
_Avoid_: root repo, master repo, primary machine

**Target Checkout**:
A **Checkout** of the same **Repository** as a **Source Checkout** that a **Checkout alignment** may mutate to match the selected state.
_Avoid_: replica, destination machine

**Checkout alignment**:
Making each selected **Target Checkout** match its **Repository**'s **Source Checkout** in the facets selected for the run — the checked-out branch and HEAD, and optionally working-tree, submodule, tag, local-branch, remote, ignored-file, and stash state — through operations executed on each target's **Host** or **Device**.
_Avoid_: sync to machine, replica sync, mirroring (unqualified)

**Alignment run**:
One double-confirmed execution of a **Checkout alignment**, with its plan, per-target outcomes, safety artifacts, and audit record.
_Avoid_: batch job, sync operation

**Safety bundle**:
A per-**Checkout** git bundle of refs taken to a user-chosen secure location before an **Alignment run** mutates that **Checkout**, so its pre-run commits remain recoverable. It does not contain the working tree.
_Avoid_: backup (unqualified)

**Session**:
The Host-owned live working state bound to a **Checkout** — its editor buffers, terminals, running jobs, and chats — to which **Clients** attach and detach.
_Avoid_: local session, tab session

**Host resources**:
A **Host**'s raw live capacity snapshot — CPU utilization, memory used/total, and disk free/total — as numbers making no judgement about overload.
_Avoid_: host stats, machine load, telemetry

**Host pressure**:
A **Host**'s derived stall judgement per resource kind (CPU, memory, I/O, disk), graded none / elevated / severe; a Host is **overloaded** only at severe, and a merely busy Host is not overloaded.
_Avoid_: overload (unqualified), load

**Device perf probe**:
One bounded SSH exec sampling a legacy **Device**'s raw resources in the **Host resources** shape, so the footer chip shows live numbers without a daemon. Pressure is graded crudely from raw ratios (no stall signals on this lane); a failed probe renders the error, never fabricated numbers.
_Avoid_: device daemon, CLI stats

**Quick targets menu**:
The footer chip + popover adapting adb_helper's mini-mode composition onto mygitui targets: the **Local Host** daemon card, paired **Host** Sessions (open checkout / close session), legacy **Device** connect lifecycle, direct-TCP Host **Pairing**, and the active repository's last operation. It loads one-shot on open over the existing stores — no polling of its own — and target selection is dialog-local (it never reattaches the active Tab). Always shown unless switched off globally (Settings → Performance) or hidden for the active repository from the menu itself (unhide there or via the palette).
_Avoid_: mini mode in mygitui copy (that names the adb_helper window mode), target switcher

**Host file relay**:
The chunked byte lane between a **Client** and a paired **Host**'s daemon (capability `host.fileRelay.v1`): sessionless tree-scan plus range read/write/remove ops the Client streams over, so a transfer can cross machines with the Client process orchestrating progress and cancellation. Same-machine transfers never use it — they run on the one daemon that holds both ends.
_Avoid_: host copy, daemon transfer

**Transfer staging relay**:
The paste bridge when the source and destination **Checkout**s live on different machines, or the source's handle is gone (its tab closed after copying): stage the bytes in a Client temp directory (local sources in place; **Device** sources exported over SFTP; **Host** sources via the **Host file relay**), import into the destination (relay leg when it is a Host), then clean up — never closing a tab-backed repository. Cut deletes the sources only after the destination leg lands.
_Avoid_: clipboard export, temp copy

**Pending destination row**:
A synthetic Files row for an in-flight transfer's planned destination (post-conflict-resolution names from the progress events), filled to the transfer percentage while bytes land. Overlay only — the tree is never mutated for it, and it vanishes when the real node arrives via listing.
_Avoid_: placeholder file, temp row

**Device**:
The legacy term for a client-configured SSH endpoint to a remote machine, superseded by **Host** for paired machines. A Device **Checkout** joins **Repository** grouping through a Client-derived identity (its remotes read over the SSH session; ADR 0009 Phase 2).
_Avoid_: using "device" for a paired Host

**Pairing**:
The ceremony by which a **Client** and a **Host** exchange and pin each other's public keys, approved on the Host, granting that Client access to the Host's **Sessions**.
_Avoid_: login, account linking

**Access grant**:
The permissions a **Host** assigns to a paired **Client**, including the accessible repositories, allowed operations and any expiry. A **Driver** or **Observer** role can further limit this access.
_Avoid_: session role, login

**Unattended access**:
Permission for a previously paired **Client** to use its **Access grant** while the **Host** computer is locked.
_Avoid_: always-on mode

**Relay**:
A self-hostable rendezvous component that forwards end-to-end encrypted traffic between a paired **Client** and **Host**; it sees routing metadata only, never **Session** content.
_Avoid_: proxy, cloud account

**Driver**:
An attached **Client** whose role permits changes to a **Session** within its **Access grant**.
_Avoid_: owner, primary client

**Observer**:
An attached **Client** in the view-only role: it sees the **Session** live but cannot mutate, approve, or hold editor locks.
_Avoid_: viewer, spectator
