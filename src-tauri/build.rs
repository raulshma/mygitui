fn main() {
    // `tauri.conf.json` sets `"version": "../package.json"`, which `tauri-build`
    // does not register with Cargo automatically. Watching it here ensures
    // incremental builds re-embed `PackageInfo`, Windows resources, and macOS
    // Info.plist whenever `package.json` is bumped.
    println!("cargo:rerun-if-changed=../package.json");
    // Any Rust source change must re-mint MYGITUI_BUILD_ID (below): the
    // Local Host daemon reports it in the Hello ack so a Client built
    // from newer sources can tell a same-version stale daemon (left
    // running across a rebuild) apart from a current one and restart
    // it — `CARGO_PKG_VERSION` alone is unchanged across rebuilds.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rustc-env=MYGITUI_BUILD_ID={}", build_id());
    tauri_build::build();
    embed_web_bundle();
}

/// Per-build fingerprint embedded via `MYGITUI_BUILD_ID`: git short hash
/// (when building inside a checkout) plus the build time, so every
/// produced binary is distinguishable from any daemon left running by
/// an earlier build of the same package version.
fn build_id() -> String {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let hash = std::process::Command::new("git")
        .args([
            "-C",
            &manifest_dir.join("..").display().to_string(),
            "rev-parse",
            "--short",
            "HEAD",
        ])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match hash {
        Some(h) => format!("{h}-{secs}"),
        None => format!("build-{secs}"),
    }
}

/// Copy the frontend build (`../dist`, produced by `npm run build` via the
/// Tauri `beforeBuildCommand`) into `$OUT_DIR/web` so the Host daemon can
/// serve the browser Client from the binary itself (spec 05.5) with zero
/// extra files. When dist is absent (bare `cargo test` on a fresh checkout)
/// a placeholder index is embedded instead — serving behavior then matches
/// the old "bundle not installed" fallback page.
fn embed_web_bundle() {
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_web = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("web");
    println!("cargo:rerun-if-changed=../dist");
    let dist = manifest_dir.join("../dist");
    std::fs::create_dir_all(&out_web).expect("create OUT_DIR/web");
    if dist.join("index.html").exists() {
        copy_recursive(&dist, &out_web);
    } else {
        std::fs::write(
            out_web.join("index.html"),
            "<!doctype html><title>mygitui</title><p>mygitui web bundle not embedded in this build. Run <code>npm run build</code> and rebuild, or place a build in the daemon data dir's <code>web/</code> folder (spec 05.5).</p>",
        )
        .expect("write placeholder index");
    }
}

fn copy_recursive(src: &std::path::Path, dst: &std::path::Path) {
    for entry in std::fs::read_dir(src).expect("read dist dir") {
        let entry = entry.expect("dist entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            std::fs::create_dir_all(&to).expect("create web subdir");
            copy_recursive(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy web asset");
        }
    }
}
