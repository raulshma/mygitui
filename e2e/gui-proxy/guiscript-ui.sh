set -u
set -x
Xvfb :99 -screen 0 1280x800x24 > /tmp/xvfb.log 2>&1 &
sleep 1
export DISPLAY=:99 MYGITUI_HOST_DATA=/tmp/hostdata XDG_RUNTIME_DIR=/tmp/run HOME=/tmp/home RUST_LOG=debug
mkdir -p /tmp/run /tmp/home /tmp/repo
cd /tmp/repo && git init -q . && git config user.email e2e@example.com && git config user.name E2E && echo init > README.md && git add . && git commit -qm init

dbus-run-session -- /usr/local/bin/mygitui > /tmp/app.log 2>&1 &
APP=$!
sleep 20

shot_stats() {
  import -window root "$1" 2>/dev/null
  identify -verbose "$1" 2>/dev/null | grep -E "^  mean:|  Colors:|    mean:" | head -3
  identify -format "colors=%k mean=%[fx:mean*255] size=%b\n" "$1" 2>/dev/null
}

echo "== window list =="
xdotool search --name "mygitui" getwindowname %@ 2>/dev/null || echo "no xdotool window match"

echo "== screenshot 1 (mounted UI expected after splash fade) =="
shot_stats /tmp/shot1.png

echo "== open repo via second-instance argv (shipped cli-args path) =="
timeout 10 /usr/local/bin/mygitui /tmp/repo; echo "second instance rc=$?"
sleep 8

echo "== screenshot 2 (repo tab open expected) =="
shot_stats /tmp/shot2.png

python3 - <<'PY'
import subprocess, re
def stats(path):
    out = subprocess.run(["identify","-format","colors=%k mean=%[fx:mean*255]","-define","identify:verbose=false",path],capture_output=True,text=True).stdout
    m = re.search(r"colors=(\d+) mean=([0-9.]+)", out)
    return (int(m.group(1)), float(m.group(2))) if m else (0, 0.0)
c1, m1 = stats("/tmp/shot1.png")
c2, m2 = stats("/tmp/shot2.png")
diff = subprocess.run(["compare","-metric","AE","/tmp/shot1.png","/tmp/shot2.png","null:"],capture_output=True,text=True)
print(f"shot1 colors={c1} mean={m1:.1f}")
print(f"shot2 colors={c2} mean={m2:.1f}")
print("pixel diff (AE):", diff.stderr.strip(), diff.stdout.strip())
mounted = c1 > 60  # splash-only was 11 colors, mean ~10
changed = diff.stderr.strip() not in ("0 (0)", "0") and diff.stderr.strip() != ""
print("UI MOUNTED:", mounted)
print("UI CHANGED AFTER OPEN:", changed)
PY

echo "== daemon log (auto-started by GUI ensure) =="
grep -c "local socket listening" /tmp/hostdata/logs/mygitui.log 2>/dev/null || echo "no daemon log"
grep -m2 "mgp frame from client" /tmp/hostdata/logs/mygitui.log 2>/dev/null | cut -c1-160

kill $APP 2>/dev/null
echo gui-ui-done
