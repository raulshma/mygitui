# LAN networking and firewall

Remote Access is **off by default**. Enabling it (desktop Hosts panel
→ Remote Access, or the headless setup in
[Headless Host](headless-host.md)) opens LAN listeners only:

- HTTPS/MGP on TCP 9410 (configurable port in the Remote Access card)
- mDNS/DNS-SD announcement as `_mygitui._tcp` for discovery
- Encryption is required; there is no plaintext mode and no internet
  exposure (no port forwarding is configured for you)

Changes take effect on daemon restart; the card says so.

## Allow the port through your firewall

mygitui does not silently rewrite OS firewall rules. If discovery or
pairing times out, allow inbound TCP on the configured port for
**private/local network** profiles only:

- **Windows:** Settings → Privacy & security → Windows Security →
  Firewall → Advanced settings → Inbound Rules → New Rule (Port, TCP,
  9410, Private). Or from an elevated shell:
  `netsh advfirewall firewall add rule name="mygitui Host" dir=in action=allow protocol=TCP localport=9410 profile=private`
- **macOS:** System Settings → Network → Firewall → Options → allow
  `mygitui` (add it manually: `/Applications/mygitui.app`).
- **Linux (ufw):** `sudo ufw allow in on <your-lan-interface> to any port 9410 proto tcp`
  (restrict to your LAN interface, e.g. `wlan0`/`enp3s0`).

Guest/public Wi-Fi client isolation will block discovery and
connections regardless of firewall rules — use a trusted LAN, a
matching VPN (Tailscale/WireGuard addresses work like LAN addresses),
or a phone hotspot with the computer on the same hotspot.

## Troubleshooting

The Remote Access card is the diagnostics surface: enabled state,
listening addresses, Host fingerprint, paired Clients with grants,
and connection state. CLI equivalents:

- `mygitui host admin status` — daemon, pairing, and grant state
  (legacy pairings show as `SUSPENDED` — see
  [Pairing and permissions](pairing-permissions.md)).
- `mygitui host admin fingerprint` — the identity Clients pin.

Common causes of failure: Remote Access still disabled, firewall
blocking 9410, client isolation on the router/guest network,
certificate not yet trusted in the browser (pairing itself is
unaffected — the Android app pins by fingerprint), or the Host moving
to a new IP (rediscovers by pinned identity on Android; browsers need
the new address or the `.local` name).
