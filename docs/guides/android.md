# Android app

The native Android Client (`com.raulshma.mygitui`, Android 10 / API 29
and later) is a Tauri v2 app sharing the desktop frontend. It pairs to
a computer running the mygitui Host daemon over your LAN — there is no
cloud account and no internet requirement.

## Install

- **Debug APK (today's build):** download the `mygitui-android-debug-apk`
  artifact from the *Android* GitHub Actions workflow, or build locally
  (`npm run tauri android build --debug --apk --target aarch64` from
  `src-tauri/`, with the Android SDK + NDK 27 + Rust Android targets
  installed). Install with `adb install app-universal-debug.apk` or by
  opening the APK on the phone.
- **Signed release APK/AAB:** pending a release keystore kept outside
  the repository. Until then every build is debug-signed; treat it as
  a development build, not a store release.

## Pair with your computer

1. On the computer, open **Hosts → Remote Access** and enable Remote
   Access (LAN listeners are off until you do).
2. In the Android app, find the computer by LAN discovery, enter its
   address manually (`https://<host>:9410`, default port 9410), or
   paste the `mygitui://pair?...` payload the desktop shows. Camera
   QR scanning is planned; the payload paste works today.
3. Approve the pairing on the Host. New pairings start as **Viewer**
   (see [Pairing and permissions](pairing-permissions.md)); raise the
   grant from the desktop Remote Access card when you are ready.

Previously paired computers reconnect automatically and keep their
grants; a changed Host address is rediscovered by the Host's pinned
identity after you re-approve if the fingerprint changed.

## Current limits

- Emulator launch verification is blocked on hosts without KVM
  permission for this user (the emulator exits before installing);
  physical-device testing is the release gate. Details and evidence
  are in [Release checklist](release-checklist.md).
- Launcher shortcuts (Resume session / Open terminal / AI assistant)
  are routed in-app, as are shared text payloads (opens the assistant;
  paste to use) and deep-linked pairing payloads (prefilled in the
  Hosts panel). Shared *files* are copied into the active
  repository's root (rename on conflict, never silent overwrite);
  with no repo tab open they stay in the app cache until you share
  again after opening one.
- Permissions are requested only when a feature needs them (network
  state for discovery, camera for QR, notifications for alerts). File
  access uses Android's system pickers — there is no broad storage
  permission.

See also: [LAN and firewall](lan-firewall.md),
[Security and privacy](security-privacy.md).
