# Android app

The native Android Client (`com.raulshma.mygitui`, Android 10 / API 29
and later) is a Tauri v2 app sharing the desktop frontend. It pairs to
computers running the mygitui Host daemon over your LAN — there is no
cloud account and no internet requirement.

## Install

- **Debug APK (today's build):** download the `mygitui-android-debug-apk`
  artifact from the *Android* GitHub Actions workflow, or build locally
  (`npm run tauri android build --debug --apk --target aarch64` from
  `src-tauri/`, with the Android SDK + NDK 27 + Rust Android targets
  installed). Install with `adb install app-universal-debug.apk` or by
  opening the APK on the phone.
- **Signed release APK/AAB:** pending a release keystore kept outside
  the repository. Until then every build is debug-signed; treat it as a
  development build, not a store release.

## Pair with a computer

1. On the computer, open **Hosts → Remote Access** and enable Remote
   Access (LAN listeners are off until you do).
2. In the app, open **Machines**. With **Find Hosts on this network**
   on (Settings → Hosts; on by default), computers advertising Remote
   Access are listed under **Nearby on this network** — tap one to
   pair. Otherwise tap **+**, then scan the pairing QR code on the
   computer's Remote Access card or enter its address
   (`https://<host>:9410`, default port 9410).
3. Check the fingerprint shown against the one on the computer. A
   scanned QR code carries it, and a QR code and a computer that
   disagree never pair. With a typed address, enter the pairing code
   from the computer's Remote Access card and approve the pairing
   there. New pairings start as **Viewer** (see
   [Pairing and permissions](pairing-permissions.md)); raise the grant
   from the desktop Remote Access card.

**Android 17 and later** keeps local-network access off until the app
is allowed it: finding Hosts and pairing by address both need it. The
Nearby card asks the first time a screen that finds or pairs Hosts
opens (**Allow**, or **Open settings** once it was declined); until
then, Hosts on the network stay hidden. Nothing is asked at launch.

Previously paired computers reconnect automatically and keep their
grants. A Host that moved — another address, Wi-Fi instead of Ethernet —
is found again by discovery and its saved address follows. Discovery
only ever offers candidates: identity is always the fingerprint and key
recorded at pairing, and an announcement under another one is ignored.

Setting up *another* computer as a Host (installing or updating mygitui
over SSH, switching on Remote Access, pairing) is done from the desktop
app: Settings → Hosts → **Set up a Host…**.

## The phone interface

On a phone (Android, or a touch screen narrower than 600 px) the app
uses the phone shell instead of the desktop window chrome — no title
bar, no panel dock:

- **Home, Machines and Settings** sit on a bottom navigation bar.
  Switching replaces the screen without building history, and each
  keeps its place and scroll.
- A tapped Host or SSH machine opens as its own screen over the list,
  with an up arrow; dialogs are bottom sheets.
- **System Back** follows what is showing, topmost first: it dismisses
  whatever is open (a sheet, a menu, a dialog, the assistant), leaves
  an open repository for the library, pops a pushed screen, and on
  Home, Machines or Settings puts the app behind the launcher. Open
  repositories, terminals and streams keep running, and the next launch
  resumes where you were; the app never closes on Back.
- A repository opens with its name in the top app bar (tap it to switch
  repository) and the stacked view bar at the bottom for its views.
  Status, history, files, diff and GitHub are the same views as in a
  narrow desktop window. The assistant button and notifications stay
  above that bar and above the commit composer.

The phone layout is verified in a browser with an emulated phone (see
[Release checklist](release-checklist.md)); it is not yet verified on
hardware for this release.

## AI on another machine

The assistant can run on any paired Host that runs mygitui, not only on
this device: each Host uses its own opencode. The assistant's header
shows where (**on This device**, **on <Host>**) and its menu switches
it for that repository; Settings → AI → **Where AI runs** sets the
default and per-repository choices. **Automatic** follows the
repository: a Host's repository uses that Host's opencode.

It needs **Full access** on that Host. An agentic server runs with the
Host user's privileges, so Viewer and Developer grants — and any
repository-restricted grant — never reach another machine's opencode
(ADR 0015); the picker lists the machine with that reason rather than
letting you choose it.

## Current limits

- Emulator launch verification is blocked on hosts without KVM
  permission for this user (the emulator exits before installing);
  physical-device testing is the release gate. Details and evidence
  are in [Release checklist](release-checklist.md).
- Launcher shortcuts (Resume session / Open terminal / AI assistant)
  are routed in-app, as are shared text payloads (opens the assistant;
  paste to use) and deep-linked pairing payloads (confirmed in the
  pairing sheet). Shared *files* are copied into the active
  repository's root (rename on conflict, never silent overwrite);
  with no repo tab open they stay in the app cache until you share
  again after opening one.
- Permissions are requested only when a feature needs them (local
  network on Android 17+ for finding and pairing Hosts, camera for QR,
  notifications for alerts). File access uses Android's system pickers
  — there is no broad storage permission.

See also: [LAN and firewall](lan-firewall.md),
[Security and privacy](security-privacy.md).
