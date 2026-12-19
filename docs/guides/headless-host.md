# Headless Host deployment

Any machine that can run the Rust binary can be a Host — no desktop
GUI and no Node.js required (the web bundle is embedded).

## Run it

```sh
mygitui host daemon            # foreground daemon
mygitui host broker            # auth broker (usually embedded)
mygitui host admin <command>   # status | fingerprint | pair-code |
                               # grant | revoke | autostart | relay | export-logs
```

State lives under the Host data dir (override with
`MYGITUI_HOST_DATA`). `remote-access.json` in that dir holds the
Remote Access switch/port/discovery settings the desktop card edits;
the daemon reads it at startup.

## Enabling remote access headlessly

Either run the desktop app once and flip **Remote Access** on (the
setting persists in `remote-access.json`), or set an explicit port —
an explicit `MYGITUI_HOST_TCP_PORT` overrides the config gate and
opens the LAN listener on that port (used by tests and headless
installs):

```sh
MYGITUI_HOST_TCP_PORT=9410 mygitui host daemon
MYGITUI_HOST_NO_MDNS=1 ...     # skip mDNS announcement if unwanted
```

Default port is 9410. Approve pairings and assign grants with
`mygitui host admin grant <clientId> <viewer|developer|full>` (new
pairings are Viewer; legacy pairings are suspended until granted —
see [Pairing and permissions](pairing-permissions.md)).

## Autostart and logs

- `mygitui host admin autostart enable|disable|status` manages
  login autostart (independent of Remote Access: the Host can autostart
  with LAN listeners off).
- `mygitui host admin export-logs [path]` writes a diagnostics bundle
  for support; nothing is uploaded automatically.

## Clients

From there, any of these connect to `https://<host>:9410`: the
desktop app, a browser/PWA ([Browser and PWA](browser-pwa.md)), or
the [Android app](android.md). Firewall guidance:
[LAN and firewall](lan-firewall.md).
