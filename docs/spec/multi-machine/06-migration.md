# Multi-machine specification — 06 Migration from SSH Devices

Scope: existing installs with Device profiles (`<app-data>/remote/devices.json`), known-host pins, keyring SSH passwords, `ssh://<deviceId>/<path>` tabs/session, and per-root localStorage state. Goal: upgrade in place to paired Hosts without losing work state; secrets never migrate (credential locality).

## 1. Inventory of today's state (migration sources)

| Source | Location today | Destination |
|---|---|---|
| Device profiles (host/port/user/auth kind/key path/poll/auto-connect) | `remote/devices.json` | new Host pairing record's endpoint hints (`ssh` endpoint + broker probe seed); Device rows retained until per-device migration completes |
| Pinned host keys | `remote/known_hosts.json` | retained for fallback + SSH transport of that Host (same trust surface) |
| SSH passwords/passphrases | OS keyring `ssh-device:<id>:…` | **not migrated**; fallback keeps using them; new Host pairing needs no password copy (pairing keys instead). Wizard may offer "reuse for SSH transport auth" by reference to the same keyring entry — value never copied/read into daemon |
| Open tabs session | localStorage `mygitui.session` | per migrated Checkout → Session Tier-1 `tabs` (§03.3) on Host |
| Per-root workspace/layout/history/autofetch/forge prefs | localStorage `mygitui.workspace.<root>` etc. | Session Tier-1 / Checkout registry entries on Host, rekeyed root-string → CheckoutId |
| AI chat threads + opencode bindings | localStorage `mygitui.ai.chat(.sessions)` | Session Tier-1 `chat` (messages copied; opencode binding IDs carried as hints — daemon recreates missing server sessions per today's recreate-once path) |
| Recents/favourites | localStorage | Client-local lists gain CheckoutRef entries; paths-only recents for unmigrated remain |
| Settings export bundle | `settingsTransfer.ts` key allowlist | extended in §5 |

## 2. Wizard sequencing (per Device, user-driven, idempotent)

```
Devices screen
  └─ per Device row: "Upgrade to Host…" (persistent affordance, §04.7)
       1. Inventory read-only summary (tabs/keyed state counts; no writes)
       2. Assisted install (§05.4.1) over the Device's existing SSH config
          (already-installed daemon ⇒ skip to 4)
       3. Pairing (§02.5 SSH flow) — code shown on Host
       4. Checkout import: for each ssh:// tab + recent of this device:
            daemon registers Checkout, session.open, writes migrated Tier-1
            (idempotent by (hostId, canonicalPath) — re-running merges,
             never duplicates; conflicts: Host-side existing Tier-1 wins,
             Client copy archived into session.json.migratedBackup)
       5. Verification screen: Session opens, terminal/chat spot-check
       6. Retire Device row (tombstone kept in devices.json for fallback
          reactivation; keyring entry left untouched; ssh:// tabs remapped
          in mygitui.session to CheckoutRefs)
```

Failure mid-flow leaves Device + fallback fully functional; steps are re-runnable. No silent deletion anywhere (tombstones + backups above). Bulk "Upgrade all" runs the same per-device flow sequentially with per-device failure isolation.

## 3. Local (same-machine) migration

First launch with unified Local Host (ADR 0007): existing local tabs/session/per-root state migrate automatically into the Local Host daemon's stores (same mapping, no wizard, no network); failure ⇒ app falls back to pre-migration localStorage read path for that launch with a visible warning and retry affordance — never data loss. `RepoId` ephemerality is unchanged (identity is CheckoutId/SessionId now).

## 4. Fallback engine status during/after migration

Legacy Device surface stays functional indefinitely (§04.7), labelled legacy, gets the persistent upgrade affordance, and receives no new features. A Device whose Host gains a daemon but is never paired keeps working exactly as today. Removal of the fallback is a future release decision, out of scope here.

## 5. Settings export/import revision

`settingsTransfer` allowlist gains: paired-Host records (**public keys + endpoints only** — private keys never export), Host display names, parity-relevant Client tool configs (external editor/mergetool commands are local paths — exported as data, applied only where paths exist). Still excluded: private keys, keyring secrets, Session Tier-1 (lives on Hosts), chat (now Host-side; travels with Host pairing, not the bundle). Import on a new Client = fast re-pairing UX (pins restored, `pair.confirm` still required per Host — exported pins never self-trust).

## 6. Rollback

Per-device rollback = tombstone reversal (Device row active again, `ssh://` tabs restored from backup key in localStorage written at step 6, daemon left installed harmlessly). Local Host rollback = §3 fallback path next launch. Daemon-side migrated state is inert if never attached again.

## Upgrading paired Clients to Access grants

Preserve existing Client identities and keys. Suspend remote authorization for legacy pairings without a grant until the Host owner reviews and assigns permissions. A missing grant must never imply Viewer or Full access. Preserve trusted same-user local desktop access automatically.
