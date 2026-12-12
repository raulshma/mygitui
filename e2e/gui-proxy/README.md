# GUI-level Local-Host proxy E2E (manual harness)

Boots the real Tauri app under Xvfb in Docker, drives it over WebDriver
(tauri-driver), and verifies the default-on Local-Host proxy path:
`host_ensure_local` → `mgp_local_request` repo_open/create/write/stage/
commit/status against the Local Host daemon, plus a bridged
`repo-changed` event delivered to a frontend-style JS listener after an
external file change.

Requires: docker, a built `src-tauri/target/debug/mygitui`, and a
tauri-driver binary (`cargo install tauri-driver --root /tmp/tdriver`).

```bash
cp src-tauri/target/debug/mygitui /tmp/opencode/guiimg/mygitui # see Dockerfile.gui build context
docker build -t mygitui-gui e2e/gui-proxy -f e2e/gui-proxy/Dockerfile.gui
# (build context must contain the binary + cdp_test.py inputs; see Dockerfile.gui)
docker run --rm \
  -v /tmp/tdriver/bin/tauri-driver:/usr/local/bin/tauri-driver:ro \
  -v "$PWD/e2e/gui-proxy/guiscript.sh:/guiscript.sh:ro" \
  --entrypoint bash mygitui-gui /guiscript.sh
```

Expected tail: `GUI E2E PASS`. The script is a manual harness (not part
of `npm run test:e2e`) because it needs Docker + Xvfb + tauri-driver.

`guiscript-ui.sh` additionally boots the app bare (no driver), waits for
the splash to fade, opens a repo via second-instance argv, and compares
screenshots. In the trixie/WebKitGTK 4.1 container the webview renders
first paint (splash) but JS module execution does not progress to mount
— an environment quirk of that WebKit build under Xvfb (the same
binary's JS executes fine when evaluated via WebDriver). Treat the
screenshot script as a rendering smoke, not a mount assertion.
