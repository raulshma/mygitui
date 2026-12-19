# Android and web release plan

Confirmed as one complete release. See the [local feature specification](../android-and-web.md) for user stories and the approved test boundaries.

Deliver the [LAN and mobile requirements](11-lan-and-mobile.md) in one complete release. Each milestone includes automated tests and documentation. Keep new runtime evidence separate from the [earlier verification record](09-verification-matrix.md).

## Milestones and exit checks

| Step | Work | Required evidence |
| --- | --- | --- |
| 1 | Host networking, security and permissions | Start with LAN off. Verify interface selection, TLS, repository isolation, sessionless file checks, indirect execution restrictions, live revocation and emergency shutdown. Preserve local operation. |
| 2 | Pairing and Remote Access | Discover and pair through QR and manual flows. Reject expired, repeated and unapproved requests. Exercise headless approval, diagnostics, changed addresses and changed identities. |
| 3 | Browser and PWA | Build the daemon before the required browser CI job and fail that job if the daemon test skips. Verify HTTPS, installation where supported, refresh, offline assets, cache controls and reconnection. |
| 4 | Adaptive interface | Exercise phone, tablet, foldable and desktop layouts with touch, keyboard and visible controls. Complete line staging, commit, conflict resolution and GitHub workflows. |
| 5 | Android app | Install a signed build, pair multiple Hosts, switch between them and exercise sharing, shortcuts, widgets, permissions, app locking and updates. |
| 6 | Session continuity | Switch devices mid-edit, hand off terminal input and answer an AI approval. Exercise disconnects, concurrent work, restart recovery, background notifications and uncertain Git results. |
| 7 | Transfers and background services | Verify Android and browser transfers, integrity, resume after interruption, process recreation, bandwidth limits, clipboard and privileged ADB operations. |
| 8 | Performance, security and packaging | Run the platform matrix, measure targets, repeat security checks against release builds, install artifacts and verify upgrades and version skew. |

## Support and distribution

- Windows, Linux and macOS support the Host daemon, desktop Client and browser. Test bundled and standalone headless deployment.
- Android 10 and later support APK, browser and PWA. Test a physical phone and an emulator, including rotation and process recreation.
- iPhone, iPad and ChromeOS use browsers with supported PWA capabilities. Native iOS is outside this release.
- Support current and previous major versions of Chrome, Edge, Firefox and Safari on applicable platforms. Record actual versions and feature limitations.
- Automate Android builds in GitHub Actions. Produce a debug APK, signed universal release APK, architecture-specific APKs and Android App Bundle. Keep signing credentials outside the repository.
- Android signing secrets (GitHub repository secrets; the release job skips with a notice until `ANDROID_KEYSTORE_BASE64` is set): `ANDROID_KEYSTORE_BASE64` (base64 of the release `.keystore`/`.jks`), `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, `ANDROID_KEY_PASSWORD`.

## Performance targets

Benchmark on a healthy LAN and separately exercise slow networks. Record revision, hardware, software, fixture, network quality, cache state and timing boundaries.

| Measurement | Target |
| --- | --- |
| Host discovery | ≤ 3 s |
| Trusted reconnection | ≤ 2 s |
| Live state synchronization | ≤ 300 ms |
| Terminal input response | ≤ 100 ms |
| Cached screen navigation | ≤ 200 ms |
| Initial status on the basic fixture | ≤ 2 s |
| Background idle activity | Measure and minimize |

Run the 100,000-commit and large-file-tree fixtures on Android and web. Verify virtualization, pagination, bounded memory, cancellation and responsive input during expensive work.

## Release checklist

- [ ] Demonstrate secure Android discovery and Pairing and browser access over the Host HTTPS URL.
- [ ] Exercise Git, files, terminals, AI and Android background features end to end.
- [ ] Demonstrate Host enforcement for restricted Clients and recovery after disconnection.
- [ ] Pass desktop regression checks for layouts, shortcuts, themes, settings, repositories, AI and local operation with Remote Access disabled.
- [ ] Produce and test release artifacts. Attach runtime evidence, limitations and unverified environments. Never mark an unexecuted check as passed.
- [ ] Deliver Android installation, browser and PWA setup, LAN and firewall troubleshooting, Pairing and permissions, security and privacy, headless deployment, protocol and architecture guides, plus testing and release checklists.
