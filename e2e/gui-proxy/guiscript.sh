set -u
Xvfb :99 -screen 0 1280x800x24 > /tmp/xvfb.log 2>&1 &
sleep 1
export DISPLAY=:99 MYGITUI_HOST_DATA=/tmp/hostdata XDG_RUNTIME_DIR=/tmp/run HOME=/tmp/home RUST_LOG=debug
mkdir -p /tmp/run /tmp/home /tmp/repo
cd /tmp/repo && git init -q . && git config user.email e2e@example.com && git config user.name E2E && echo init > README.md && git add . && git commit -qm init

tauri-driver --port 4444 > /tmp/driver.log 2>&1 &
sleep 2

python3 - <<'PY'
import json, time, urllib.request

BASE = "http://127.0.0.1:4444"

def req(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data, method=method,
                               headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(r, timeout=30) as resp:
        return json.loads(resp.read())

# Create WebDriver session against the real app binary.
sess = req("POST", "/session", {"capabilities": {"alwaysMatch": {
    "tauri:options": {"application": "/usr/local/bin/mygitui"},
}}})
sid = sess["value"]["sessionId"]
print("SESSION:", sid)

def execute(script):
    return req("POST", f"/session/{sid}/execute/sync", {"script": script, "args": []})["value"]

def invoke_async(expr):
    """Run a promise-returning JS expr; poll window.__r for completion."""
    execute(f"window.__r = {{done:false}}; {expr}.then(v => {{window.__r = {{done:true, v}}}}).catch(e => {{window.__r = {{done:true, e:String(e)}}}}); return 'started';")
    deadline = time.time() + 30
    while time.time() < deadline:
        r = execute("return window.__r")
        if isinstance(r, dict) and r.get("done"):
            if "e" in r: raise RuntimeError(f"invoke failed: {r['e']}")
            return r.get("v")
        time.sleep(0.2)
    raise TimeoutError("invoke timed out")

# Wait for Tauri internals (app boot + webview load).
deadline = time.time() + 60
while time.time() < deadline:
    try:
        v = execute("return typeof window.__TAURI_INTERNALS__ !== 'undefined' && typeof window.__TAURI_INTERNALS__.invoke === 'function'")
        if v: break
    except Exception:
        pass
    time.sleep(0.5)
print("TAURI INTERNALS READY")
# The driver may attach to the pre-navigation about:blank target of the
# app webview; navigate it to the app URL explicitly.
try:
    print("NAVIGATE:", execute("location.href = 'tauri://localhost/'; return 'nav'"))
except Exception as e:
    print("NAVIGATE ERR:", e)
# Wait for the actual app page (not about:blank): Svelte mounts into #app.
deadline = time.time() + 45
while time.time() < deadline:
    try:
        v = execute("return document.readyState === 'complete' && (document.querySelector('#app')?.childElementCount || 0) > 0")
        if v: break
    except Exception:
        pass
    time.sleep(0.5)
print("APP MOUNTED:", v, "URL:", execute("return location.href"))


def mgp(op, params):
    return invoke_async(f"window.__TAURI_INTERNALS__.invoke('mgp_local_request', {{op: {json.dumps(op)}, params: {json.dumps(params)}, session_id: null}})")

ensure = invoke_async("window.__TAURI_INTERNALS__.invoke('host_ensure_local', {auto_register: true})")
print("ENSURE LOCAL:", json.dumps(ensure)[:160])

info = mgp("repo_open", {"path": "/tmp/repo"})
print("REPO_OPEN:", json.dumps(info)[:220])
repo_id = info["repo_id"]

# Register the repo-changed listener now that IPC + origin are proven.
execute("""window.__events = [];
window.__listenErr = null;
const id = window.__TAURI_INTERNALS__.transformCallback((e) => { window.__events.push(e); });
window.__TAURI_INTERNALS__.invoke('plugin:event|listen', {event: 'repo-changed', handler: id, target: {kind: 'Any'}}).then(()=>{window.__listenerReady = true;}).catch(e=>{window.__listenErr = String(e);});
return 'registering';""")
deadline = time.time() + 15
while time.time() < deadline:
    if execute("return window.__listenerReady === true"): break
    time.sleep(0.3)
print("LISTENER READY:", execute("return window.__listenerReady === true"), "ERR:", execute("return window.__listenErr"))

for op, params in [
    ("repo_create_entry", {"repo_id": repo_id, "path": "a.txt", "kind": "file"}),
    ("repo_write_file", {"repo_id": repo_id, "path": "a.txt", "content_b64": "aGVsbG8K", "expected_mtime_ms": None}),
    ("stage_all", {"repo_id": repo_id, "unstage": False}),
]:
    out = mgp(op, params); print(op.upper(), "OK", json.dumps(out)[:120])

sha = mgp("commit", {"repo_id": repo_id, "options": {"message": "gui-e2e", "amend": False, "no_verify": False, "allow_empty": False}})
print("COMMIT:", sha)
assert isinstance(sha, str) and len(sha) >= 7

status = mgp("repo_status", {"repo_id": repo_id})
print("STATUS entries:", len(status.get("entries", [])))

# Self-emit sanity: does plugin:event|listen delivery reach our handler?
execute("window.__TAURI_INTERNALS__.invoke('plugin:event|emit', {event: 'repo-changed', payload: {repo_id: 'selftest'}}).catch(e=>{window.__emitErr=String(e)}); return 'emitting';")
time.sleep(1)
print("SELF-EMIT EVENTS:", execute("return JSON.stringify(window.__events || [])"))
print("SELF-EMIT ERR:", execute("return window.__emitErr || null"))

with open("/tmp/repo/a.txt", "a") as f: f.write("changed\n")
got = None
deadline = time.time() + 20
while time.time() < deadline:
    evts = execute("return window.__events || []")
    if isinstance(evts, list):
        for e in evts:
            payload = e.get("payload", e) if isinstance(e, dict) else e
            if isinstance(payload, dict) and payload.get("repo_id") == repo_id:
                got = payload; break
    if got: break
    time.sleep(0.3)
print("BRIDGED EVENT:", json.dumps(got)[:300] if got else None)
print("GUI E2E PASS" if got else "GUI E2E FAIL")

req("DELETE", f"/session/{sid}")
PY
echo "driver log:"
tail -5 /tmp/driver.log 2>/dev/null
pkill -x mygitui 2>/dev/null; pkill -f tauri-driver 2>/dev/null; echo gui-script-done
