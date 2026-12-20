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

## Finding Hosts on the network

With **Find Hosts on this network** on (Settings → Hosts; on by
default), the desktop and Android apps browse the LAN for
`_mygitui._tcp` while the app is visible and list what they find under
*Nearby*, marking the ones this device is already paired with. The rest
are one tap from pairing. Discovery never pairs on its own: the pairing
ceremony still checks the Host's fingerprint.

- Browsing is mDNS (UDP multicast to port 5353). Client isolation, many
  guest networks and some VPNs drop multicast, so nothing is listed
  there — the Host itself stays reachable at `https://<host>:9410` and
  can be added by address.
- A Host announces every non-loopback address it has, Docker and VPN
  bridges included. When there are several, the app tries each on the
  announced port and offers the one that answers.
- Android 17 and later ask for **Local network access** the first time
  the app looks for or connects to a Host on the LAN. While it is
  denied neither works; allow it in the app's system settings.
- A paired Host that moves (new DHCP lease, Wi-Fi to Ethernet) needs no
  re-pairing: as soon as it is announced again under the recorded
  fingerprint, its saved address is updated. Only the address changes —
  connections are still authenticated by the key pinned at pairing.

## Troubleshooting

The Remote Access card is the diagnostics surface: enabled state,
listening addresses, Host fingerprint, paired Clients with grants,
and connection state. CLI equivalents:

- `mygitui host admin status` — daemon, pairing, and grant state
  (legacy pairings show as `SUSPENDED` — see
  [Pairing and permissions](pairing-permissions.md)).
- `mygitui host admin fingerprint` — the identity Clients pin.
- `mygitui host admin remote-access status` — the Remote Access switch,
  port and whether the Host is announced (the setting as saved; the
  daemon applies it on its next start).

Common causes of failure: Remote Access still disabled, firewall
blocking 9410, client isolation on the router/guest network,
certificate not yet trusted in the browser (pairing itself is
unaffected — the Android app pins by fingerprint), or the Host having
moved to a new IP (the apps update a paired Host's address through
discovery, see above; in a browser, enter the new address or use the
`.local` name).
