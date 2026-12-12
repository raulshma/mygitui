# 0004 — Host daemon runs as the Host user, never as root/SYSTEM

The **Host daemon** runs as the logged-in **Host** user on every OS — LaunchAgent (macOS), `systemd --user` with linger for headless Linux, per-user logon task/service account (Windows) — autostarting at login, stoppable by that user, and installable without administrator rights.

Why: git identity and signing, credential helpers, `gh` auth, ssh-agent, and the OS keychain are all properties of that user; a root/SYSTEM daemon would silently operate with the wrong credentials on every Host-executed operation and would be a standing privilege-escalation target holding repo write access. Considered and rejected: a system service (always-on and headless-friendly, but wrong-identity by construction — the credential-locality decision in ADR 0002 makes this unworkable, not merely imperfect).
