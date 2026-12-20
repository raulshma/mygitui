# Headless Host deployment

Any machine that can run the Rust binary can be a Host — no desktop
GUI and no Node.js required (the web bundle is embedded).

## Run it

```sh
mygitui host daemon            # foreground daemon
mygitui host broker            # auth broker (usually embedded)
mygitui host admin <command>   # status [--json] | fingerprint | pair-code |
                               # pair-mint | stop | grant | revoke |
                               # remote-access | autostart | relay | export-logs
```

State lives under the Host data dir (override with
`MYGITUI_HOST_DATA`). `remote-access.json` in that dir holds the
Remote Access switch/port/discovery settings the desktop card edits;
the daemon reads it at startup.

## Enabling remote access headlessly

Either run the desktop app once and flip **Remote Access** on (the
setting persists in `remote-access.json`), edit that file with

```sh
mygitui host admin remote-access enable --port 9410 --mdns   # or disable / status
```

or set an explicit port — an explicit `MYGITUI_HOST_TCP_PORT`
overrides the config gate and opens the LAN listener on that port
(used by tests and headless installs):

```sh
MYGITUI_HOST_TCP_PORT=9410 mygitui host daemon
MYGITUI_HOST_NO_MDNS=1 ...     # skip mDNS announcement if unwanted
```

The config file and the `remote-access` command apply when the daemon
next starts. Default port is 9410. Approve pairings and assign grants
with `mygitui host admin grant <clientId> <viewer|developer|full>`
(new pairings are Viewer; legacy pairings are suspended until granted —
see [Pairing and permissions](pairing-permissions.md)).
`mygitui host admin status --json` prints the same facts as machine
data (version, fingerprint, whether the daemon is running, the
effective port, Remote Access and each Client's grant), plus what a
remote setup needs to know the machine by: its public key and TLS
certificate pin, and what the running daemon was started as.

## Set up a Host from the desktop app

A machine you reach over SSH can be set up without signing in by hand.
Register it as an SSH machine in the desktop app, then
**Set up a Host…** (Settings → Hosts, or the Hosts panel's *Pair a
Host* card). The wizard copies this desktop app's own `mygitui`
binary, so the machine must have the same CPU architecture; on a
mismatch it stops and asks for a manual install. It reports six steps —
*Check the machine, Install mygitui, Remote Access, Start at login,
Start the Host, Pair this device*:

1. It reads the machine over SSH: OS and architecture, what is
   installed there (nothing, this build, an older one, a running
   daemon) and the SHA-256 of the build it would copy.
2. It shows all of that with the port and whether the Host is
   announced on the network. Nothing is written before you confirm.
3. The binary is installed or updated on the machine, Remote Access is
   switched on, login autostart is registered and the daemon started —
   or, when one is still running a previous build, stopped and started
   again on the new one.
4. The device running the wizard pairs with the new Host. The pairing
   challenge is created over the SSH session and stays in the backend;
   the machine answering on the network must present the identity SSH
   reported (fingerprint, key and TLS certificate), or pairing is
   refused before the challenge leaves this device.

That device ends up paired with **Full access** — it is the Host's
owner. Every other device pairs separately and starts as Viewer. A
Host that is set up but not reachable on the network (a firewall, a
VPN-only route) is still reported as a success with what is missing;
other devices on that network can pair with it.

The Android app does not offer the wizard: it has no desktop binary to
copy.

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
