# 0005 — Editor buffers are Session state under a single edit lock

Dirty editor buffers move from today's deliberately memory-only Client state into the **Session**: the **Host daemon** persists each buffer's content plus its base file version, one attached **Client** holds the edit lock at a time (presence shown; other Clients get a live read-only view), disconnecting releases the lock but not the buffer, and saving is version-guarded by the daemon with a conflict dialog when the file changed underneath the buffer.

Why: roaming is the point of the Session model — unsaved work must survive switching Clients, which per-Client buffers cannot do (they die with the Client process, as today). Considered and rejected: per-Client buffers (divergent unsaved states per machine, contradicts Session ownership); simultaneous co-typing in one buffer (live multi-author editing is excluded by the lock in this release — a labelled read-only state for non-holders, never a silent override).
