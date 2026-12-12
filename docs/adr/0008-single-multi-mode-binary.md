# 0008 — One multi-mode binary carries Client sidecar, Host daemon, Relay, and admin CLI

All four roles ship as one binary per OS/architecture: the desktop app embeds it as its sidecar (powering the Local Host and serving as the assisted-install push source), `host daemon` runs the Host daemon, `relay serve` runs the self-hostable Relay, and `host …` provides the headless admin CLI (pairing codes, autostart registration, manual install, status).

Why: separate app/daemon/Relay artifacts would bake component version skew into every release — the exact condition the Client↔daemon protocol-version tolerance window exists to forgive occasionally, not to live with permanently. One artifact also means assisted installation pushes precisely the build the Client was released with. Considered and rejected: three packages with independent versioning (three pipelines, guaranteed skew, and a daemon-upgrade story that can drift from the Client that must perform it).
