#!/bin/sh
# Regenerate src-tauri/src/mgp_ops.rs from the Tauri invoke_handler registry.
python3 - "$1" <<'PY'
import re, pathlib, sys
root = pathlib.Path(sys.argv[1] if len(sys.argv)>1 else '.')
src = (root/'src-tauri/src/lib.rs').read_text()
body = src.split('generate_handler![')[1].split('])')[0]
names = sorted(set(re.findall(r'[\w:]+::(\w+),', body)))
out = ("//! Generated op registry: every Tauri command name is also an MGP `op`\n"
       "//! (spec 02.5 — payloads identical, see docs/contracts.md). Regenerate\n"
       "//! with scripts/gen-mgp-ops.sh\npub const ALL_OPS: &[&str] = &[\n"
       + "".join(f'    "{n}",\n' for n in names) + "];\n")
(root/'src-tauri/src/mgp_ops.rs').write_text(out)
print(f"mgp_ops: {len(names)} ops")
PY
