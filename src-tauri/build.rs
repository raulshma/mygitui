fn main() {
    // `tauri.conf.json` sets `"version": "../package.json"`, which `tauri-build`
    // does not register with Cargo automatically. Watching it here ensures
    // incremental builds re-embed `PackageInfo`, Windows resources, and macOS
    // Info.plist whenever `package.json` is bumped.
    println!("cargo:rerun-if-changed=../package.json");
    tauri_build::build()
}
