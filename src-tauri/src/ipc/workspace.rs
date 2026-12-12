//! .gitignore quick-add commands (the file-browser/workspace writes live in
//! [`crate::workspace`]). `gitignore_add` is a pure workdir file write (no
//! git objects touched — the FS-only twin of `repo_read_file`'s no-mutex
//! shortcut); `gitignore_templates` serves the curated builtin list.
//! Remote repos write through the engine (idempotent exact-line dedupe).

use std::path::Path;

use serde::Serialize;
use tauri::State;
use ts_rs::TS;

use crate::engine::types::RepoId;
use crate::repo::RepoManager;

use super::{enqueue_remote_mutation, finish_op, get_handle};

/// One curated builtin gitignore template (the `gitignore_templates` reply,
/// mirroring the contracts.md shape `{name, description, patterns}`).
/// `patterns` is ONE newline-joined `.gitignore` snippet (no trailing
/// newline); the FE applies it line-by-line via `gitignore_add`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, TS)]
#[ts(export)]
pub struct GitignoreTemplate {
    pub name: String,
    pub description: String,
    pub patterns: String,
}

/// The curated template list. Small and accurate on purpose: real
/// `.gitignore` patterns only (GitHub gitignore / gitignore.io canon).
pub fn gitignore_templates_list() -> Vec<GitignoreTemplate> {
    let entry = |name: &str, description: &str, lines: &[&str]| GitignoreTemplate {
        name: name.to_owned(),
        description: description.to_owned(),
        patterns: lines.join("\n"),
    };
    vec![
        entry(
            "Node",
            "Node.js / npm / yarn / pnpm projects",
            &[
                "node_modules/",
                "npm-debug.log*",
                "yarn-debug.log*",
                "yarn-error.log*",
                "pnpm-debug.log*",
                ".npm",
                ".eslintcache",
                "coverage/",
            ],
        ),
        entry(
            "Rust",
            "Cargo projects (build output, backups)",
            &["/target", "**/*.rs.bk"],
        ),
        entry(
            "Python",
            "CPython bytecode, packaging, tool caches",
            &[
                "__pycache__/",
                "*.py[cod]",
                "*.egg-info/",
                ".eggs/",
                "build/",
                "dist/",
                ".venv/",
                "venv/",
                ".pytest_cache/",
                ".mypy_cache/",
                ".ruff_cache/",
            ],
        ),
        entry(
            "C++",
            "Object files, binaries, build directories",
            &[
                "*.o", "*.obj", "*.out", "*.a", "*.lib", "*.so", "*.so.*", "*.dylib", "*.dll",
                "*.exe", "build/", "bin/", "Debug/", "Release/", "x64/", "x86/",
            ],
        ),
        entry(
            "Go",
            "Compiled binaries, test artifacts, vendor tree",
            &[
                "*.exe", "*.exe~", "*.dll", "*.so", "*.dylib", "*.test", "*.out", "vendor/",
            ],
        ),
        entry(
            "Java",
            "Class/jar output, Maven + Gradle artifacts",
            &[
                "*.class",
                "*.jar",
                "*.war",
                "*.ear",
                "target/",
                "build/",
                "out/",
                ".gradle/",
                ".settings/",
                ".classpath",
                ".project",
            ],
        ),
        entry(
            "macOS",
            "Finder metadata and resource forks",
            &[
                ".DS_Store",
                ".AppleDouble",
                ".LSOverride",
                "._*",
                ".Spotlight-V100",
                ".Trashes",
                ".fseventsd",
            ],
        ),
        entry(
            "Windows",
            "Explorer metadata and the recycle bin",
            &[
                "Thumbs.db",
                "Thumbs.db:encryptable",
                "ehthumbs.db",
                "ehthumbs_vista.db",
                "Desktop.ini",
                "$RECYCLE.BIN/",
                "*.lnk",
            ],
        ),
        entry(
            "VS Code",
            "Editor settings except shared workspace files",
            &[
                ".vscode/*",
                "!.vscode/settings.json",
                "!.vscode/tasks.json",
                "!.vscode/launch.json",
                "!.vscode/extensions.json",
                "*.code-workspace",
            ],
        ),
        entry(
            "JetBrains",
            "IDE workspace files and build output",
            &[".idea/", "*.iml", "*.ipr", "*.iws", "out/"],
        ),
        entry(
            "Svelte",
            "SvelteKit / Svelte build and cache dirs",
            &[".svelte-kit/", "build/", "dist/", ".vercel", ".netlify"],
        ),
        entry(
            "Vite",
            "Vite output, caches, local env files",
            &["dist/", "dist-ssr/", "*.local", ".vite/"],
        ),
        entry(
            "Terraform",
            "State, variable values, crash logs, overrides",
            &[
                "*.tfstate",
                "*.tfstate.*",
                "*.tfvars",
                "*.tfvars.json",
                ".terraform/",
                "crash.log",
                "crash.*.log",
                "override.tf",
                "override.tf.json",
                "*_override.tf",
                "*_override.tf.json",
                ".terraformrc",
                "terraform.rc",
            ],
        ),
        entry(
            "Unreal",
            "Unreal Engine generated content",
            &[
                "Build/",
                "Binaries/",
                "DerivedDataCache/",
                "Intermediate/",
                "Saved/",
                ".vs/",
            ],
        ),
        entry(
            "Unity",
            "Unity library, temp, logs and build output",
            &[
                "[Ll]ibrary/",
                "[Tt]emp/",
                "[Oo]bj/",
                "[Bb]uild/",
                "[Bb]uilds/",
                "[Ll]ogs/",
                "[Uu]serSettings/",
                "MemoryCaptures/",
                "sysinfo.txt",
                "crashlytics-build.properties",
            ],
        ),
    ]
}

/// Append `pattern` to the repo-root `.gitignore` (creating the file when
/// missing). Idempotent: an existing exact line match is left untouched.
/// Validation: the pattern must be non-empty and a single line.
pub(crate) fn gitignore_add_sync(root: &Path, pattern: &str) -> Result<(), String> {
    if pattern.contains('\n') || pattern.contains('\r') {
        return Err("gitignore pattern must be a single line".to_string());
    }
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("gitignore pattern is empty".to_string());
    }
    let file = root.join(".gitignore");
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    if existing.lines().any(|line| line == pattern) {
        return Ok(()); // already present (exact line match)
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(pattern);
    updated.push('\n');
    std::fs::write(&file, updated).map_err(|e| format!("writing .gitignore failed: {e}"))
}

/// Append one pattern to the repo-root `.gitignore` (contracts.md M4
/// quick-add). Pure workdir file write — no git objects touched, so like
/// the other FS-only commands it does not take the op queue; the watcher /
/// poller picks the change up. Remote repos write through the engine
/// (idempotent exact-line dedupe, same rule).
#[tauri::command(rename_all = "snake_case")]
pub async fn gitignore_add(
    repo_id: RepoId,
    pattern: String,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "gitignore",
            move |git, _ws| git.gitignore_add(&pattern),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || gitignore_add_sync(Path::new(&root), &pattern))
        .await
        .map_err(|e| format!("gitignore_add task failed: {e}"))?
}

/// Synchronous body of [`gitignore_apply_template`]: appends every unseen line
/// of `template` under a `# <name>` header in a single write.
pub(crate) fn gitignore_apply_template_sync(
    root: &Path,
    template: &GitignoreTemplate,
) -> Result<(), String> {
    let file = root.join(".gitignore");
    let existing = std::fs::read_to_string(&file).unwrap_or_default();
    let mut updated = existing.clone();
    let fresh: Vec<&str> = template
        .patterns
        .lines()
        .filter(|line| !existing.lines().any(|old| old == *line))
        .collect();
    if fresh.is_empty() {
        return Ok(()); // everything already ignored
    }
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&format!("# {}", template.name));
    updated.push('\n');
    for line in fresh {
        updated.push_str(line);
        updated.push('\n');
    }
    std::fs::write(&file, updated).map_err(|e| format!("writing .gitignore failed: {e}"))
}

/// Applies a builtin gitignore template by name: appends every pattern
/// (idempotent per line, same rule as `gitignore_add`) under a
/// `# <name>` comment header in ONE write.
#[tauri::command(rename_all = "snake_case")]
pub async fn gitignore_apply_template(
    repo_id: RepoId,
    name: String,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    let template = gitignore_templates_list()
        .into_iter()
        .find(|t| t.name.eq_ignore_ascii_case(&name))
        .ok_or_else(|| format!("no gitignore template named `{name}`"))?;
    if let Some(remote) = handle.remote() {
        // The remote engine dedupes per line (exact match), so re-applying
        // a template is idempotent remotely too — header line included.
        let block = format!("# {}\n{}", template.name, template.patterns);
        return finish_op(enqueue_remote_mutation(
            &handle,
            remote,
            "gitignore",
            move |git, _ws| git.gitignore_append_block(&block),
        ))
        .await;
    }
    let root = handle.root.clone();
    tauri::async_runtime::spawn_blocking(move || {
        gitignore_apply_template_sync(Path::new(&root), &template)
    })
    .await
    .map_err(|e| format!("gitignore_apply_template task failed: {e}"))?
}

/// The curated builtin gitignore templates (`{name, description, patterns}`).
#[tauri::command(rename_all = "snake_case")]
pub fn gitignore_templates() -> Vec<GitignoreTemplate> {
    gitignore_templates_list()
}

#[cfg(test)]
mod m4_gitignore_tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mygitui-gi-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn gitignore_add_creates_appends_and_dedups() {
        let dir = scratch("ok");
        // Creates the file.
        gitignore_add_sync(&dir, "node_modules/").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "node_modules/\n"
        );
        // Appends, normalizing a missing trailing newline first.
        std::fs::write(dir.join(".gitignore"), "target").unwrap();
        gitignore_add_sync(&dir, "*.log").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "target\n*.log\n"
        );
        // Exact-line dedup is a no-op (whitespace-trimmed pattern).
        gitignore_add_sync(&dir, "  *.log  ").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "target\n*.log\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gitignore_add_rejects_empty_and_newlines() {
        let dir = scratch("bad");
        assert!(gitignore_add_sync(&dir, "   ").is_err());
        assert!(gitignore_add_sync(&dir, "a\nb").is_err());
        assert!(gitignore_add_sync(&dir, "a\r\nb").is_err());
        assert!(
            !dir.join(".gitignore").exists(),
            "nothing written on rejection"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn templates_are_curated_unique_and_wellformed() {
        let templates = gitignore_templates_list();
        assert!(templates.len() >= 15, "curated list: {}", templates.len());
        let mut names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "template names must be unique");
        for t in &templates {
            assert!(!t.description.is_empty(), "{}: description", t.name);
            assert!(!t.patterns.is_empty(), "{}: patterns", t.name);
            assert!(!t.patterns.contains('\r'), "{}: no CR", t.name);
            assert!(
                !t.patterns.ends_with('\n'),
                "{}: no trailing newline (FE joins lines)",
                t.name
            );
            assert!(
                t.patterns.lines().all(|l| !l.trim().is_empty()),
                "{}: no blank pattern lines",
                t.name
            );
        }
        // Serializes with the documented field names.
        let json = serde_json::to_value(&templates).unwrap();
        assert_eq!(json[0]["name"], templates[0].name);
        assert_eq!(json[0]["patterns"], templates[0].patterns);
    }

    #[test]
    fn gitignore_apply_template_writes_once_and_is_idempotent() {
        let dir = scratch("tpl");
        let rust_tpl = gitignore_templates_list()
            .into_iter()
            .find(|t| t.name == "Rust")
            .unwrap();
        gitignore_apply_template_sync(&dir, &rust_tpl).unwrap();
        let first = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(first, "# Rust\n/target\n**/*.rs.bk\n");
        // Re-applying is a complete no-op.
        gitignore_apply_template_sync(&dir, &rust_tpl).unwrap();
        let second = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
        assert_eq!(second, first);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
