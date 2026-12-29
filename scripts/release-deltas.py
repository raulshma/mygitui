"""Add optional signed zstd patches to the release after all Tauri builds finish."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from urllib.parse import unquote, urlsplit


def fetch(tag, name, dest):
    subprocess.run(["gh", "release", "download", tag, "--pattern", name,
                    "--output", dest], check=True)


def asset(url):
    name = unquote(urlsplit(url).path.split("/")[-1])
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.+-]*", name):
        raise ValueError(f"Unsupported release asset {name!r}")
    return name


def make_patch(base, target, patch, version):
    if max(base.stat().st_size, target.stat().st_size) > 256 * 1024**2:
        return None
    subprocess.run(["zstd", "-q", "-10", f"--patch-from={base}", target,
                    "-o", patch], check=True)
    if patch.stat().st_size * 10 > target.stat().st_size * 9:
        return None
    restored = patch.parent / "restored"
    subprocess.run(["zstd", "-q", "-d", f"--patch-from={base}", patch,
                    "-o", restored], check=True)
    if restored.read_bytes() != target.read_bytes():
        raise ValueError("Patch did not reconstruct the release asset")
    subprocess.run(["node_modules/.bin/tauri", "signer", "sign",
                    "--app-version", version, patch], check=True,
                   stdout=subprocess.DEVNULL)
    return {"sha256": hashlib.sha256(base.read_bytes()).hexdigest(),
            "signature": Path(f"{patch}.sig").read_text().strip()}


def publish(directory, tag):
    # The current tag may already be published (and thus "latest") by
    # the time this runs; the base is the newest OTHER release.
    releases = json.loads(subprocess.check_output(
        ["gh", "release", "list", "--json", "tagName"], text=True))
    previous = next((r["tagName"] for r in releases if r["tagName"] != tag), None)
    if not previous or previous == tag:
        return
    assets = subprocess.check_output(
        ["gh", "release", "view", previous, "--json", "assets",
         "--jq", ".assets[].name"], text=True).splitlines()
    if "latest.json" not in assets:
        print("Previous release has no updater manifest, skipping patches")
        return
    manifest = directory / "latest.json"
    fetch(previous, "latest.json", directory / "previous.json")
    fetch(tag, "latest.json", manifest)
    old = json.loads((directory / "previous.json").read_text())
    new = json.loads(manifest.read_text())
    if "platforms" not in old:
        return
    deltas = {}
    seen = set()
    for platform, entry in new["platforms"].items():
        url = entry["url"]
        if platform not in old["platforms"] or url in seen:
            continue
        seen.add(url)
        folder = directory / str(len(seen))
        folder.mkdir()
        base, target = folder / "base", folder / "target"
        previous_asset = asset(old["platforms"][platform]["url"])
        if previous_asset not in assets:
            continue
        fetch(previous, previous_asset, base)
        fetch(tag, asset(url), target)
        patch = folder / (asset(url) + ".zst")
        info = make_patch(base, target, patch, new["version"].lstrip("v"))
        if not patch.exists():
            print(f"{platform} exceeds the 256 MiB patch limit")
            continue
        if info:
            subprocess.run(["gh", "release", "upload", tag, patch, "--clobber"], check=True)
            deltas[url] = {**info, "from": old["version"].lstrip("v")}
        print(f"{platform}: {patch.stat().st_size} patch bytes / {target.stat().st_size} full bytes")
    if deltas:
        new["deltas"] = deltas
        manifest.write_text(json.dumps(new, indent=2) + "\n")
        subprocess.run(["gh", "release", "upload", tag, manifest, "--clobber"], check=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        publish(Path(tmp), os.environ["GITHUB_REF_NAME"])
