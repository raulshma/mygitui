//! Engine tests against read-only fixture repos (scripts/make-fixtures.sh)
//! plus self-contained temp repos for anything that needs to write.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use git2::{IndexAddOption, Repository};

use super::git_engine::{EngineError, GitEngine};
use super::libgit2::Libgit2Engine;
// Shared repo_read_file IPC cap (the blob oversize test reads the same bound).
use super::types::{
    BlameQuery, ChangeKind, CommitOptions, DiffRenderOptions, DiffSide, GitSignature, LineRange,
    LogFilter, StageRequest, StageTarget, WhitespaceMode,
};
#[cfg(unix)]
use super::types::{SubmoduleChange, GITLINK_MODE};
use crate::filekind::FileKind;
use crate::ipc::diff::READ_FILE_MAX_BYTES;

static ENGINE: Libgit2Engine = Libgit2Engine::new();

fn fixtures_dir() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    [
        manifest.join("../fixtures"),
        manifest.join("../../fixtures"),
    ]
    .into_iter()
    .find(|dir| dir.join("basic").is_dir())
    .unwrap_or_else(|| manifest.join("../fixtures"))
}

fn fixture(name: &str) -> PathBuf {
    let dir = fixtures_dir().join(name);
    assert!(
        dir.is_dir(),
        "fixture `{name}` missing under {} — run `bash scripts/make-fixtures.sh`",
        fixtures_dir().display()
    );
    dir
}

fn open_fixture(name: &str) -> Repository {
    Repository::open(fixture(name)).expect("open fixture repo")
}

fn find_by_path<'a>(files: &'a [super::types::FileDiff], path: &str) -> &'a super::types::FileDiff {
    files
        .iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("no diff entry for {path}"))
}

// ---------------------------------------------------------------------------
// basic fixture
// ---------------------------------------------------------------------------

#[test]
fn status_reports_untracked_and_branch() {
    let repo = open_fixture("basic");
    let status = ENGINE.status(&repo, None).expect("status");

    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(!status.detached);
    assert!(status.head.is_some());
    assert_eq!((status.ahead, status.behind), (0, 0)); // no upstream configured
    assert!(!status.merging && !status.rebasing && !status.sequencer);

    let notes = status
        .entries
        .iter()
        .find(|e| e.path == "notes.txt")
        .expect("untracked notes.txt in status");
    assert_eq!(notes.worktree, ChangeKind::Untracked);
    assert_eq!(notes.index, ChangeKind::Unmodified);
    assert_eq!(
        status.entries.len(),
        1,
        "basic fixture has exactly one change"
    );
}

#[test]
fn diff_worktree_vs_head_and_index() {
    let repo = open_fixture("basic");

    // Worktree vs HEAD: only the untracked file.
    let worktree = ENGINE
        .diff(&repo, &DiffSide::Head, &DiffSide::Worktree, None, false)
        .expect("diff head..worktree");
    assert_eq!(worktree.len(), 1);
    let notes = find_by_path(&worktree, "notes.txt");
    assert_eq!(notes.additions, 1);
    assert_eq!(notes.deletions, 0);
    assert!(!notes.binary);
    assert!(!notes.is_image);
    let hunk = &notes.hunks[0];
    assert_eq!(hunk.new_start, 1);
    assert_eq!(hunk.lines.len(), 1);
    assert_eq!(hunk.lines[0].origin, '+');
    assert_eq!(hunk.lines[0].text, "scratch notes");
    assert_eq!(hunk.lines[0].new_no, Some(1));

    // Clean index vs HEAD.
    let staged = ENGINE
        .diff(&repo, &DiffSide::Head, &DiffSide::Index, None, false)
        .expect("diff head..index");
    assert!(staged.is_empty(), "index matches HEAD in basic fixture");
}

#[test]
fn diff_between_commits_counts_additions() {
    let repo = open_fixture("basic");
    let files = ENGINE
        .diff(
            &repo,
            &DiffSide::Commit("HEAD~1".into()),
            &DiffSide::Commit("HEAD".into()),
            None,
            false,
        )
        .expect("diff HEAD~1..HEAD");
    assert_eq!(files.len(), 1);
    let util = find_by_path(&files, "src/util.py");
    assert_eq!(util.additions, 2);
    assert_eq!(util.deletions, 0);
    assert_eq!(util.hunks.len(), 1);
    assert!(util.hunks[0].lines.iter().all(|l| l.origin == '+'));
}

#[test]
fn diff_empty_tree_to_commit_shows_all_added() {
    // Root-commit diffs use the well-known empty-tree oid as the old
    // `Commit` side. That oid is a tree (not a commit) and is typically
    // absent from a fresh repo's odb, so `side_tree` must materialize it
    // instead of failing to peel it to a commit.
    const EMPTY_TREE_OID: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let temp = TempRepo::new("diff-empty-tree");
    temp.write("only.txt", "one\ntwo\n");
    temp.add_all_and_commit("root");

    let files = ENGINE
        .diff(
            &temp,
            &DiffSide::Commit(EMPTY_TREE_OID.into()),
            &DiffSide::Commit(temp.head_sha()),
            None,
            false,
        )
        .expect("diff empty-tree..HEAD");
    assert_eq!(files.len(), 1, "every file is added: {files:?}");
    let only = find_by_path(&files, "only.txt");
    assert_eq!(only.additions, 2);
    assert_eq!(only.deletions, 0);
    assert_eq!(only.old_path, None);
    assert!(
        only.hunks[0].lines.iter().all(|l| l.origin == '+'),
        "all-added hunk: {:?}",
        only.hunks
    );

    // The empty tree also resolves as the *new* side (all deleted).
    let reverse = ENGINE
        .diff(
            &temp,
            &DiffSide::Commit(temp.head_sha()),
            &DiffSide::Commit(EMPTY_TREE_OID.into()),
            None,
            false,
        )
        .expect("diff HEAD..empty-tree");
    assert_eq!(reverse.len(), 1, "{reverse:?}");
    let only = find_by_path(&reverse, "only.txt");
    assert_eq!(only.additions, 0);
    assert_eq!(only.deletions, 2);
}

#[test]
fn diff_path_filter_is_component_prefix() {
    let repo = open_fixture("basic");
    let old = DiffSide::Commit("HEAD~2".into());
    let new = DiffSide::Commit("HEAD".into());

    let src = ENGINE
        .diff(&repo, &old, &new, Some(&["src".to_string()]), false)
        .expect("diff src filter");
    assert!(src.len() == 2, "src/main.py + src/util.py, got {src:?}");
    assert!(src.iter().all(|f| f.path.starts_with("src/")));

    let readme = ENGINE
        .diff(&repo, &old, &new, Some(&["README.md".to_string()]), false)
        .expect("diff README filter");
    assert!(
        readme.is_empty(),
        "README unchanged between HEAD~2 and HEAD"
    );
}

#[test]
fn diff_ignore_whitespace_skips_ws_only_changes() {
    let temp = TempRepo::new("diff-ignore-ws");
    temp.write("app.txt", "one\ntwo\n");
    temp.add_all_and_commit("base");

    // Whitespace-only change (trailing spaces): a normal diff reports it,
    // `-w` parity reports nothing.
    temp.write("app.txt", "one  \ntwo\n");
    let strict = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Worktree, None, false)
        .expect("strict diff");
    assert_eq!(strict.len(), 1, "ws-only change visible by default");

    let ignored = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Worktree, None, true)
        .expect("ignore-ws diff");
    // libgit2 keeps the delta entry (the blob oids differ) but strips the
    // hunks — the entry carries no visible content, which is what the FE
    // filters on when the mode is on.
    assert!(
        ignored
            .iter()
            .all(|f| f.hunks.is_empty() && f.additions == 0 && f.deletions == 0),
        "ws-only change carries no visible hunks with ignore_whitespace: {ignored:?}"
    );

    // Content changes still show through: whitespace is not the whole diff.
    temp.write("app.txt", "one  \nthree\n");
    let mixed = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Worktree, None, true)
        .expect("ignore-ws diff with real change");
    let app = find_by_path(&mixed, "app.txt");
    assert_eq!(app.additions, 1);
    assert_eq!(app.deletions, 1);
    assert!(app.hunks[0].lines.iter().any(|l| l.text == "three"));
}

/// `+/-` line texts of `path` in a diff (the visible change surface).
fn changed_texts(files: &[super::types::FileDiff], path: &str) -> Vec<String> {
    let file = find_by_path(files, path);
    file.hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .filter(|l| l.origin == '+' || l.origin == '-')
        .map(|l| l.text.clone())
        .collect()
}

fn render_with(temp: &TempRepo, render: DiffRenderOptions) -> Vec<super::types::FileDiff> {
    ENGINE
        .diff_with_options(
            &temp.repo,
            &DiffSide::Head,
            &DiffSide::Worktree,
            None,
            render,
        )
        .expect("diff with render options")
}

#[test]
fn diff_context_lines_zero_and_five() {
    let temp = TempRepo::new("diff-context");
    let base: String = (1..=20).map(|i| format!("l{i:02}\n")).collect();
    temp.write("app.txt", &base);
    temp.add_all_and_commit("base");
    temp.write("app.txt", &base.replace("l10\n", "l10-mod\n"));

    let context_count = |render: DiffRenderOptions| -> usize {
        let files = render_with(&temp, render);
        let app = find_by_path(&files, "app.txt");
        assert_eq!(app.hunks.len(), 1, "one hunk: {app:?}");
        app.hunks[0]
            .lines
            .iter()
            .filter(|l| l.origin == ' ')
            .count()
    };

    // Default (None) = libgit2's 3 context lines per side.
    let default = DiffRenderOptions {
        whitespace: WhitespaceMode::All,
        context_lines: None,
    };
    assert_eq!(context_count(default), 6, "default context is 3 per side");
    assert_eq!(
        context_count(DiffRenderOptions {
            context_lines: Some(0),
            ..default
        }),
        0,
        "-U0 carries no context lines"
    );
    assert_eq!(
        context_count(DiffRenderOptions {
            context_lines: Some(5),
            ..default
        }),
        10,
        "-U5 widens the hunk to 5 context lines per side"
    );
}

#[test]
fn diff_whitespace_modes_filter_per_mode() {
    let temp = TempRepo::new("diff-ws-modes");
    let base = "alpha\n  beta\ngamma\ndelta\n";
    temp.write("app.txt", base);
    temp.add_all_and_commit("base");

    let at_eol = DiffRenderOptions {
        whitespace: WhitespaceMode::IgnoreAtEol,
        context_lines: None,
    };
    let space_change = DiffRenderOptions {
        whitespace: WhitespaceMode::IgnoreSpaceChange,
        context_lines: None,
    };
    let blank_lines = DiffRenderOptions {
        whitespace: WhitespaceMode::IgnoreBlankLines,
        context_lines: None,
    };
    let all = DiffRenderOptions::default();

    // End-of-line-only change (trailing spaces): visible by default, hidden
    // by at-eol (and by ignore-all).
    temp.write("app.txt", "alpha  \n  beta\ngamma\ndelta\n");
    assert_eq!(
        changed_texts(&render_with(&temp, all), "app.txt"),
        vec!["alpha".to_string(), "alpha  ".to_string()],
        "strict diff shows the EOL change"
    );
    assert!(
        changed_texts(&render_with(&temp, at_eol), "app.txt").is_empty(),
        "ignore-at-eol hides trailing-whitespace changes"
    );

    // Indentation amount change: at-eol keeps it (not an EOL change),
    // space-change hides it, blank-lines keeps it.
    temp.write("app.txt", "alpha\n    beta\ngamma\ndelta\n");
    assert!(
        changed_texts(&render_with(&temp, at_eol), "app.txt")
            .iter()
            .any(|t| t.trim() == "beta"),
        "ignore-at-eol still reports indentation changes"
    );
    assert!(
        changed_texts(&render_with(&temp, space_change), "app.txt").is_empty(),
        "ignore-space-change hides indent-amount changes"
    );
    assert!(
        !changed_texts(&render_with(&temp, blank_lines), "app.txt").is_empty(),
        "ignore-blank-lines keeps content changes"
    );

    // Pure blank-line insertion: only ignore-blank-lines (and ignore-all)
    // hide it.
    temp.write("app.txt", "alpha\n  beta\ngamma\n\ndelta\n");
    assert!(
        changed_texts(&render_with(&temp, blank_lines), "app.txt").is_empty(),
        "ignore-blank-lines hides blank insertions"
    );
    assert!(
        !changed_texts(&render_with(&temp, at_eol), "app.txt").is_empty(),
        "ignore-at-eol keeps blank-line insertions"
    );
}

#[test]
fn stage_and_discard_fingerprint_match_rendered_ws_mode() {
    // The 0.3 caveat scenario (task 1.9): the rendered diff was built with
    // whitespace ignored, so its hunks differ from a default-options
    // recomputation. Without the ws mode on the request the fingerprint
    // must reject; with it, stage/discard resolve against the rendered
    // hunk and apply.
    let temp = TempRepo::new("stage-ws-fingerprint");
    temp.write("app.txt", "one\ntwo\n");
    temp.add_all_and_commit("base");
    // Line 1: EOL-only change (hidden under IgnoreAll). Line 2: real change.
    temp.write("app.txt", "one  \nTWO\n");

    let render = DiffRenderOptions {
        whitespace: WhitespaceMode::IgnoreAll,
        context_lines: None,
    };
    let files = ENGINE
        .diff_with_options(
            &temp.repo,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            render,
        )
        .expect("ws-filtered diff");
    let app = find_by_path(&files, "app.txt");
    let fingerprint = fingerprint_of(&app.hunks[0]);

    let target = || StageTarget::Hunk {
        path: "app.txt".to_string(),
        hunk: 0,
        fingerprint: Some(fingerprint.clone()),
    };

    // Legacy request (no ws mode): the recomputed default diff has a
    // different hunk, so the fingerprint rejects and the index is untouched.
    let err = ENGINE
        .stage(&temp, &stage_req(vec![target()], false))
        .expect_err("default-options recomputation must not match the ws render");
    assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    assert_eq!(
        index_blob(&temp, "app.txt"),
        "one\ntwo\n",
        "index untouched"
    );

    // With the render's ws mode on the request, the same fingerprint lands.
    let mut request = stage_req(vec![target()], false);
    request.whitespace = Some(WhitespaceMode::IgnoreAll);
    ENGINE
        .stage(&temp, &request)
        .expect("stage with matching ws mode");
    assert_eq!(
        index_blob(&temp, "app.txt"),
        "one\nTWO\n",
        "real change staged; the ws-only edit stays unstaged"
    );
}

#[test]
fn discard_fingerprint_matches_rendered_ws_mode() {
    let temp = TempRepo::new("discard-ws-fingerprint");
    temp.write("app.txt", "one\ntwo\n");
    temp.add_all_and_commit("base");
    temp.write("app.txt", "one  \nTWO\n");

    let render = DiffRenderOptions {
        whitespace: WhitespaceMode::IgnoreAll,
        context_lines: None,
    };
    let files = ENGINE
        .diff_with_options(
            &temp.repo,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            render,
        )
        .expect("ws-filtered diff");
    let app = find_by_path(&files, "app.txt");
    let fingerprint = fingerprint_of(&app.hunks[0]);
    let target = StageTarget::Hunk {
        path: "app.txt".to_string(),
        hunk: 0,
        fingerprint: Some(fingerprint),
    };

    // Without the ws mode the discard fingerprint rejects (workdir intact).
    assert!(
        ENGINE
            .discard(&temp, std::slice::from_ref(&target))
            .is_err(),
        "default-options recomputation must not match the ws render"
    );
    assert_eq!(
        std::fs::read_to_string(temp.repo.workdir().unwrap().join("app.txt")).unwrap(),
        "one  \nTWO\n",
        "workdir untouched after rejected discard"
    );

    ENGINE
        .discard_with_options(&temp, &[target], render)
        .expect("discard with matching ws mode");
    let workdir = std::fs::read_to_string(temp.repo.workdir().unwrap().join("app.txt")).unwrap();
    assert!(workdir.contains("two"), "deletion restored: {workdir}");
    assert!(!workdir.contains("TWO"), "addition discarded: {workdir}");
}

#[test]
fn stage_fingerprint_matches_rendered_context_lines() {
    // Task 1.8 integrity mirror of the ws-mode test above: expanded context
    // merges nearby hunks and shifts old_start, so a hunk fingerprinted
    // from a -U10 render must stage only when the request carries the same
    // context; a default-context recomputation rejects it.
    let temp = TempRepo::new("stage-context-fingerprint");
    let base: String = (1..=30).map(|i| format!("l{i:02}\n")).collect();
    temp.write("app.txt", &base);
    temp.add_all_and_commit("base");
    // Two changes 7 unchanged lines apart: separate hunks at the default
    // context (3/side), one merged hunk at context 10.
    temp.write(
        "app.txt",
        &base.replace("l10\n", "L10\n").replace("l18\n", "L18\n"),
    );

    let render = DiffRenderOptions {
        whitespace: WhitespaceMode::All,
        context_lines: Some(10),
    };
    let files = ENGINE
        .diff_with_options(
            &temp.repo,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            render,
        )
        .expect("expanded-context diff");
    let app = find_by_path(&files, "app.txt");
    assert_eq!(
        app.hunks.len(),
        1,
        "context 10 merges the two changes into one hunk, got {}",
        app.hunks.len()
    );
    let fingerprint = fingerprint_of(&app.hunks[0]);
    let target = || StageTarget::Hunk {
        path: "app.txt".to_string(),
        hunk: 0,
        fingerprint: Some(fingerprint.clone()),
    };

    // Legacy request (no context on it): the recomputed default diff has
    // two hunks with a different first hunk, so the fingerprint rejects.
    let err = ENGINE
        .stage(&temp, &stage_req(vec![target()], false))
        .expect_err("default-context recomputation must not match the -U10 render");
    assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    assert_eq!(index_blob(&temp, "app.txt"), base, "index untouched");

    // With the render's context on the request, the same fingerprint lands.
    let mut request = stage_req(vec![target()], false);
    request.context_lines = Some(10);
    ENGINE
        .stage(&temp, &request)
        .expect("stage with matching context");
    let staged = index_blob(&temp, "app.txt");
    assert!(
        staged.contains("L10\n") && staged.contains("L18\n"),
        "both merged changes staged: {staged}"
    );
}

#[test]
fn log_paginates_full_history_with_decorations() {
    let repo = open_fixture("basic");

    // Walk everything (HEAD + all refs): 3 main commits + feature/login tip.
    let mut shas = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = ENGINE
            .log(&repo, &LogFilter::default(), 2, cursor.as_deref())
            .expect("log page");
        if page.is_empty() {
            assert!(next.is_none(), "empty terminal page must end the walk");
            break;
        }
        assert!(page.len() <= 2);
        for commit in &page {
            shas.push(commit.sha.clone());
        }
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(shas.len(), 4, "all refs: {shas:?}");
    let unique: HashSet<&String> = shas.iter().collect();
    assert_eq!(unique.len(), 4, "no duplicates across pages");

    // Main-only walk: 3 commits, children before parents, parent chain intact.
    let filter = LogFilter {
        refs: vec!["main".into()],
        ..Default::default()
    };
    let (main_page1, next1) = ENGINE.log(&repo, &filter, 2, None).expect("main log p1");
    assert_eq!(main_page1.len(), 2);
    let (main_page2, next2) = ENGINE
        .log(&repo, &filter, 2, next1.as_deref())
        .expect("main log p2");
    assert_eq!(main_page2.len(), 1);
    assert!(next2.is_none());
    let main_chain = [main_page1, main_page2].concat();
    assert_eq!(main_chain.len(), 3);
    assert_eq!(main_chain[0].summary, "feat: util helper");
    assert_eq!(main_chain[1].summary, "feat: main entrypoint");
    assert_eq!(main_chain[2].summary, "init: readme");
    for window in main_chain.windows(2) {
        assert_eq!(
            window[0].parents.first().map(String::as_str),
            Some(window[1].sha.as_str()),
            "topological order broken: {} then {}",
            window[0].summary,
            window[1].summary
        );
    }

    // Decorations on the main tip: HEAD -> main, main, tag v1.0.0.
    let tip_refs = &main_chain[0].refs;
    assert!(tip_refs.contains(&"main".to_string()), "{tip_refs:?}");
    assert!(tip_refs.contains(&"v1.0.0".to_string()), "{tip_refs:?}");
    assert!(
        tip_refs.contains(&"HEAD -> main".to_string()),
        "{tip_refs:?}"
    );

    // feature/login tip carries its branch decoration.
    let (all, _) = ENGINE.log(&repo, &LogFilter::default(), 4, None).unwrap();
    let feature_tip = all
        .iter()
        .find(|c| c.summary == "feat(login): stub")
        .expect("feature commit in walk");
    assert!(
        feature_tip.refs.iter().any(|r| r == "feature/login"),
        "{}",
        feature_tip.summary
    );
}

#[test]
fn log_cached_pages_match_a_single_walk() {
    let repo = open_fixture("basic");
    // One engine instance = the streaming path: pages after the first should
    // reuse the cached topological order (and resume at the cached cursor).
    let engine = Libgit2Engine::new();
    let filter = LogFilter::default();
    let (all, _) = engine.log(&repo, &filter, 10, None).expect("full walk");

    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = engine
            .log(&repo, &filter, 2, cursor.as_deref())
            .expect("cached page");
        if page.is_empty() {
            assert!(next.is_none(), "empty terminal page must end the walk");
            break;
        }
        paged.extend(page);
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    let shas: Vec<&str> = paged.iter().map(|c| c.sha.as_str()).collect();
    let expected: Vec<&str> = all.iter().map(|c| c.sha.as_str()).collect();
    assert_eq!(shas, expected, "cache must not change page order");

    // Abbreviated cursors keep their historical prefix semantics.
    let short = &all[1].sha[..8];
    let (page, _) = engine
        .log(&repo, &filter, 10, Some(short))
        .expect("prefix cursor");
    assert_eq!(
        page.first().map(|c| c.sha.as_str()),
        Some(all[2].sha.as_str())
    );
}

#[test]
fn log_limit_is_a_single_commit_lookup() {
    let repo = open_fixture("basic");
    let (all, _) = ENGINE
        .log(&repo, &LogFilter::default(), 10, None)
        .expect("full walk");

    // A parent probe: `refs: [sha]` + `limit: 1` walks one commit and ends
    // the stream (no cursor), whatever page size the caller asks for.
    for commit in &all {
        let filter = LogFilter {
            refs: vec![commit.sha.clone()],
            limit: Some(1),
            ..Default::default()
        };
        let (page, next) = ENGINE
            .log(&repo, &filter, 500, None)
            .expect("capped lookup");
        assert_eq!(page.len(), 1, "exactly the probed commit");
        assert_eq!(page[0].sha, commit.sha);
        assert_eq!(page[0].summary, commit.summary);
        assert!(next.is_none(), "a capped stream emits no cursor");
        // A resumed page can only be a stale continuation: nothing is left.
        let (rest, next) = ENGINE
            .log(&repo, &filter, 500, Some(&commit.sha))
            .expect("stale resume");
        assert!(rest.is_empty() && next.is_none());
    }

    // Filters still apply inside a capped lookup: the cap counts MATCHES.
    let filter = LogFilter {
        author: Some("nobody".into()),
        limit: Some(1),
        ..Default::default()
    };
    let (page, next) = ENGINE
        .log(&repo, &filter, 500, None)
        .expect("filtered capped lookup");
    assert!(page.is_empty() && next.is_none());

    // `None` / `0` mean uncapped: pagination is untouched.
    for limit in [None, Some(0)] {
        let filter = LogFilter {
            limit,
            ..Default::default()
        };
        let (page, next) = ENGINE.log(&repo, &filter, 2, None).expect("uncapped page");
        assert_eq!(page.len(), 2);
        assert!(next.is_some(), "uncapped streams keep paging");
    }
}

#[test]
fn log_filters_text_author_path_date() {
    let repo = open_fixture("basic");

    let by_text = |text: &str| LogFilter {
        text: Some(text.into()),
        ..Default::default()
    };
    let (page, next) = ENGINE
        .log(&repo, &by_text("util"), 10, None)
        .expect("text filter");
    assert!(next.is_none());
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].summary, "feat: util helper");

    // Case-insensitive.
    let (page, _) = ENGINE.log(&repo, &by_text("UTIL"), 10, None).expect("ci");
    assert_eq!(page.len(), 1);

    // Author matches on name.
    let author = LogFilter {
        author: Some("Fixture Bot".into()),
        ..Default::default()
    };
    let (page, _) = ENGINE.log(&repo, &author, 10, None).expect("author match");
    assert_eq!(page.len(), 4);

    let author_none = LogFilter {
        author: Some("nobody".into()),
        ..Default::default()
    };
    let (page, _) = ENGINE
        .log(&repo, &author_none, 10, None)
        .expect("author miss");
    assert!(page.is_empty());

    // Path filter.
    let by_path = LogFilter {
        path: Some("README.md".into()),
        ..Default::default()
    };
    let (page, _) = ENGINE.log(&repo, &by_path, 10, None).expect("path filter");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].summary, "init: readme");

    // Date range on committer time.
    let after_all = LogFilter {
        after_unix: Some(0),
        before_unix: Some(i64::MAX),
        ..Default::default()
    };
    let (page, _) = ENGINE.log(&repo, &after_all, 10, None).expect("date all");
    assert_eq!(page.len(), 4);
    let after_none = LogFilter {
        after_unix: Some(i64::MAX),
        ..Default::default()
    };
    let (page, _) = ENGINE.log(&repo, &after_none, 10, None).expect("date none");
    assert!(page.is_empty());
}

#[test]
fn log_regex_filter_is_reported_unsupported() {
    let repo = open_fixture("basic");
    let filter = LogFilter {
        text: Some(".*".into()),
        regex: true,
        ..Default::default()
    };
    // `.*` matches everything (M9: regex filtering is implemented).
    let (commits, _) = ENGINE.log(&repo, &filter, 10, None).expect("regex log");
    assert!(!commits.is_empty());
}

#[test]
fn refs_list_branches_and_peeled_tag() {
    let repo = open_fixture("basic");
    let refs = ENGINE.refs(&repo).expect("refs");

    let get = |name: &str| {
        refs.iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("ref {name} missing from {refs:?}"))
            .1
            .clone()
    };
    let main_sha = get("main");
    let feature_sha = get("feature/login");
    let tag_sha = get("v1.0.0");

    assert_ne!(main_sha, feature_sha);
    assert_eq!(tag_sha, main_sha, "tag v1.0.0 sits on main's tip");

    // main ref matches HEAD.
    let status = ENGINE.status(&repo, None).unwrap();
    assert_eq!(status.head.as_deref(), Some(main_sha.as_str()));
}

#[test]
fn blame_reports_line_origins() {
    let repo = open_fixture("basic");
    let lines = ENGINE
        .blame(&repo, "src/main.py", &BlameQuery::default())
        .expect("blame workdir");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].line_no, 1);
    assert_eq!(lines[0].text, "def main():");
    assert_eq!(lines[1].line_no, 2);
    assert_eq!(lines[1].text, "    print(\"hello\")");

    // Both lines come from the "feat: main entrypoint" commit.
    let filter = LogFilter {
        refs: vec!["main".into()],
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&repo, &filter, 10, None).unwrap();
    let entrypoint = commits
        .iter()
        .find(|c| c.summary == "feat: main entrypoint")
        .unwrap();
    for line in &lines {
        assert_eq!(line.sha, entrypoint.sha);
        assert_eq!(line.final_sha, entrypoint.sha);
        assert_eq!(line.signature.name, "Fixture Bot");
        assert_eq!(line.final_signature.name, "Fixture Bot");
    }

    // Explicit commit-ish gives the same answer for a clean worktree file.
    let from_head = ENGINE
        .blame(
            &repo,
            "src/main.py",
            &BlameQuery {
                from: Some("HEAD".into()),
                ..Default::default()
            },
        )
        .expect("blame HEAD");
    assert_eq!(from_head.len(), lines.len());
    assert_eq!(from_head[0].sha, lines[0].sha);
}

// ---------------------------------------------------------------------------
// conflicted fixture
// ---------------------------------------------------------------------------

#[test]
fn conflicted_status_shows_merge_state() {
    let repo = open_fixture("conflicted");
    let status = ENGINE.status(&repo, None).expect("status");

    assert!(status.merging, "MERGE_HEAD present");
    assert!(!status.rebasing);
    assert!(!status.sequencer);
    assert_eq!(status.branch.as_deref(), Some("main"));

    let app = status
        .entries
        .iter()
        .find(|e| e.path == "app.txt")
        .expect("conflicted app.txt");
    assert_eq!(app.index, ChangeKind::Conflicted);

    // The conflict must also be visible as a diffable side pair.
    let files = ENGINE
        .diff(&repo, &DiffSide::Head, &DiffSide::Worktree, None, false)
        .expect("diff in conflicted repo");
    assert!(
        files.iter().any(|f| f.path == "app.txt"),
        "app.txt in workdir diff: {files:?}"
    );
}

// ---------------------------------------------------------------------------
// worktree fixture (open the MAIN repo path only)
// ---------------------------------------------------------------------------

#[test]
fn worktree_main_repo_opens_cleanly() {
    let repo = open_fixture("worktree/repo");
    let status = ENGINE.status(&repo, None).expect("status");
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(status.entries.is_empty(), "main worktree is clean");

    // All-ref walk sees the linked worktree's commit (feature branch).
    let (commits, _) = ENGINE
        .log(&repo, &LogFilter::default(), 10, None)
        .expect("log across worktrees");
    assert!(commits.len() >= 2);
    assert!(
        commits
            .iter()
            .any(|c| c.summary == "feature: from linked worktree"),
        "{commits:?}"
    );

    let refs = ENGINE.refs(&repo).unwrap();
    assert!(refs.iter().any(|(n, _)| n == "feature"));
}

// ---------------------------------------------------------------------------
// temp repos (self-written; safe to mutate)
// ---------------------------------------------------------------------------

struct TempRepo {
    _dir: PathBuf,
    repo: Repository,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("mygitui-engine-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let repo = Repository::init(&dir).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Engine Test")?;
                c.set_str("user.email", "engine@test.local")?;
                // Deterministic workdir bytes: the machine-wide core.autocrlf
                // would otherwise rewrite checked-out files to CRLF (Windows
                // runners), breaking byte-exact assertions on checkout.
                c.set_bool("core.autocrlf", false)
            })
            .expect("configure identity");
        TempRepo { _dir: dir, repo }
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.repo.workdir().unwrap().join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(file, content).expect("write file");
    }

    fn write_bytes(&self, path: &str, content: &[u8]) {
        let file = self.repo.workdir().unwrap().join(path);
        std::fs::write(file, content).expect("write file");
    }

    fn add_all_and_commit(&self, message: &str) -> git2::Oid {
        let mut index = self.repo.index().expect("index");
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .expect("add all");
        index.write().expect("write index");
        self.commit_tree(message)
    }

    fn commit_tree(&self, message: &str) -> git2::Oid {
        let mut index = self.repo.index().expect("index");
        let tree_oid = index.write_tree().expect("write tree");
        index.write().expect("write index");
        let tree = self.repo.find_tree(tree_oid).expect("tree");
        let sig = self.repo.signature().expect("signature");
        let mut parents = Vec::new();
        if let Ok(head) = self.repo.head() {
            parents.push(head.peel_to_commit().expect("head commit"));
        }
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        self.repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .expect("commit")
    }

    fn stage(&self, path: &str) {
        let mut index = self.repo.index().expect("index");
        index.add_path(Path::new(path)).expect("stage add");
        index.write().expect("stage write");
    }

    fn stage_removal(&self, path: &str) {
        let mut index = self.repo.index().expect("index");
        index.remove_path(Path::new(path)).expect("stage remove");
        index.write().expect("stage write");
    }

    fn head_sha(&self) -> String {
        self.repo
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .id()
            .to_string()
    }
}

impl std::ops::Deref for TempRepo {
    type Target = Repository;

    fn deref(&self) -> &Repository {
        &self.repo
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        // Repository must close before we could delete the dir; on Windows the
        // workdir watcher would otherwise hold locks. Deleting is best-effort.
        let dir = self._dir.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

#[test]
fn staged_and_worktree_kinds_map_correctly() {
    let temp = TempRepo::new("status-kinds");
    temp.write("kept.txt", "kept\n");
    temp.write("gone.txt", "gone\n");
    temp.write("mod.txt", "one\n");
    temp.add_all_and_commit("base");

    // Stage a modification + a new file, delete one file in the worktree only,
    // and modify another file after staging.
    temp.write("mod.txt", "one\nstaged\n");
    temp.stage("mod.txt");
    temp.write("mod.txt", "one\nstaged\nunstaged\n");

    temp.write("new.txt", "new\n");
    temp.stage("new.txt");

    std::fs::remove_file(temp.workdir().unwrap().join("gone.txt")).expect("rm gone");

    let status = ENGINE.status(&temp, None).expect("status");

    let entry = |path: &str| {
        status
            .entries
            .iter()
            .find(|e| e.path == path)
            .unwrap_or_else(|| panic!("{path} missing from {:?}", status.entries))
    };
    let mod_entry = entry("mod.txt");
    assert_eq!(mod_entry.index, ChangeKind::Modified);
    assert_eq!(mod_entry.worktree, ChangeKind::Modified);
    assert_eq!(entry("new.txt").index, ChangeKind::Added);
    assert_eq!(entry("new.txt").worktree, ChangeKind::Unmodified);
    assert_eq!(entry("gone.txt").index, ChangeKind::Unmodified);
    assert_eq!(entry("gone.txt").worktree, ChangeKind::Deleted);

    // The staged pair sees only staged changes; the worktree pair sees the rest.
    let staged = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    let staged_paths: Vec<&str> = staged.iter().map(|f| f.path.as_str()).collect();
    assert!(staged_paths.contains(&"mod.txt"), "{staged:?}");
    assert!(staged_paths.contains(&"new.txt"), "{staged:?}");
    assert!(!staged_paths.contains(&"gone.txt"), "{staged:?}");

    let unstaged = ENGINE
        .diff(&temp, &DiffSide::Index, &DiffSide::Worktree, None, false)
        .unwrap();
    let unstaged_paths: Vec<&str> = unstaged.iter().map(|f| f.path.as_str()).collect();
    assert!(unstaged_paths.contains(&"mod.txt"), "{unstaged:?}");
    assert!(unstaged_paths.contains(&"gone.txt"), "{unstaged:?}");
    assert!(!unstaged_paths.contains(&"new.txt"), "{unstaged:?}");
}

#[test]
fn rename_in_status_reports_old_path() {
    let temp = TempRepo::new("status-rename");
    temp.write("old.txt", "alpha\nbeta\ngamma\n");
    temp.add_all_and_commit("add old");

    // Same content under a new name in the index: rename detection material.
    temp.write("renamed.txt", "alpha\nbeta\ngamma\n");
    std::fs::remove_file(temp.workdir().unwrap().join("old.txt")).expect("rm old");
    temp.stage("renamed.txt");
    temp.stage_removal("old.txt");

    let status = ENGINE.status(&temp, None).expect("status");
    let entry = status
        .entries
        .iter()
        .find(|e| e.path == "renamed.txt")
        .unwrap_or_else(|| panic!("renamed entry missing: {:?}", status.entries));
    assert_eq!(entry.index, ChangeKind::Renamed);
    assert_eq!(entry.old_path.as_deref(), Some("old.txt"));

    // And in the diff side pair.
    let files = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    let file = find_by_path(&files, "renamed.txt");
    assert_eq!(file.old_path.as_deref(), Some("old.txt"));
}

#[test]
fn unstaged_rename_in_status_reports_old_path() {
    let temp = TempRepo::new("status-wt-rename");
    let content: String = (0..20)
        .map(|i| format!("unique line {i} payload\n"))
        .collect();
    temp.write("old.txt", &content);
    temp.add_all_and_commit("add old");

    // Plain `mv` in the workdir (no `git mv`, nothing staged): the
    // index→workdir rename detection must surface one Renamed row.
    std::fs::rename(
        temp.workdir().unwrap().join("old.txt"),
        temp.workdir().unwrap().join("renamed.txt"),
    )
    .expect("mv old");

    let status = ENGINE.status(&temp, None).expect("status");
    let entry = status
        .entries
        .iter()
        .find(|e| e.path == "renamed.txt")
        .unwrap_or_else(|| panic!("renamed entry missing: {:?}", status.entries));
    assert_eq!(entry.worktree, ChangeKind::Renamed);
    assert_eq!(entry.old_path.as_deref(), Some("old.txt"));
    assert_eq!(
        entry.index,
        ChangeKind::Unmodified,
        "nothing staged: {:?}",
        status.entries
    );
    assert!(
        status.entries.iter().all(|e| e.path != "old.txt"),
        "old path must not remain as a separate row: {:?}",
        status.entries
    );
}

#[test]
fn unstaged_rename_status_pathspec_needs_both_sides() {
    let temp = TempRepo::new("status-wt-rename-pathspec");
    let content: String = (0..20)
        .map(|i| format!("unique line {i} payload\n"))
        .collect();
    temp.write("old.txt", &content);
    temp.add_all_and_commit("add old");
    std::fs::rename(
        temp.workdir().unwrap().join("old.txt"),
        temp.workdir().unwrap().join("renamed.txt"),
    )
    .expect("mv old");

    // Watcher-style batch carrying both sides: rename detected (this is
    // the union the incremental cache rescans, repo/mod.rs `status`).
    let batch = ENGINE
        .status(
            &temp,
            Some(&["old.txt".to_string(), "renamed.txt".to_string()]),
        )
        .expect("status batch");
    let entry = batch
        .entries
        .iter()
        .find(|e| e.path == "renamed.txt")
        .unwrap_or_else(|| panic!("batch rename missing: {:?}", batch.entries));
    assert_eq!(entry.worktree, ChangeKind::Renamed);
    assert_eq!(entry.old_path.as_deref(), Some("old.txt"));

    // Single-side pathspec: libgit2 cannot pair what it cannot see, so
    // the new side reads as plain Untracked (and old is out of scope).
    // Callers that know only one side get the split view until a full
    // rescan; the watcher batch normally carries both sides.
    let single = ENGINE
        .status(&temp, Some(&["renamed.txt".to_string()]))
        .expect("status single");
    let entry = single
        .entries
        .iter()
        .find(|e| e.path == "renamed.txt")
        .unwrap_or_else(|| panic!("single-side entry missing: {:?}", single.entries));
    assert_eq!(
        entry.worktree,
        ChangeKind::Untracked,
        "{:?}",
        single.entries
    );
    assert_eq!(entry.old_path.as_deref(), None, "{:?}", single.entries);
}

#[test]
fn staged_copy_detected_in_diff_with_old_path() {
    let temp = TempRepo::new("diff-copy");
    let content: String = (0..20)
        .map(|i| format!("unique line {i} payload\n"))
        .collect();
    temp.write("src.txt", &content);
    temp.add_all_and_commit("add src");

    // Duplicate of the committed content staged alongside a one-line
    // modification of the source. This is the scenario plain copy
    // detection (`copies(true)` / `git diff -C`) covers: the source's
    // old side is in the diff, so it can pair as a copy source. A copy
    // of a wholly unmodified file needs git's `--find-copies-harder`
    // (libgit2 `copies_from_unmodified` + `include_unmodified`), which
    // is deliberately not enabled here — it forces similarity scans
    // against every unchanged file in the repo.
    temp.write("copy.txt", &content);
    temp.stage("copy.txt");
    temp.write(
        "src.txt",
        &content.replace("unique line 0 payload", "unique line ZERO payload"),
    );
    temp.stage("src.txt");

    let files = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    let file = find_by_path(&files, "copy.txt");
    assert_eq!(
        file.old_path.as_deref(),
        Some("src.txt"),
        "copied delta must surface its source via old_path: {files:?}"
    );
}

#[test]
fn remote_numstat_parses_copy_row() {
    // `git diff --numstat -z --find-copies` emits the same empty-path
    // triple as a rename (`add<TAB>del<TAB>\0old\0new\0`) — no status
    // letter in -z numstat — so the generic triple parser covers C rows.
    let raw = "0\t0\t\u{0}src.txt\u{0}copy.txt\u{0}2\t1\tmod.txt\u{0}";
    let rows = crate::remote::parsers::parse_numstat(raw);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].path, "copy.txt");
    assert_eq!(rows[0].old_path.as_deref(), Some("src.txt"));
    assert_eq!(rows[0].additions, 0);
    assert_eq!(rows[0].deletions, 0);
    assert_eq!(rows[1].path, "mod.txt");
    assert_eq!(rows[1].old_path, None);
}

#[test]
fn word_highlights_mark_changed_words() {
    let temp = TempRepo::new("word-highlights");
    temp.write("story.txt", "hello world\n");
    temp.add_all_and_commit("original");

    let first = temp.head_sha();
    temp.write("story.txt", "hello brave\n");
    temp.add_all_and_commit("braver");

    let files = ENGINE
        .diff(
            &temp,
            &DiffSide::Commit(first),
            &DiffSide::Commit(temp.head_sha()),
            None,
            false,
        )
        .unwrap();
    let story = find_by_path(&files, "story.txt");
    assert_eq!(story.additions, 1);
    assert_eq!(story.deletions, 1);
    let hunk = &story.hunks[0];
    let minus = hunk.lines.iter().find(|l| l.origin == '-').unwrap();
    let plus = hunk.lines.iter().find(|l| l.origin == '+').unwrap();
    assert_eq!(minus.text, "hello world");
    assert_eq!(plus.text, "hello brave");

    // Only the changed word ("world" -> "brave") is highlighted; the shared
    // prefix "hello " stays unhighlighted on both sides.
    assert_eq!(minus.highlights, vec![(6, 11)], "{:?}", minus.highlights);
    assert_eq!(plus.highlights, vec![(6, 11)], "{:?}", plus.highlights);
    let (s, e) = plus.highlights[0];
    assert_eq!(&plus.text[s as usize..e as usize], "brave");
}

#[test]
fn binary_and_image_files_are_flagged() {
    let temp = TempRepo::new("binary-image");
    temp.write("plain.txt", "text\n");
    temp.add_all_and_commit("text base");

    temp.write_bytes("img.png", b"\x89PNG\r\n\x1a\n\x00\x00binary\x00bytes");
    temp.write("icon.svg", "<svg></svg>\n");
    temp.add_all_and_commit("add images");

    let files = ENGINE
        .diff(
            &temp,
            &DiffSide::Commit("HEAD~1".into()),
            &DiffSide::Commit("HEAD".into()),
            None,
            false,
        )
        .unwrap();
    // plain.txt is unchanged between the two commits: exactly the two images.
    assert_eq!(files.len(), 2, "{files:?}");

    let png = find_by_path(&files, "img.png");
    assert!(png.binary, "png with NUL bytes must be binary");
    assert!(png.is_image);
    assert!(png.hunks.is_empty());

    let svg = find_by_path(&files, "icon.svg");
    assert!(!svg.binary);
    assert!(svg.is_image);
    assert_eq!(svg.additions, 1);
}

#[test]
fn blame_keeps_blank_lines_and_unterminated_tail_across_hunks() {
    let temp = TempRepo::new("blame-lines");
    temp.write("doc.md", "first\r\n\r\nlast");
    temp.add_all_and_commit("original");
    let original = temp.head_sha();
    temp.write("doc.md", "first\r\n\r\ninserted\r\nlast");
    temp.add_all_and_commit("insert");
    let inserted = temp.head_sha();
    let lines = ENGINE
        .blame(&temp, "doc.md", &BlameQuery::default())
        .unwrap();
    assert_eq!(
        lines
            .iter()
            .map(|l| (l.line_no, l.text.as_str(), &l.sha))
            .collect::<Vec<_>>(),
        vec![
            (1, "first", &original),
            (2, "", &original),
            (3, "inserted", &inserted),
            (4, "last", &original),
        ]
    );
}

#[test]
fn blame_defaults_to_head_state() {
    let temp = TempRepo::new("blame-evolve");
    temp.write("doc.md", "first\n");
    temp.add_all_and_commit("c1");
    let c1 = temp.head_sha();

    temp.write("doc.md", "first\nsecond\n");
    temp.add_all_and_commit("c2");
    let c2 = temp.head_sha();

    let from_commit = ENGINE
        .blame(
            &temp,
            "doc.md",
            &BlameQuery {
                from: Some(c2.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(from_commit.len(), 2);
    assert_eq!(from_commit[0].sha, c1);
    assert_eq!(from_commit[0].text, "first");
    assert_eq!(from_commit[1].sha, c2);
    assert_eq!(from_commit[1].text, "second");
    assert_eq!(from_commit[1].final_sha, c2);

    // Default (`from` = None) targets HEAD: an uncommitted workdir line does
    // not leak into the blame, and the reported text is HEAD's content.
    temp.write("doc.md", "first\nsecond\nthird (uncommitted)\n");
    let from_head = ENGINE
        .blame(&temp, "doc.md", &BlameQuery::default())
        .unwrap();
    assert_eq!(from_head.len(), 2);
    assert_eq!(from_head[1].text, "second");
    assert_eq!(from_head[1].sha, c2);
}

// ---------------------------------------------------------------------------
// blame query options (Phase 5 batch A): oldest bound / -w / first-parent /
// ignore-revs
// ---------------------------------------------------------------------------

#[test]
fn blame_oldest_bound_stops_at_boundary() {
    let temp = TempRepo::new("blame-oldest");
    temp.write("f.txt", "one\n");
    temp.add_all_and_commit("c1");
    let c1 = temp.head_sha();
    temp.write("f.txt", "one\ntwo\n");
    temp.add_all_and_commit("c2");
    let c2 = temp.head_sha();
    temp.write("f.txt", "one\ntwo\nthree\n");
    temp.add_all_and_commit("c3");
    let c3 = temp.head_sha();

    // Unbounded: each line keeps its introducing commit.
    let all = ENGINE
        .blame(&temp, "f.txt", &BlameQuery::default())
        .unwrap();
    assert_eq!(
        [
            all[0].sha.as_str(),
            all[1].sha.as_str(),
            all[2].sha.as_str()
        ],
        [c1.as_str(), c2.as_str(), c3.as_str()]
    );

    // Bound at c2 (`git blame c2..HEAD`): lines already present at the bound
    // collapse onto it as the boundary; later lines keep their commits.
    let bounded = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                oldest: Some(c2.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(bounded[0].sha, c2, "pre-bound line attributes to the bound");
    assert_eq!(bounded[1].sha, c2);
    assert_eq!(bounded[2].sha, c3);

    // Bound at c1 (the root): every line keeps its introducing commit.
    let bounded = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                oldest: Some(c1.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        [
            bounded[0].sha.as_str(),
            bounded[1].sha.as_str(),
            bounded[2].sha.as_str()
        ],
        [c1.as_str(), c2.as_str(), c3.as_str()]
    );
}

#[test]
fn blame_ignore_whitespace_attributes_through_ws_only_commits() {
    let temp = TempRepo::new("blame-ws");
    temp.write("f.txt", "one\n");
    temp.add_all_and_commit("c1");
    let c1 = temp.head_sha();

    // Whitespace-only rewrite (trailing spaces).
    temp.write("f.txt", "one   \n");
    temp.add_all_and_commit("ws only");
    let ws = temp.head_sha();

    temp.write("f.txt", "one   \ntwo\n");
    temp.add_all_and_commit("c3");
    let c3 = temp.head_sha();

    // Default: the ws-only commit owns line 1 (it last changed it).
    let plain = ENGINE
        .blame(&temp, "f.txt", &BlameQuery::default())
        .unwrap();
    assert_eq!(plain[0].sha, ws);
    assert_eq!(plain[1].sha, c3);

    // -w: attribution passes through the whitespace-only commit.
    let ignore_ws = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                ignore_whitespace: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ignore_ws[0].sha, c1, "line 1 traces back to its content");
    assert_eq!(ignore_ws[1].sha, c3);
}

#[test]
fn blame_first_parent_follows_mainline_through_merges() {
    let temp = TempRepo::new("blame-first-parent");
    temp.write("f.txt", "base\n");
    temp.add_all_and_commit("base");
    let base_oid = temp.head().unwrap().peel_to_commit().unwrap().id();

    // Mainline moves on; a side branch (from base) REWRITES line 1 and adds
    // its own line.
    temp.write("f.txt", "base\nmain line\n");
    temp.add_all_and_commit("main work");
    let main_sha = temp.head_sha();
    {
        let base_commit = temp.find_commit(base_oid).unwrap();
        temp.branch("side", &base_commit, false).unwrap();
    }
    temp.set_head("refs/heads/side").unwrap();
    temp.write("f.txt", "BASE\nside line\n");
    temp.add_all_and_commit("side work");
    let side_sha = temp.head_sha();

    // Back to the mainline, then merge the side branch in: tree = both
    // changes, two parents (main tip first = the checked-out tip).
    temp.set_head("refs/heads/master").unwrap();
    {
        let side_commit = temp
            .find_commit(git2::Oid::from_str(&side_sha).unwrap())
            .unwrap();
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.force();
        temp.checkout_tree(side_commit.as_object(), Some(&mut checkout))
            .unwrap();
    }
    temp.write("f.txt", "BASE\nmain line\n");
    temp.stage("f.txt");
    let merge_sha = {
        let mut index = temp.index().unwrap();
        let tree_oid = index.write_tree().unwrap();
        let tree = temp.find_tree(tree_oid).unwrap();
        let sig = temp.signature().unwrap();
        let parents = [
            temp.find_commit(git2::Oid::from_str(&main_sha).unwrap())
                .unwrap(),
            temp.find_commit(git2::Oid::from_str(&side_sha).unwrap())
                .unwrap(),
        ];
        let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
        temp.commit(Some("HEAD"), &sig, &sig, "merge side", &tree, &parent_refs)
            .unwrap()
            .to_string()
    };

    // Default: the side commit that rewrote line 1 owns it.
    let plain = ENGINE
        .blame(&temp, "f.txt", &BlameQuery::default())
        .unwrap();
    assert_eq!(plain[0].sha, side_sha, "line 1 traces to the side commit");
    assert_eq!(plain[1].sha, main_sha, "mainline work keeps its commit");

    // --first-parent: changes arriving through merges attribute to the
    // merge commit on the first-parent chain (libgit2 walks only the
    // first-parent history, where the line first appeared in the merge).
    let fp = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                first_parent: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(fp[0].sha, merge_sha, "side change attributes to the merge");
    assert_eq!(fp[1].sha, main_sha);
}

#[test]
fn blame_ignore_revs_reattributes_listed_commits() {
    let temp = TempRepo::new("blame-ignore-revs");
    temp.write("f.txt", "one\n");
    temp.add_all_and_commit("c1");
    let c1 = temp.head_sha();

    // A formatting-only commit the team decided to ignore.
    temp.write("f.txt", "one  \n");
    temp.add_all_and_commit("reformat");
    let c2 = temp.head_sha();
    temp.write("f.txt", "one  \ntwo\n");
    temp.add_all_and_commit("real work");
    let c3 = temp.head_sha();

    // .git-blame-ignore-revs at the workdir root: comment line + full sha.
    temp.write(
        ".git-blame-ignore-revs",
        &format!("# formatting pass\n{c2}\n"),
    );

    // Without the flag the reformat owns line 1.
    let plain = ENGINE
        .blame(&temp, "f.txt", &BlameQuery::default())
        .unwrap();
    assert_eq!(plain[0].sha, c2);
    assert_eq!(plain[1].sha, c3);

    // With it, line 1 re-attributes to the commit that introduced the
    // content (c1); line 2 is untouched.
    let filtered = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                ignore_revs: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(filtered[0].sha, c1, "reformat commit skipped");
    assert_eq!(filtered[0].text, "one  ");
    assert_eq!(filtered[1].sha, c3);

    // An ignore file without matching shas changes nothing.
    temp.write(".git-blame-ignore-revs", &format!("{c3}\n"));
    let other = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                ignore_revs: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        [other[0].sha.as_str(), other[1].sha.as_str()],
        [c2.as_str(), c3.as_str()]
    );
}

#[test]
fn log_follows_renames_for_single_path() {
    let temp = TempRepo::new("log-follow");
    temp.write("a.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n");
    temp.add_all_and_commit("add a");

    // Rename (identical content) with the follow filter on.
    temp.write("b.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n");
    std::fs::remove_file(temp.workdir().unwrap().join("a.txt")).expect("rm a");
    temp.stage("b.txt");
    temp.stage_removal("a.txt");
    temp.commit_tree("rename a to b");

    temp.write(
        "b.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
    );
    temp.stage("b.txt");
    temp.commit_tree("edit b");

    let follow = LogFilter {
        path: Some("b.txt".into()),
        follow: true,
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&temp, &follow, 10, None).expect("follow log");
    let summaries: Vec<&str> = commits.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, vec!["edit b", "rename a to b", "add a"]);
}

// ---------------------------------------------------------------------------
// M2 mutations: staging / commit engine (lane C1)
// ---------------------------------------------------------------------------

fn stage_req(targets: Vec<StageTarget>, unstage: bool) -> StageRequest {
    StageRequest {
        targets,
        unstage,
        also_unstage: None,
        whitespace: None,
        context_lines: None,
    }
}

fn file_target(path: &str) -> StageTarget {
    StageTarget::File(path.to_string())
}

fn line_ranges(ranges: &[(u32, u32)]) -> Vec<LineRange> {
    ranges
        .iter()
        .map(|(start, end)| LineRange {
            start: *start,
            end: *end,
        })
        .collect()
}

fn commit_opts(message: &str) -> CommitOptions {
    CommitOptions {
        message: message.to_string(),
        amend: false,
        no_verify: false,
        allow_empty: false,
        author: None,
        signoff: false,
        paths: None,
        no_sign: None,
    }
}

/// Content of a path as currently staged in the index.
fn index_blob(repo: &Repository, path: &str) -> String {
    let index = repo.index().expect("index");
    let entry = index
        .get_path(Path::new(path), 0)
        .unwrap_or_else(|| panic!("`{path}` missing from index"));
    let blob = repo.find_blob(entry.id).expect("index blob");
    String::from_utf8_lossy(blob.content()).into_owned()
}

fn workdir_file(repo: &Repository, path: &str) -> String {
    std::fs::read_to_string(repo.workdir().unwrap().join(path)).expect("read workdir file")
}

/// A 24-line base file plus three independent workdir changes:
/// modify line 2, insert two lines after line 12, delete line 23 — far
/// enough apart to land in three separate diff hunks.
fn three_change_file(temp: &TempRepo) -> (&'static str, String, String) {
    let path = "multi.txt";
    let base: String = (1..=24).map(|n| format!("L{n:02}\n")).collect();
    temp.write(path, &base);
    temp.add_all_and_commit("base multi");
    let changed: String = {
        let mut lines: Vec<String> = base.lines().map(str::to_owned).collect();
        lines[1] = "L02-mod".to_string();
        lines.splice(12..12, ["INS-A".to_string(), "INS-B".to_string()]);
        lines.retain(|l| *l != "L23");
        let mut out = lines.join("\n");
        out.push('\n');
        out
    };
    temp.write(path, &changed);
    (path, base, changed)
}

#[test]
fn stage_and_unstage_modified_file() {
    let temp = TempRepo::new("stage-mod");
    temp.write("a.txt", "v1\n");
    temp.add_all_and_commit("base");

    temp.write("a.txt", "v1\nv2\n");
    ENGINE
        .stage(&temp, &stage_req(vec![file_target("a.txt")], false))
        .expect("stage modified");
    assert_eq!(index_blob(&temp, "a.txt"), "v1\nv2\n", "staged content");
    let staged = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].path, "a.txt");

    ENGINE
        .stage(&temp, &stage_req(vec![file_target("a.txt")], true))
        .expect("unstage modified");
    assert_eq!(index_blob(&temp, "a.txt"), "v1\n", "index back to HEAD");
    // Workdir keeps the change through both directions.
    assert_eq!(workdir_file(&temp, "a.txt"), "v1\nv2\n");
}

#[test]
fn stage_mixed_request_applies_both_directions_in_one_call() {
    let temp = TempRepo::new("stage-mixed");
    temp.write("a.txt", "a1\n");
    temp.write("b.txt", "b1\n");
    temp.add_all_and_commit("base");

    // a.txt: workdir change to stage. b.txt: staged change to unstage.
    temp.write("a.txt", "a2\n");
    temp.write("b.txt", "b2\n");
    temp.stage("b.txt");

    ENGINE
        .stage(
            &temp,
            &StageRequest {
                targets: vec![file_target("a.txt")],
                unstage: false,
                also_unstage: Some(vec![file_target("b.txt")]),
                whitespace: None,
                context_lines: None,
            },
        )
        .expect("mixed stage+unstage in one request");

    assert_eq!(
        index_blob(&temp, "a.txt"),
        "a2\n",
        "primary direction staged"
    );
    assert_eq!(
        index_blob(&temp, "b.txt"),
        "b1\n",
        "also_unstage direction unstaged"
    );
    assert_eq!(
        workdir_file(&temp, "b.txt"),
        "b2\n",
        "unstage leaves workdir untouched"
    );

    // Backwards compat: a pre-0.14 payload without `also_unstage`
    // deserializes as an empty opposite-direction list.
    let legacy: StageRequest =
        serde_json::from_str(r#"{"targets":[{"file":"a.txt"}],"unstage":false}"#)
            .expect("legacy payload without also_unstage");
    assert!(legacy.also_unstage.is_none());
}

#[test]
fn stage_mixed_failure_reports_landed_count_and_keeps_earlier_targets() {
    let temp = TempRepo::new("stage-mixed-partial");
    temp.write("a.txt", "a1\n");
    temp.write("b.txt", "b1\n");
    temp.add_all_and_commit("base");
    let (path, base, _changed) = three_change_file(&temp);

    temp.write("a.txt", "a2\n");
    temp.write("b.txt", "b2\n");
    temp.stage("b.txt"); // staged; the also_unstage phase must not be reached

    let err = ENGINE
        .stage(
            &temp,
            &StageRequest {
                targets: vec![
                    file_target("a.txt"),
                    StageTarget::Hunk {
                        path: path.to_string(),
                        hunk: 0,
                        fingerprint: Some("0000000000000000".to_string()),
                    },
                ],
                unstage: false,
                also_unstage: Some(vec![file_target("b.txt")]),
                whitespace: None,
                context_lines: None,
            },
        )
        .expect_err("bogus fingerprint must stop the request");

    match &err {
        EngineError::Invalid(msg) => {
            assert!(msg.contains("applied 1 of 3 targets"), "{msg}");
            assert!(msg.contains(&format!("failed at {path}")), "{msg}");
            assert!(msg.contains("fingerprint mismatch"), "{msg}");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    // The earlier target landed and stays landed…
    assert_eq!(index_blob(&temp, "a.txt"), "a2\n");
    // …execution stopped at the failure: b.txt was never unstaged.
    assert_eq!(index_blob(&temp, "b.txt"), "b2\n");
    // The failed hunk left the index untouched.
    assert_eq!(index_blob(&temp, path), base);
}

#[test]
fn stage_and_unstage_untracked_and_deleted_files() {
    let temp = TempRepo::new("stage-untracked-deleted");
    temp.write("kept.txt", "kept\n");
    temp.write("gone.txt", "gone\n");
    temp.add_all_and_commit("base");

    temp.write("new.txt", "brand new\n");
    ENGINE
        .stage(&temp, &stage_req(vec![file_target("new.txt")], false))
        .expect("stage untracked");
    assert_eq!(index_blob(&temp, "new.txt"), "brand new\n");
    ENGINE
        .stage(&temp, &stage_req(vec![file_target("new.txt")], true))
        .expect("unstage untracked");
    assert!(
        temp.index()
            .unwrap()
            .get_path(Path::new("new.txt"), 0)
            .is_none(),
        "untracked entry removed from index"
    );
    assert_eq!(workdir_file(&temp, "new.txt"), "brand new\n");

    std::fs::remove_file(temp.workdir().unwrap().join("gone.txt")).expect("rm gone");
    ENGINE
        .stage(&temp, &stage_req(vec![file_target("gone.txt")], false))
        .expect("stage deletion");
    assert!(
        temp.index()
            .unwrap()
            .get_path(Path::new("gone.txt"), 0)
            .is_none(),
        "deletion staged"
    );
    ENGINE
        .stage(&temp, &stage_req(vec![file_target("gone.txt")], true))
        .expect("unstage deletion");
    assert_eq!(
        index_blob(&temp, "gone.txt"),
        "gone\n",
        "deletion unstaged back to HEAD"
    );
    assert!(!temp.workdir().unwrap().join("gone.txt").exists());
}

#[test]
fn diff_before_first_commit_uses_an_empty_base() {
    let temp = TempRepo::new("diff-unborn");
    temp.write("first.txt", "one\n");
    temp.stage("first.txt");
    temp.write("second.txt", "two\n");

    let staged = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    assert_eq!(staged.len(), 1);
    assert_eq!(find_by_path(&staged, "first.txt").additions, 1);
    let worktree = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Worktree, None, false)
        .unwrap();
    assert_eq!(find_by_path(&worktree, "first.txt").additions, 1);
    assert_eq!(find_by_path(&worktree, "second.txt").additions, 1);
}

#[test]
fn unstage_file_on_unborn_head_removes_entry() {
    let temp = TempRepo::new("stage-unborn");
    temp.write("first.txt", "one\n");
    temp.write("second.txt", "two\n");
    temp.stage("first.txt");
    temp.stage("second.txt");

    ENGINE
        .stage(&temp, &stage_req(vec![file_target("first.txt")], true))
        .expect("unstage on unborn HEAD");
    let index = temp.index().unwrap();
    assert!(index.get_path(Path::new("first.txt"), 0).is_none());
    assert!(index.get_path(Path::new("second.txt"), 0).is_some());
}

#[test]
fn stage_all_roundtrip_stages_and_unstages_everything() {
    let temp = TempRepo::new("stage-all");
    temp.write("a.txt", "one\n");
    temp.write("b.txt", "two\n");
    temp.add_all_and_commit("base");

    temp.write("a.txt", "one\nedited\n");
    temp.write("c.txt", "untracked\n");
    std::fs::remove_file(temp.workdir().unwrap().join("b.txt")).expect("rm b");

    ENGINE.stage_all(&temp, false).expect("stage all");
    let staged = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    let paths: Vec<&str> = staged.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"a.txt"), "{staged:?}");
    assert!(paths.contains(&"b.txt"), "deletion staged: {staged:?}");
    assert!(paths.contains(&"c.txt"), "untracked staged: {staged:?}");
    assert_eq!(paths.len(), 3, "{staged:?}");
    assert!(!temp.workdir().unwrap().join("b.txt").exists());

    ENGINE.stage_all(&temp, true).expect("unstage all");
    let staged = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Index, None, false)
        .unwrap();
    assert!(
        staged.is_empty(),
        "index matches HEAD after unstage-all: {staged:?}"
    );
    // Workdir untouched by unstage-all.
    assert_eq!(workdir_file(&temp, "a.txt"), "one\nedited\n");
    assert_eq!(workdir_file(&temp, "c.txt"), "untracked\n");
}

#[test]
fn stage_all_unstage_on_unborn_head_clears_index() {
    let temp = TempRepo::new("stage-all-unborn");
    temp.write("x.txt", "x\n");
    temp.write("y.txt", "y\n");
    temp.stage("x.txt");
    temp.stage("y.txt");

    ENGINE.stage_all(&temp, true).expect("unstage all unborn");
    assert!(
        temp.index().unwrap().is_empty(),
        "index cleared on unborn HEAD"
    );
}

#[test]
fn line_staging_stages_only_middle_change() {
    let temp = TempRepo::new("stage-lines-middle");
    let (path, base, changed) = three_change_file(&temp);

    let files = ENGINE
        .diff(&temp, &DiffSide::Index, &DiffSide::Worktree, None, false)
        .unwrap();
    let file = find_by_path(&files, path);
    assert_eq!(file.hunks.len(), 3, "three independent hunks");

    // Stage only the inserted lines (new-side numbers 13..14) of hunk 1.
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Lines {
                    path: path.to_string(),
                    hunk: 1,
                    ranges: line_ranges(&[(13, 14)]),
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect("stage middle lines");

    let expected_middle: String = {
        let mut lines: Vec<String> = base.lines().map(str::to_owned).collect();
        lines.splice(12..12, ["INS-A".to_string(), "INS-B".to_string()]);
        format!("{}\n", lines.join("\n"))
    };
    assert_eq!(
        index_blob(&temp, path),
        expected_middle,
        "index = base + insertion only"
    );
    assert_eq!(workdir_file(&temp, path), changed, "worktree untouched");

    // Now stage the line-2 modification by number: the paired deletion must
    // come along (replacement staged as a unit).
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Lines {
                    path: path.to_string(),
                    hunk: 0,
                    ranges: line_ranges(&[(2, 2)]),
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect("stage replacement line");
    let expected_two: String = {
        let mut lines: Vec<String> = expected_middle.lines().map(str::to_owned).collect();
        lines[1] = "L02-mod".to_string();
        format!("{}\n", lines.join("\n"))
    };
    assert_eq!(index_blob(&temp, path), expected_two, "mod + insertion");
    assert!(index_blob(&temp, path).contains("L23"), "deletion unstaged");
}

#[test]
fn line_unstaging_reverts_only_selected_change() {
    let temp = TempRepo::new("unstage-lines-middle");
    let (path, _base, _changed) = three_change_file(&temp);
    ENGINE.stage_all(&temp, false).expect("stage everything");

    // Unstage the inserted lines (new side = index side, numbers 13..14).
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Lines {
                    path: path.to_string(),
                    hunk: 1,
                    ranges: line_ranges(&[(13, 14)]),
                    fingerprint: None,
                }],
                true,
            ),
        )
        .expect("unstage middle lines");

    let index = index_blob(&temp, path);
    assert!(!index.contains("INS-A"), "{index}");
    assert!(!index.contains("INS-B"), "{index}");
    assert!(index.contains("L02-mod"), "modification stays staged");
    assert!(!index.contains("L23"), "deletion stays staged");
}

#[test]
fn hunk_staging_and_unstaging_single_hunks() {
    let temp = TempRepo::new("stage-hunk");
    temp.write(
        "two.txt",
        "a1\na2\na3\na4\na5\na6\na7\na8\na9\na10\nb1\nb2\nb3\nb4\nb5\nb6\nb7\nb8\nb9\nb10\n",
    );
    temp.add_all_and_commit("base hunks");
    temp.write(
        "two.txt",
        "a1\nA2\na3\na4\na5\na6\na7\na8\na9\na10\nb1\nb2\nb3\nb4\nb5\nb6\nb7\nB8\nb9\nb10\n",
    );

    let files = ENGINE
        .diff(&temp, &DiffSide::Index, &DiffSide::Worktree, None, false)
        .unwrap();
    let file = find_by_path(&files, "two.txt");
    assert_eq!(file.hunks.len(), 2, "two separate hunks");

    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: "two.txt".to_string(),
                    hunk: 0,
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect("stage hunk 0");
    let index = index_blob(&temp, "two.txt");
    assert!(index.contains("A2"), "{index}");
    assert!(!index.contains("B8"), "{index}");

    // Stage the rest, then unstage hunk 0 only.
    ENGINE.stage_all(&temp, false).expect("stage the rest");
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: "two.txt".to_string(),
                    hunk: 0,
                    fingerprint: None,
                }],
                true,
            ),
        )
        .expect("unstage hunk 0");
    let index = index_blob(&temp, "two.txt");
    assert!(!index.contains("A2"), "{index}");
    assert!(index.contains("B8"), "{index}");
}

/// Render-time fingerprint of a hunk exactly as the FE computes it from
/// the `FileDiff` it was handed (see `hunkFingerprint.ts`).
fn fingerprint_of(hunk: &super::types::DiffHunk) -> String {
    let lines: Vec<(char, &str)> = hunk
        .lines
        .iter()
        .map(|line| (line.origin, line.text.as_str()))
        .collect();
    crate::diffcore::hunk_fingerprint(hunk.old_start, hunk.new_start, &lines)
}

fn rendered_fingerprint(temp: &TempRepo, path: &str, hunk_idx: u32) -> String {
    let files = ENGINE
        .diff(
            &temp.repo,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            false,
        )
        .unwrap();
    let file = find_by_path(&files, path);
    fingerprint_of(&file.hunks[hunk_idx as usize])
}

#[test]
fn stage_hunk_fingerprint_match_applies() {
    let temp = TempRepo::new("stage-hunk-fp-match");
    let (path, _base, _changed) = three_change_file(&temp);
    let fingerprint = rendered_fingerprint(&temp, path, 0);

    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: path.to_string(),
                    hunk: 0,
                    fingerprint: Some(fingerprint),
                }],
                false,
            ),
        )
        .expect("stage hunk 0 with matching fingerprint");
    let index = index_blob(&temp, path);
    assert!(index.contains("L02-mod"), "{index}");
    assert!(!index.contains("INS-A"), "other hunks unstaged: {index}");
}

#[test]
fn stage_hunk_fingerprint_mismatch_errors_and_leaves_index_untouched() {
    let temp = TempRepo::new("stage-hunk-fp-mismatch");
    let (path, base, changed) = three_change_file(&temp);
    let stale = rendered_fingerprint(&temp, path, 0);

    // The file mutates after the diff was rendered (editor save, watcher
    // race, …): the positional index now names different content.
    let mutated = changed.replace("L02-mod", "L02-other");
    temp.write(path, &mutated);

    let err = ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: path.to_string(),
                    hunk: 0,
                    fingerprint: Some(stale.clone()),
                }],
                false,
            ),
        )
        .expect_err("stale fingerprint must reject");
    match err {
        EngineError::Invalid(msg) => {
            assert!(msg.contains("fingerprint mismatch"), "{msg}")
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    assert_eq!(index_blob(&temp, path), base, "index untouched");

    // The Lines variant carries the same guard.
    let err = ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Lines {
                    path: path.to_string(),
                    hunk: 0,
                    ranges: line_ranges(&[(2, 2)]),
                    fingerprint: Some(stale),
                }],
                false,
            ),
        )
        .expect_err("stale lines fingerprint must reject");
    assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    assert_eq!(index_blob(&temp, path), base, "index still untouched");
}

#[test]
fn stage_hunk_fingerprint_out_of_range_errors_only_when_supplied() {
    let temp = TempRepo::new("stage-hunk-fp-range");
    let (path, base, _changed) = three_change_file(&temp);

    let err = ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: path.to_string(),
                    hunk: 99,
                    fingerprint: Some("0123456789abcdef".to_string()),
                }],
                false,
            ),
        )
        .expect_err("fingerprinted out-of-range hunk must reject");
    match err {
        EngineError::Invalid(msg) => assert!(msg.contains("not found"), "{msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
    assert_eq!(index_blob(&temp, path), base, "index untouched");

    // Legacy callers (no fingerprint) keep the historical silent no-op.
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: path.to_string(),
                    hunk: 99,
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect("unfingerprinted out-of-range hunk stays a no-op");
    assert_eq!(index_blob(&temp, path), base, "index untouched");
}

#[test]
fn discard_hunk_fingerprint_mismatch_errors_and_leaves_workdir_untouched() {
    let temp = TempRepo::new("discard-hunk-fp");
    let (path, _base, changed) = three_change_file(&temp);
    let stale = rendered_fingerprint(&temp, path, 0);

    let mutated = changed.replace("L02-mod", "L02-other");
    temp.write(path, &mutated);

    let err = ENGINE
        .discard(
            &temp,
            &[StageTarget::Hunk {
                path: path.to_string(),
                hunk: 0,
                fingerprint: Some(stale),
            }],
        )
        .expect_err("stale discard fingerprint must reject");
    match err {
        EngineError::Invalid(msg) => {
            assert!(msg.contains("fingerprint mismatch"), "{msg}")
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    assert_eq!(
        workdir_file(&temp, path),
        mutated,
        "workdir untouched by rejected discard"
    );

    // The recomputed fingerprint for the CURRENT diff discards fine.
    let current = rendered_fingerprint(&temp, path, 0);
    ENGINE
        .discard(
            &temp,
            &[StageTarget::Hunk {
                path: path.to_string(),
                hunk: 0,
                fingerprint: Some(current),
            }],
        )
        .expect("discard with matching fingerprint");
    let after = workdir_file(&temp, path);
    assert!(after.contains("L02\n"), "hunk discarded: {after}");
    assert!(!after.contains("L02-other"), "{after}");
}

#[test]
fn stage_untracked_hunk_fingerprint_matches_synthesized_hunk() {
    // Untracked files have no libgit2 patch: both the rendered diff and
    // the staging core synthesize the all-added hunk — the fingerprints
    // must still agree (incl. CRLF content, where the two syntheses trim
    // differently but normalize to the same text).
    let temp = TempRepo::new("stage-untracked-fp");
    temp.write("keep.txt", "k\n");
    temp.add_all_and_commit("base");
    temp.write_bytes("u.txt", b"U1\r\nU2\r\n");

    let fingerprint = rendered_fingerprint(&temp, "u.txt", 0);
    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: "u.txt".to_string(),
                    hunk: 0,
                    fingerprint: Some(fingerprint),
                }],
                false,
            ),
        )
        .expect("stage untracked hunk with matching fingerprint");
    assert_eq!(index_blob(&temp, "u.txt"), "U1\r\nU2\r\n");
}

#[test]
fn line_staging_untracked_file_subset() {
    let temp = TempRepo::new("stage-lines-untracked");
    temp.write("u.txt", "U1\nU2\nU3\nU4\nU5\n");

    ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Lines {
                    path: "u.txt".to_string(),
                    hunk: 0,
                    ranges: line_ranges(&[(2, 3)]),
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect("stage untracked lines");
    assert_eq!(index_blob(&temp, "u.txt"), "U2\nU3\n");
    assert_eq!(workdir_file(&temp, "u.txt"), "U1\nU2\nU3\nU4\nU5\n");
}

#[test]
fn binary_hunk_staging_is_rejected() {
    let temp = TempRepo::new("stage-binary");
    temp.write("bin.dat", "text for now\n");
    temp.add_all_and_commit("base");
    temp.write_bytes("bin.dat", b"\x00\x01\x02binary now\x00");

    let err = ENGINE
        .stage(
            &temp,
            &stage_req(
                vec![StageTarget::Hunk {
                    path: "bin.dat".to_string(),
                    hunk: 0,
                    fingerprint: None,
                }],
                false,
            ),
        )
        .expect_err("binary hunk staging must fail");
    match err {
        EngineError::Invalid(msg) => assert!(msg.contains("binary"), "{msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn commit_creates_and_amends_preserving_author() {
    let temp = TempRepo::new("commit-amend");
    temp.write("a.txt", "v1\n");
    temp.stage("a.txt");
    let sha1 = ENGINE.commit(&temp, &commit_opts("first")).expect("commit");
    assert_eq!(temp.head_sha(), sha1);

    let head = temp.head().unwrap().peel_to_commit().unwrap();
    assert_eq!(head.author().name().unwrap(), "Engine Test");
    assert_eq!(head.message().unwrap(), "first");
    assert_eq!(head.parent_count(), 0);

    // Amend with a staged change and a new committer identity: the original
    // author must be preserved (git amend semantics).
    temp.write("a.txt", "v2\n");
    temp.stage("a.txt");
    temp.config()
        .unwrap()
        .set_str("user.name", "Committer Now")
        .unwrap();
    let sha2 = ENGINE
        .commit(
            &temp,
            &CommitOptions {
                amend: true,
                ..commit_opts("first (amended)")
            },
        )
        .expect("amend");
    assert_ne!(sha1, sha2);
    let amended = temp
        .find_commit(git2::Oid::from_str(&sha2).unwrap())
        .unwrap();
    assert_eq!(amended.parent_count(), 0, "root parents preserved");
    assert_eq!(amended.author().name().unwrap(), "Engine Test");
    assert_eq!(amended.committer().name().unwrap(), "Committer Now");
    assert_eq!(amended.message().unwrap(), "first (amended)");
    let tree = amended.tree().unwrap();
    let blob = temp
        .find_blob(tree.get_path(Path::new("a.txt")).unwrap().id())
        .unwrap();
    assert_eq!(String::from_utf8_lossy(blob.content()), "v2\n");
}

#[test]
fn commit_author_override_and_empty_guards() {
    let temp = TempRepo::new("commit-author-empty");
    temp.write("a.txt", "v1\n");
    temp.stage("a.txt");

    let override_author = GitSignature {
        name: "Override Author".to_string(),
        email: "override@test.local".to_string(),
        time: 1_600_000_000,
        offset_minutes: 60,
    };
    let sha = ENGINE
        .commit(
            &temp,
            &CommitOptions {
                author: Some(override_author),
                signoff: false,
                paths: None,
                ..commit_opts("authored")
            },
        )
        .expect("commit with author override");
    let commit = temp
        .find_commit(git2::Oid::from_str(&sha).unwrap())
        .unwrap();
    assert_eq!(commit.author().name().unwrap(), "Override Author");
    assert_eq!(commit.author().email().unwrap(), "override@test.local");
    assert_eq!(commit.author().when().seconds(), 1_600_000_000);
    assert_eq!(commit.committer().name().unwrap(), "Engine Test");

    // Nothing new staged: refused, then allowed with allow_empty.
    match ENGINE
        .commit(&temp, &commit_opts("empty"))
        .map_err(EngineError::into_inner)
    {
        Err(EngineError::Invalid(msg)) => assert!(msg.contains("nothing to commit"), "{msg}"),
        other => panic!("expected Invalid nothing-to-commit, got {other:?}"),
    }
    let empty_sha = ENGINE
        .commit(
            &temp,
            &CommitOptions {
                allow_empty: true,
                ..commit_opts("explicitly empty")
            },
        )
        .expect("allow_empty commits");
    assert_ne!(empty_sha, sha);
    let empty = temp
        .find_commit(git2::Oid::from_str(&empty_sha).unwrap())
        .unwrap();
    assert_eq!(
        empty.parent_ids().next().unwrap().to_string(),
        sha,
        "empty commit on top of the previous one"
    );

    // Blank messages are refused outright.
    match ENGINE
        .commit(&temp, &commit_opts("   "))
        .map_err(EngineError::into_inner)
    {
        Err(EngineError::Invalid(msg)) => assert!(msg.contains("empty"), "{msg}"),
        other => panic!("expected Invalid empty-message, got {other:?}"),
    }
}

#[test]
fn signing_info_reflects_config_and_routes_commits_to_cli() {
    let temp = TempRepo::new("signing");
    temp.write("a.txt", "v1\n");
    temp.stage("a.txt");

    let info = ENGINE.signing_info(&temp).expect("signing info default");
    assert!(!info.active);
    assert_eq!(info.format, "openpgp");
    assert_eq!(info.key_id, None);

    let mut config = temp.config().unwrap();
    config.set_str("commit.gpgsign", "true").unwrap();
    config.set_str("gpg.format", "ssh").unwrap();
    config.set_str("user.signingkey", "SHA256:abc123").unwrap();

    let info = ENGINE.signing_info(&temp).expect("signing info set");
    assert!(info.active);
    assert_eq!(info.format, "ssh");
    assert_eq!(info.key_id.as_deref(), Some("SHA256:abc123"));

    match ENGINE.commit(&temp, &commit_opts("signed")) {
        Err(EngineError::Unsupported(msg)) => assert!(msg.contains("signing"), "{msg}"),
        other => panic!("expected Unsupported signing, got {other:?}"),
    }

    config.set_str("commit.gpgsign", "false").unwrap();
    let info = ENGINE.signing_info(&temp).expect("signing info off");
    assert!(!info.active);
    ENGINE
        .commit(&temp, &commit_opts("unsigned ok"))
        .expect("unsigned commit succeeds");
}

#[test]
fn hooks_reported_and_commit_hooks_route_to_cli() {
    let temp = TempRepo::new("hooks");
    temp.write("a.txt", "v1\n");
    temp.stage("a.txt");

    let hooks = ENGINE.hooks(&temp).expect("hooks default");
    assert_eq!(hooks.len(), 5, "five known hook kinds");
    assert!(hooks.iter().all(|h| !h.present && !h.executable));

    let hooks_dir = temp.commondir().join("hooks");
    std::fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
    let hook = hooks_dir.join("pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&hook, perms).expect("chmod 644");
    }

    let hooks = ENGINE.hooks(&temp).expect("hooks with file");
    let pre = hooks
        .iter()
        .find(|h| h.kind == "pre-commit")
        .expect("pre-commit reported");
    assert!(pre.present);
    #[cfg(unix)]
    assert!(!pre.executable, "0644 has no exec bit on unix");
    #[cfg(windows)]
    assert!(pre.executable, "git-for-windows runs present hooks");

    // Unix: a non-executable hook does not force the CLI path...
    #[cfg(unix)]
    {
        ENGINE
            .commit(&temp, &commit_opts("no exec bit"))
            .expect("non-executable hook ignored");
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook, perms).expect("chmod 755");
    }

    // ...but an executable one routes commits to the CLI engine.
    match ENGINE.commit(&temp, &commit_opts("hooked")) {
        Err(EngineError::Unsupported(msg)) => assert!(msg.contains("hooks"), "{msg}"),
        other => panic!("expected Unsupported hooks, got {other:?}"),
    }

    // no_verify bypasses the routing decision.
    temp.write("a.txt", "v2\n");
    temp.stage("a.txt");
    ENGINE
        .commit(
            &temp,
            &CommitOptions {
                no_verify: true,
                ..commit_opts("skipped hooks")
            },
        )
        .expect("no_verify bypasses hooks");
}

// ---------------------------------------------------------------------------
// discard (M9)
// ---------------------------------------------------------------------------

#[test]
fn discard_file_restores_head_and_drops_untracked() {
    let temp = TempRepo::new("discard-file");
    temp.write("a.txt", "v1\n");
    temp.write("gone.txt", "x\n");
    temp.add_all_and_commit("base");

    // Tracked file: staged + unstaged changes both vanish.
    temp.write("a.txt", "v1\nstaged\n");
    temp.stage("a.txt");
    temp.write("a.txt", "v1\nstaged\nworkdir\n");
    // Untracked file.
    temp.write("new.txt", "brand new\n");

    ENGINE
        .discard(&temp, &[file_target("a.txt"), file_target("new.txt")])
        .expect("discard");

    assert_eq!(index_blob(&temp, "a.txt"), "v1\n", "index back to HEAD");
    assert_eq!(workdir_file(&temp, "a.txt"), "v1\n", "workdir back to HEAD");
    assert!(
        !temp.repo.workdir().unwrap().join("new.txt").exists(),
        "untracked file deleted"
    );
    assert!(
        temp.repo
            .index()
            .unwrap()
            .get_path(Path::new("new.txt"), 0)
            .is_none(),
        "index entry gone"
    );
    assert_eq!(workdir_file(&temp, "gone.txt"), "x\n", "untouched path");
}

#[test]
fn discard_file_deletes_newly_added_and_restores_deleted() {
    let temp = TempRepo::new("discard-add-del");
    temp.write("base.txt", "b\n");
    temp.add_all_and_commit("base");

    // Newly added (staged, not in HEAD): file + index entry gone.
    temp.write("added.txt", "a\n");
    temp.stage("added.txt");
    ENGINE
        .discard(&temp, &[file_target("added.txt")])
        .expect("discard added");
    assert!(!temp.repo.workdir().unwrap().join("added.txt").exists());

    // Deleted in workdir (not staged): restored from index/HEAD.
    let _ = std::fs::remove_file(temp.repo.workdir().unwrap().join("base.txt"));
    ENGINE
        .discard(&temp, &[file_target("base.txt")])
        .expect("discard delete");
    assert_eq!(workdir_file(&temp, "base.txt"), "b\n");
}

#[test]
fn discard_handles_read_only_workdir_files() {
    let temp = TempRepo::new("discard-readonly");
    temp.write("base.txt", "b\n");
    temp.add_all_and_commit("base");

    // Tracked, modified and read-only: restore must be able to write it.
    let tracked = temp.repo.workdir().unwrap().join("base.txt");
    std::fs::write(&tracked, "modified\n").expect("write");
    set_readonly(&tracked, true);
    // Untracked and read-only: deletion must clear the attribute first
    // (Windows blocks remove_file on read-only files).
    let untracked = temp.repo.workdir().unwrap().join("locked.txt");
    std::fs::write(&untracked, "locked\n").expect("write");
    set_readonly(&untracked, true);

    ENGINE
        .discard(&temp, &[file_target("base.txt"), file_target("locked.txt")])
        .expect("discard read-only files");

    assert_eq!(workdir_file(&temp, "base.txt"), "b\n", "restored");
    assert!(!untracked.exists(), "read-only untracked file deleted");
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut perms = std::fs::metadata(path).expect("metadata").permissions();
    perms.set_readonly(readonly);
    std::fs::set_permissions(path, perms).expect("set_permissions");
}

#[test]
fn discard_hunks_reverses_only_selected_changes() {
    let temp = TempRepo::new("discard-hunks");
    let (path, base, _changed) = three_change_file(&temp);

    // Discard only the first hunk (the L02 modification): the inserted
    // lines and the deleted L23 stay.
    ENGINE
        .discard(
            &temp,
            &[StageTarget::Hunk {
                path: path.to_string(),
                hunk: 0,
                fingerprint: None,
            }],
        )
        .expect("discard hunk 0");

    let after = workdir_file(&temp, path);
    assert!(after.contains("L02\n"), "line 2 back to base: {after}");
    assert!(after.contains("INS-A"), "insertion kept");
    assert!(!after.contains("L23"), "deletion kept");
    // Index untouched (still HEAD).
    assert_eq!(index_blob(&temp, path), base);
}

#[test]
fn discard_file_handles_pathspec_metacharacters_in_name() {
    let temp = TempRepo::new("discard-glob-name");
    temp.write("a[1].txt", "v1\n");
    temp.add_all_and_commit("base");

    // Staged + unstaged changes on a name that a pathspec would read as a
    // glob character class: the discard must address the literal path.
    temp.write("a[1].txt", "v1\nstaged\n");
    temp.stage("a[1].txt");
    temp.write("a[1].txt", "v1\nstaged\nworkdir\n");

    ENGINE
        .discard(&temp, &[file_target("a[1].txt")])
        .expect("discard glob-named file");

    assert_eq!(index_blob(&temp, "a[1].txt"), "v1\n", "index back to HEAD");
    assert_eq!(
        workdir_file(&temp, "a[1].txt"),
        "v1\n",
        "workdir back to HEAD"
    );
}

#[test]
fn discard_file_restores_both_sides_of_a_rename() {
    let temp = TempRepo::new("discard-rename");
    temp.write("old name.txt", "content\n");
    temp.add_all_and_commit("base");

    // Stage a rename; callers pass the new path plus the old one from the
    // status entry, and the pair must land back on HEAD.
    std::fs::rename(
        temp.repo.workdir().unwrap().join("old name.txt"),
        temp.repo.workdir().unwrap().join("new name.txt"),
    )
    .expect("rename");
    temp.stage_removal("old name.txt");
    temp.stage("new name.txt");

    ENGINE
        .discard(
            &temp,
            &[file_target("new name.txt"), file_target("old name.txt")],
        )
        .expect("discard rename");

    assert_eq!(workdir_file(&temp, "old name.txt"), "content\n");
    assert!(
        !temp.repo.workdir().unwrap().join("new name.txt").exists(),
        "renamed copy deleted"
    );
    let index = temp.repo.index().unwrap();
    assert!(index.get_path(Path::new("old name.txt"), 0).is_some());
    assert!(index.get_path(Path::new("new name.txt"), 0).is_none());
}

#[test]
fn unstage_handles_pathspec_metacharacters_in_name() {
    let temp = TempRepo::new("unstage-glob-name");
    temp.write("a[1].txt", "v1\n");
    temp.add_all_and_commit("base");
    temp.write("a[1].txt", "v1\nstaged\n");
    temp.stage("a[1].txt");

    ENGINE
        .stage(
            &temp,
            &StageRequest {
                targets: vec![file_target("a[1].txt")],
                unstage: true,
                also_unstage: None,
                whitespace: None,
                context_lines: None,
            },
        )
        .expect("unstage glob-named file");

    assert_eq!(index_blob(&temp, "a[1].txt"), "v1\n", "index back to HEAD");
}

#[test]
fn discard_lines_reverses_selected_lines_only() {
    let temp = TempRepo::new("discard-lines");
    let (path, base, _changed) = three_change_file(&temp);

    // Discard just INS-B (new-side line of the insertion hunk).
    ENGINE
        .discard(
            &temp,
            &[StageTarget::Lines {
                path: path.to_string(),
                hunk: 1,
                ranges: line_ranges(&[(14, 14)]),
                fingerprint: None,
            }],
        )
        .expect("discard one line");

    let after = workdir_file(&temp, path);
    assert!(after.contains("INS-A"), "INS-A kept: {after}");
    assert!(!after.contains("INS-B"), "INS-B discarded");
    assert!(!after.contains("L23"), "other hunks untouched");
    assert_eq!(index_blob(&temp, path), base, "index untouched");
}

// ---------------------------------------------------------------------------
// regex log filter + diff Index→Commit (M9)
// ---------------------------------------------------------------------------

#[test]
fn log_regex_filter_matches_and_rejects_bad_patterns() {
    let temp = TempRepo::new("log-regex");
    temp.write("a.txt", "1\n");
    temp.add_all_and_commit("feat: add widget");
    temp.write("a.txt", "2\n");
    temp.add_all_and_commit("fix(widget): repair");
    temp.write("a.txt", "3\n");
    temp.add_all_and_commit("chore: cleanup");

    let filter = LogFilter {
        text: Some(r"^(feat|fix)\(widget\)".to_string()),
        regex: true,
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&temp, &filter, 10, None).expect("regex log");
    assert_eq!(commits.len(), 1, "{commits:?}");
    assert!(commits[0].summary.contains("fix(widget)"));

    // Anchored pattern that matches nothing.
    let filter = LogFilter {
        text: Some(r"^nope$".to_string()),
        regex: true,
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&temp, &filter, 10, None).unwrap();
    assert!(commits.is_empty());

    // Invalid regex → friendly Invalid, not a panic.
    let filter = LogFilter {
        text: Some("(unclosed".to_string()),
        regex: true,
        ..Default::default()
    };
    match ENGINE.log(&temp, &filter, 10, None) {
        Err(EngineError::Invalid(msg)) => assert!(msg.contains("invalid regex"), "{msg}"),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn diff_index_against_commit_shows_staged_vs_target() {
    let temp = TempRepo::new("diff-index-commit");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("c1");
    let first = temp.head_sha();
    temp.write("a.txt", "one\ntwo\n");
    temp.add_all_and_commit("c2");
    // Staged change diverging from HEAD.
    temp.write("a.txt", "one\ntwo\nthree\n");
    temp.stage("a.txt");

    // Staged content vs the first commit (old side = Index): "two" and
    // "three" exist only on the index side → deletions going index→commit.
    let diff = ENGINE
        .diff(
            &temp,
            &DiffSide::Index,
            &DiffSide::Commit(first.clone()),
            None,
            false,
        )
        .expect("index vs commit");
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].deletions, 2, "{:?}", diff[0].hunks);

    // Staged content vs HEAD: only "three" is index-only.
    let diff = ENGINE
        .diff(&temp, &DiffSide::Index, &DiffSide::Head, None, false)
        .expect("index vs HEAD");
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].deletions, 1);

    // Identical sides (index == HEAD's tree) → empty.
    temp.write("a.txt", "one\ntwo\n");
    temp.stage("a.txt");
    let diff = ENGINE
        .diff(&temp, &DiffSide::Index, &DiffSide::Head, None, false)
        .unwrap();
    assert!(diff.is_empty());
}

#[test]
fn log_keeps_merged_branch_line_under_its_merge() {
    // git --topo-order emits a merged branch's line directly under the
    // merge, even when the first-parent line carries newer timestamps.
    // libgit2's TIME|TOPOLOGICAL interleaved the lines (newest-ready pop
    // first), which tangling the commit-graph lanes.
    let temp = TempRepo::new("log-line-grouping");
    let repo = &temp.repo;

    let tree_oid = repo.index().expect("index").write_tree().expect("tree");
    let tree = repo.find_tree(tree_oid).expect("find tree");
    let commit_at = |message: &str, time: i64, parents: &[&git2::Commit]| {
        let sig =
            git2::Signature::new("T", "t@test.local", &git2::Time::new(time, 0)).expect("sig");
        repo.commit(None, &sig, &sig, message, &tree, parents)
            .expect("commit")
    };
    let find = |oid: &git2::Oid| repo.find_commit(*oid).expect("find commit");

    let a = commit_at("base", 100, &[]);
    let fix = commit_at("fix", 200, &[&find(&a)]);
    // Newer than the fix branch: the trap that made libgit2 pop the
    // mainline before the merged line.
    let mainline = commit_at("main work", 300, &[&find(&a)]);
    let merge = commit_at("merge", 400, &[&find(&mainline), &find(&fix)]);

    let filter = LogFilter {
        refs: vec![merge.to_string()],
        ..Default::default()
    };
    let (page, next) = ENGINE.log(repo, &filter, 10, None).expect("log");
    assert!(next.is_none());
    let shas: Vec<String> = page.iter().map(|c| c.sha.clone()).collect();
    assert_eq!(
        shas,
        vec![
            merge.to_string(),
            fix.to_string(),      // merged line directly under its merge
            mainline.to_string(), // first-parent line resumes after
            a.to_string(),
        ],
        "unexpected order: {shas:?}"
    );
}

// ---------------------------------------------------------------------------
// internal refs (checkpoints / trash / stash) stay out of history
// ---------------------------------------------------------------------------

/// Writes `refs/mygitui/*` + `refs/stash` + `refs/sessions/*` fixtures: a checkpoint snapshot
/// commit and a trash tip, both parented on HEAD (HEAD itself does not
/// move — the app's undo model), a stash commit, and an internal agent session commit.
/// Every hidden commit is reachable only from its hidden ref.
fn plant_internal_refs(temp: &TempRepo) -> (String, String, String) {
    let repo: &Repository = temp;
    let sig = repo.signature().expect("signature");
    let head = repo
        .head()
        .expect("head")
        .peel_to_commit()
        .expect("head commit");
    let tree = head.tree().expect("tree");

    // Checkpoint snapshot: same tree as HEAD, parented on HEAD, only
    // reachable from its hidden ref.
    let cp = repo
        .commit(
            None,
            &sig,
            &sig,
            "checkpoint: pre-restore\n\nmygitui-checkpoint\nbranch: main\nworktree: yes\n",
            &tree,
            &[&head],
        )
        .expect("checkpoint commit");
    repo.reference(
        "refs/mygitui/checkpoints/1-pre-restore",
        cp,
        true,
        "test: checkpoint ref",
    )
    .expect("checkpoint ref");

    // Trash tip: a force-deleted branch head kept alive by the trash ref.
    let trash = repo
        .commit(None, &sig, &sig, "deleted branch tip", &tree, &[&head])
        .expect("trash commit");
    repo.reference("refs/mygitui/trash/x", trash, true, "test: trash ref")
        .expect("trash ref");

    // Stash: a plain commit behind refs/stash (the walk must not care).
    let stash = repo
        .commit(None, &sig, &sig, "WIP on main", &tree, &[&head])
        .expect("stash commit");
    repo.reference("refs/stash", stash, true, "test: stash ref")
        .expect("stash ref");

    // Agent host session: internal agent commits must stay out of the commit graph.
    let session = repo
        .commit(
            None,
            &sig,
            &sig,
            "Agent host session e43a8348-... - turn 1",
            &tree,
            &[&head],
        )
        .expect("session commit");
    repo.reference("refs/sessions/e43a8348", session, true, "test: session ref")
        .expect("session ref");
    repo.reference(
        "refs/antigravity/session-1",
        session,
        true,
        "test: antigravity ref",
    )
    .expect("antigravity ref");

    (cp.to_string(), stash.to_string(), session.to_string())
}

#[test]
fn log_excludes_internal_refs_from_walk_and_decorations() {
    let temp = TempRepo::new("internal-refs");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("base");
    temp.write("a.txt", "two\n");
    temp.add_all_and_commit("second");
    let (cp_sha, stash_sha, session_sha) = plant_internal_refs(&temp);

    let (page, next) = ENGINE
        .log(&temp, &LogFilter::default(), 50, None)
        .expect("log");
    assert!(next.is_none(), "two real commits must end the walk");
    assert_eq!(
        page.len(),
        2,
        "internal commits leak into the walk: {page:?}"
    );
    for commit in &page {
        assert_ne!(commit.sha, cp_sha, "checkpoint commit leaked into the log");
        assert_ne!(commit.sha, stash_sha, "stash commit leaked into the log");
        assert_ne!(
            commit.sha, session_sha,
            "agent session commit leaked into the log"
        );
        for r in &commit.refs {
            assert!(
                !r.starts_with("mygitui/")
                    && *r != "stash"
                    && !r.starts_with("sessions/")
                    && !r.starts_with("antigravity/"),
                "internal decoration chip leaked: {r}"
            );
        }
    }
}

#[test]
fn branch_reachable_checkpoint_commit_stays_visible() {
    // A checkpoint adopted into a branch (reset-to-here / restore) is a real
    // ancestor: the walk must include it and surface its checkpoint summary.
    let temp = TempRepo::new("adopted-checkpoint");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("base");
    temp.write("a.txt", "two\n");
    temp.add_all_and_commit("second");
    let (cp_sha, _stash_sha, _session_sha) = plant_internal_refs(&temp);

    let cp_commit = temp
        .revparse_single(&cp_sha)
        .expect("checkpoint object")
        .peel_to_commit()
        .expect("checkpoint commit");
    temp.branch("from-cp", &cp_commit, false).expect("branch");

    let (page, _next) = ENGINE
        .log(&temp, &LogFilter::default(), 50, None)
        .expect("log");
    let adopted = page
        .iter()
        .find(|c| c.sha == cp_sha)
        .expect("adopted checkpoint visible");
    assert!(adopted.summary.starts_with("checkpoint: "));
    // The branch decoration is real (short name, no hidden prefix).
    assert!(
        adopted.refs.iter().any(|r| r == "from-cp"),
        "branch decoration missing: {:?}",
        adopted.refs
    );
}

// ---------------------------------------------------------------------------
// checkout_commit (detach HEAD at a commit)
// ---------------------------------------------------------------------------

#[test]
fn checkout_commit_detaches_and_switch_back_restores() {
    let temp = TempRepo::new("checkout-commit");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("one");
    let first = temp.head_sha();
    temp.write("a.txt", "two\n");
    temp.add_all_and_commit("two");
    assert_ne!(temp.head_sha(), first, "fixture sanity");
    // TempRepo::new uses Repository::init's default branch name.
    let branch = temp
        .head()
        .expect("head")
        .shorthand()
        .expect("branch name")
        .to_string();

    ENGINE
        .checkout_commit(&temp, &first, &mut |_| {})
        .expect("checkout commit");
    assert!(
        temp.head_detached().expect("detached query"),
        "HEAD must detach"
    );
    assert_eq!(
        temp.head()
            .expect("head")
            .target()
            .expect("target")
            .to_string(),
        first
    );
    let content =
        std::fs::read_to_string(temp.workdir().unwrap().join("a.txt")).expect("workdir read");
    assert_eq!(
        content, "one\n",
        "workdir must match the checked-out commit"
    );

    // The documented way back: a branch switch re-attaches HEAD.
    ENGINE
        .branch_switch_impl(&temp, &branch, false, &mut |_| {})
        .expect("switch back");
    assert!(
        !temp.head_detached().expect("detached query"),
        "switch must re-attach HEAD"
    );
}

#[test]
fn checkout_commit_rejects_unknown_sha() {
    let temp = TempRepo::new("checkout-commit-miss");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("one");
    let err = ENGINE
        .checkout_commit(
            &temp,
            "0123456789abcdef0123456789abcdef01234567",
            &mut |_| {},
        )
        .expect_err("unknown sha must fail");
    assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
}

// ---------------------------------------------------------------------------
// path validation at the discard boundary (engine::paths)
// ---------------------------------------------------------------------------

#[test]
fn discard_rejects_traversal_and_absolute_paths_and_writes_nothing() {
    let temp = TempRepo::new("discard-traversal");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("one");
    temp.write("a.txt", "modified\n");

    // A `..` target would escape the workdir into the temp dir's parent;
    // nothing may be written there.
    let escape = temp
        ._dir
        .parent()
        .expect("temp dir has a parent")
        .join("mygitui-escape-probe.txt");
    let _ = std::fs::remove_file(&escape);
    for bad in [
        "../mygitui-escape-probe.txt",
        "sub/../../escape",
        "/etc/passwd",
    ] {
        let err = ENGINE
            .discard(&temp.repo, &[StageTarget::File(bad.to_string())])
            .expect_err("unvalidated target must fail");
        assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    }
    assert!(
        !escape.exists(),
        "a `..` target must never write outside the workdir"
    );
    // Nothing inside the workdir changed either: the file keeps its dirty bytes.
    let content = std::fs::read_to_string(temp._dir.join("a.txt")).expect("read a.txt");
    assert_eq!(content, "modified\n");

    // The happy path still discards (validation did not break discard).
    ENGINE
        .discard(&temp.repo, &[StageTarget::File("a.txt".into())])
        .expect("plain relative discard");
    let content = std::fs::read_to_string(temp._dir.join("a.txt")).expect("read a.txt");
    assert_eq!(content, "one\n");
    let _ = std::fs::remove_file(&escape);
}

// ---------------------------------------------------------------------------
// blob (image-diff side reads)
// ---------------------------------------------------------------------------

#[test]
fn blob_reads_head_index_and_worktree_sides() {
    let temp = TempRepo::new("blob-sides");
    temp.write("img.bin", "committed-v1");
    temp.add_all_and_commit("c1 base");

    // Worktree rewrite (unstaged) + staged rewrite: three different bytes.
    temp.write("img.bin", "worktree-v3");
    {
        let mut index = temp.repo.index().expect("index");
        index.add_path(Path::new("img.bin")).expect("stage");
        index.write().expect("write index");
    }

    let head = ENGINE
        .blob(&temp.repo, &DiffSide::Head, "img.bin")
        .expect("head blob");
    assert_eq!(head, b"committed-v1");

    let index = ENGINE
        .blob(&temp.repo, &DiffSide::Index, "img.bin")
        .expect("index blob");
    assert_eq!(index, b"worktree-v3");

    let worktree = ENGINE
        .blob(&temp.repo, &DiffSide::Worktree, "img.bin")
        .expect("worktree blob");
    assert_eq!(worktree, b"worktree-v3");
}

#[test]
fn blob_reads_commit_side_by_sha() {
    let temp = TempRepo::new("blob-commit-side");
    temp.write("img.bin", "v1");
    let c1 = temp.add_all_and_commit("c1");
    temp.write("img.bin", "v2");
    let _c2 = temp.add_all_and_commit("c2");

    let old = ENGINE
        .blob(&temp.repo, &DiffSide::Commit(c1.to_string()), "img.bin")
        .expect("parent-side blob");
    assert_eq!(old, b"v1");
}

#[test]
fn blob_missing_path_is_an_error() {
    let temp = TempRepo::new("blob-missing");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("c1");

    // A side without the path (deleted file's new side, added file's old
    // side) rejects — the FE renders its "unavailable" placeholder.
    for side in [DiffSide::Head, DiffSide::Index, DiffSide::Worktree] {
        let err = ENGINE
            .blob(&temp.repo, &side, "gone.png")
            .expect_err("missing path must fail");
        assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    }
}

#[test]
fn blob_rejects_traversal_and_absolute_paths() {
    let temp = TempRepo::new("blob-traversal");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("c1");

    for bad in ["../outside.png", "sub/../../escape.png", "/etc/passwd"] {
        let err = ENGINE
            .blob(&temp.repo, &DiffSide::Head, bad)
            .expect_err("unvalidated path must fail");
        assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
    }
}

#[test]
fn blob_refuses_oversized_files() {
    let oversized = READ_FILE_MAX_BYTES + 1;
    let temp = TempRepo::new("blob-cap");
    let big = temp.repo.workdir().unwrap().join("big.png");
    std::fs::write(&big, vec![b'x'; oversized as usize]).expect("write big file");
    // Stage + commit WITHOUT rewriting the file (TempRepo::write would
    // replace the content under test); commit_tree commits the index as-is.
    {
        let mut index = temp.repo.index().expect("index");
        index.add_path(Path::new("big.png")).expect("add big");
        index.write().expect("write index");
    }
    temp.commit_tree("c1 big");

    // Committed blob above the cap...
    let err = ENGINE
        .blob(&temp.repo, &DiffSide::Head, "big.png")
        .expect_err("oversized committed blob must fail");
    assert!(err.to_string().contains("read limit"), "{err}");

    // ...and the worktree side of the same file.
    let err = ENGINE
        .blob(&temp.repo, &DiffSide::Worktree, "big.png")
        .expect_err("oversized worktree file must fail");
    assert!(err.to_string().contains("read limit"), "{err}");
}

// ---------------------------------------------------------------------------
// blob_info / blob_range (ADR 0020: lazy kind resolution for the diff hosts)
// ---------------------------------------------------------------------------

#[test]
fn blob_info_names_kind_mime_and_size_per_side() {
    let temp = TempRepo::new("blob-info");
    temp.write_bytes("pic.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    temp.write("notes.md", "# title\n");
    temp.add_all_and_commit("c1");
    // A worktree rewrite the classifier must decide from content: JPEG
    // magic bytes behind a `.md` name.
    temp.write_bytes("notes.md", b"\xff\xd8\xff\xe0binary now");

    let png = ENGINE
        .blob_info(&temp.repo, &DiffSide::Head, "pic.png")
        .expect("png info");
    assert_eq!((png.kind, png.size), (FileKind::Image, 16));
    assert_eq!(png.mime, "image/png");
    assert_eq!(png.link_target, None);

    let head_notes = ENGINE
        .blob_info(&temp.repo, &DiffSide::Head, "notes.md")
        .expect("head notes");
    assert_eq!(head_notes.kind, FileKind::Markdown);
    assert_eq!(head_notes.mime, "text/markdown");
    assert_eq!(head_notes.size, 8);
    let worktree_notes = ENGINE
        .blob_info(&temp.repo, &DiffSide::Worktree, "notes.md")
        .expect("worktree notes");
    assert_eq!(worktree_notes.kind, FileKind::Image);
    assert_eq!(worktree_notes.mime, "image/jpeg");
    assert_eq!(worktree_notes.size, 14);
    // The index still holds the committed text.
    let index_notes = ENGINE
        .blob_info(&temp.repo, &DiffSide::Index, "notes.md")
        .expect("index notes");
    assert_eq!(index_notes.kind, FileKind::Markdown);

    let err = ENGINE
        .blob_info(&temp.repo, &DiffSide::Head, "gone.txt")
        .expect_err("missing path must fail");
    assert!(matches!(err, EngineError::Invalid(_)), "{err:?}");
}

#[test]
fn blob_info_names_an_oversized_blob_without_inflating_it() {
    let oversized = READ_FILE_MAX_BYTES + 1;
    let temp = TempRepo::new("blob-info-cap");
    std::fs::write(
        temp.repo.workdir().unwrap().join("big.png"),
        vec![b'x'; oversized as usize],
    )
    .expect("write big file");
    temp.stage("big.png");
    temp.commit_tree("c1 big");

    let info = ENGINE
        .blob_info(&temp.repo, &DiffSide::Head, "big.png")
        .expect("over-cap blob is still named");
    assert_eq!(info.size, oversized);
    // Extension hint only — yet enough to pick a renderer.
    assert_eq!(info.kind, FileKind::Image);
    assert!(ENGINE.blob(&temp.repo, &DiffSide::Head, "big.png").is_err());
    // The whole read refuses over the cap, but a bounded slice streams
    // out of the stored blob: prefix and tail both read.
    assert_eq!(
        ENGINE
            .blob_range(&temp.repo, &DiffSide::Head, "big.png", 0, 16)
            .expect("over-cap prefix"),
        vec![b'x'; 16]
    );
    assert_eq!(
        ENGINE
            .blob_range(&temp.repo, &DiffSide::Head, "big.png", oversized - 4, 16)
            .expect("over-cap tail"),
        vec![b'x'; 4]
    );
}

#[test]
fn blob_range_reads_bounded_slices_on_every_side() {
    let temp = TempRepo::new("blob-range");
    temp.write("a.txt", "0123456789");
    temp.add_all_and_commit("c1");
    temp.write("a.txt", "worktree-0123");

    for (side, body) in [
        (DiffSide::Head, &b"0123456789"[..]),
        (DiffSide::Index, &b"0123456789"[..]),
        (DiffSide::Worktree, &b"worktree-0123"[..]),
    ] {
        assert_eq!(
            ENGINE
                .blob_range(&temp.repo, &side, "a.txt", 3, 4)
                .expect("mid slice"),
            &body[3..7]
        );
        // A short tail, then nothing past the end.
        assert_eq!(
            ENGINE
                .blob_range(&temp.repo, &side, "a.txt", body.len() as u64 - 2, 16)
                .expect("tail"),
            &body[body.len() - 2..]
        );
        assert!(ENGINE
            .blob_range(&temp.repo, &side, "a.txt", body.len() as u64 + 10, 16)
            .expect("past the end")
            .is_empty());
    }
    assert!(ENGINE
        .blob_range(&temp.repo, &DiffSide::Head, "gone.txt", 0, 16)
        .is_err());
}

#[cfg(unix)]
#[test]
fn blob_reads_refuse_a_link_out_of_the_workdir_but_follow_one_inside() {
    let temp = TempRepo::new("blob-symlink");
    temp.write("inside.txt", "in\n");
    temp.add_all_and_commit("c1");
    let workdir = temp.repo.workdir().unwrap().to_path_buf();
    std::os::unix::fs::symlink("inside.txt", workdir.join("in-link")).unwrap();
    std::os::unix::fs::symlink("../outside-secret", workdir.join("out-link")).unwrap();

    // Inside: the link's target is read.
    assert_eq!(
        ENGINE
            .blob(&temp.repo, &DiffSide::Worktree, "in-link")
            .expect("inside link reads its target"),
        b"in\n"
    );
    // Outside: refused, never followed.
    for op in [
        ENGINE
            .blob(&temp.repo, &DiffSide::Worktree, "out-link")
            .map(|_| ()),
        ENGINE
            .blob_range(&temp.repo, &DiffSide::Worktree, "out-link", 0, 16)
            .map(|_| ()),
    ] {
        let err = op.expect_err("escaping link must be refused");
        assert!(err.to_string().contains("outside the workdir"), "{err}");
    }
    // The link itself is still named for its card.
    let info = ENGINE
        .blob_info(&temp.repo, &DiffSide::Worktree, "out-link")
        .expect("link info");
    assert_eq!(info.kind, FileKind::Symlink);
    assert_eq!(info.link_target.as_deref(), Some("../outside-secret"));
}

// ---------------------------------------------------------------------------
// FileDiff change metadata (ADR 0020)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn diff_rows_carry_change_metadata() {
    let temp = TempRepo::new("diff-meta");
    temp.write("a.txt", "one\n");
    temp.write("keep.txt", "keep\n");
    temp.write("old name.txt", "moved body\n");
    temp.write("f.txt", "plain\n");
    let c1 = temp.add_all_and_commit("c1").to_string();
    let workdir = temp.repo.workdir().unwrap().to_path_buf();

    // Modify + chmod, delete, rename, file → link, and add a gitlink.
    temp.write("a.txt", "one\ntwo\n");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            workdir.join("a.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    std::fs::remove_file(workdir.join("keep.txt")).unwrap();
    std::fs::rename(workdir.join("old name.txt"), workdir.join("new name.txt")).unwrap();
    std::fs::remove_file(workdir.join("f.txt")).unwrap();
    std::os::unix::fs::symlink("a.txt", workdir.join("f.txt")).unwrap();
    for path in ["a.txt", "new name.txt", "f.txt"] {
        temp.stage(path);
    }
    // What `git mv` records: the old name leaves the index too.
    temp.stage_removal("old name.txt");
    temp.stage_removal("keep.txt");
    {
        // Any commit oid stands in for the submodule's checked-out commit.
        let gitlink = git2::IndexEntry {
            ctime: git2::IndexTime::new(0, 0),
            mtime: git2::IndexTime::new(0, 0),
            dev: 0,
            ino: 0,
            mode: GITLINK_MODE,
            uid: 0,
            gid: 0,
            file_size: 0,
            id: git2::Oid::from_str(&c1).unwrap(),
            flags: 0,
            flags_extended: 0,
            path: b"vendor/lib".to_vec(),
        };
        let mut index = temp.repo.index().unwrap();
        index.add(&gitlink).unwrap();
        index.write().unwrap();
    }
    temp.commit_tree("c2");
    let c2 = temp.head_sha();

    let rows = ENGINE
        .diff(
            &temp.repo,
            &DiffSide::Commit(c1.clone()),
            &DiffSide::Commit(c2.clone()),
            None,
            false,
        )
        .expect("diff");

    let a = find_by_path(&rows, "a.txt");
    assert_eq!(a.status, Some(ChangeKind::Modified));
    assert_eq!((a.old_mode, a.new_mode), (Some(0o100644), Some(0o100755)));
    assert_eq!((a.old_size, a.new_size), (Some(4), Some(8)));
    assert!(a.old_oid.is_some() && a.new_oid.is_some());
    assert_ne!(a.old_oid, a.new_oid);
    assert_eq!(a.submodule, None);

    let keep = find_by_path(&rows, "keep.txt");
    assert_eq!(keep.status, Some(ChangeKind::Deleted));
    assert_eq!(
        (keep.new_mode, keep.new_oid.as_deref(), keep.new_size),
        (None, None, None)
    );
    assert_eq!(keep.old_size, Some(5));

    // `oldPath → path`, no numeric similarity anywhere on the row.
    let moved = find_by_path(&rows, "new name.txt");
    assert_eq!(
        moved.status,
        Some(ChangeKind::Renamed),
        "rows: {:?}",
        rows.iter()
            .map(|r| (&r.path, r.status, &r.old_path))
            .collect::<Vec<_>>()
    );
    assert_eq!(moved.old_path.as_deref(), Some("old name.txt"));

    let link = find_by_path(&rows, "f.txt");
    assert_eq!(link.status, Some(ChangeKind::Typechanged));
    assert_eq!(
        (link.old_mode, link.new_mode),
        (Some(0o100644), Some(0o120000))
    );
    assert_eq!(link.link_target.as_deref(), Some("a.txt"));
    assert_eq!(link.old_link_target, None);
    // A typechange carries no line hunks: the kind renders it.
    assert!(link.hunks.is_empty());

    let sub = find_by_path(&rows, "vendor/lib");
    assert_eq!(sub.status, Some(ChangeKind::Added));
    assert_eq!((sub.old_mode, sub.new_mode), (None, Some(0o160000)));
    assert_eq!(
        sub.submodule,
        Some(SubmoduleChange {
            old_commit: None,
            new_commit: Some(c1.clone()),
        })
    );
    // A gitlink has no file size.
    assert_eq!((sub.old_size, sub.new_size), (None, None));
}

#[test]
fn untracked_rows_are_marked_and_sized() {
    let temp = TempRepo::new("diff-untracked");
    temp.write("tracked.txt", "one\n");
    temp.add_all_and_commit("c1");
    temp.write_bytes("new.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    temp.write("notes.md", "# new\n");

    let rows = ENGINE
        .diff(
            &temp.repo,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            false,
        )
        .expect("diff");
    let png = find_by_path(&rows, "new.png");
    assert_eq!(png.status, Some(ChangeKind::Untracked));
    assert_eq!((png.old_mode, png.old_size), (None, None));
    assert_eq!((png.new_mode, png.new_size), (Some(0o100644), Some(16)));
    // Not text: no synthesized hunks; the renderer comes from the kind.
    assert!(png.hunks.is_empty());
    assert!(png.is_image);
    let notes = find_by_path(&rows, "notes.md");
    assert_eq!(notes.status, Some(ChangeKind::Untracked));
    assert_eq!(notes.new_size, Some(6));
    assert_eq!(notes.additions, 1);
}

#[test]
fn scratch_blame_ignore_probe() {
    let temp = TempRepo::new("scratch-ignore");
    temp.write("f.txt", "one\n");
    temp.add_all_and_commit("c1");
    let c1 = temp.head_sha();
    temp.write("f.txt", "one  \n");
    temp.add_all_and_commit("reformat");
    let c2 = temp.head_sha();
    temp.write(
        ".git-blame-ignore-revs",
        &format!("# formatting pass\n{c2}\n"),
    );
    let ignore = {
        // blame_ignore_set is private; reparse the file the same way here.
        let text = std::fs::read_to_string(temp.workdir().unwrap().join(".git-blame-ignore-revs"))
            .unwrap();
        let set: std::collections::HashSet<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| l.len() == 40 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|l| l.to_ascii_lowercase())
            .collect();
        set
    };
    println!("ignore set: {ignore:?}, c2={c2}");
    let filtered = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                ignore_revs: true,
                ..Default::default()
            },
        )
        .unwrap();
    println!("line1 sha: {}", filtered[0].sha);
    // bounded blame for comparison
    let bounded = ENGINE
        .blame(
            &temp,
            "f.txt",
            &BlameQuery {
                oldest: Some(c1.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    println!("bounded line1 sha: {} (c1={c1})", bounded[0].sha);
}

// ===== perf: R7 / R6 / R10 / R16 / R9 =====
// Fixtures and behavior checks for the diff fast path, the follow/path-filter
// Merkle short-circuits, the cheapest-first log filter order and the ODB
// header size checks. Explicit commit times keep the date-filter assertions
// deterministic ("when the test ran" would coalesce commits into one second).

/// Commit the index as-is with an explicit author/committer time (selective
/// staging variant — see [`commit_all_at_time`]).
fn commit_index_at_time(repo: &Repository, message: &str, when: i64) -> String {
    let mut index = repo.index().expect("index");
    let tree_oid = index.write_tree().expect("write tree");
    index.write().expect("write index");
    let tree = repo.find_tree(tree_oid).expect("tree");
    let sig = git2::Signature::new("Time Test", "time@test.local", &git2::Time::new(when, 0))
        .expect("signature");
    let mut parents = Vec::new();
    if let Ok(head) = repo.head() {
        parents.push(head.peel_to_commit().expect("head commit"));
    }
    let parent_refs: Vec<&git2::Commit<'_>> = parents.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
        .expect("commit")
        .to_string()
}

/// Stage everything and commit at an explicit author/committer time.
fn commit_all_at_time(repo: &Repository, message: &str, when: i64) -> String {
    let mut index = repo.index().expect("index");
    index
        .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
        .expect("add all");
    index.write().expect("write index");
    commit_index_at_time(repo, message, when)
}

fn shas_of(commits: &[super::types::CommitInfo]) -> Vec<&str> {
    commits.iter().map(|c| c.sha.as_str()).collect()
}

fn assert_same_file_diff(a: &super::types::FileDiff, b: &super::types::FileDiff) {
    assert_eq!(a.path, b.path);
    assert_eq!(a.old_path, b.old_path);
    assert_eq!(a.binary, b.binary);
    assert_eq!(a.is_image, b.is_image);
    assert_eq!(a.additions, b.additions);
    assert_eq!(a.deletions, b.deletions);
    assert_eq!(a.hunks.len(), b.hunks.len());
    for (ha, hb) in a.hunks.iter().zip(b.hunks.iter()) {
        assert_eq!(ha.old_start, hb.old_start);
        assert_eq!(ha.new_start, hb.new_start);
        assert_eq!(ha.lines.len(), hb.lines.len());
        for (la, lb) in ha.lines.iter().zip(hb.lines.iter()) {
            assert_eq!(
                (la.origin, la.old_no, la.new_no),
                (lb.origin, lb.old_no, lb.new_no)
            );
            assert_eq!(la.text, lb.text);
        }
    }
}

// ----- perf: R7 — pathspec-restricted diff fast path -----

/// A single-file request returns exactly what the unfiltered diff would for
/// that file (the restricted diff must be a superset `paths_allow` accepts).
#[test]
fn single_file_diff_matches_the_unfiltered_result() {
    let temp = TempRepo::new("r7-single-file");
    temp.write("f.txt", "one\ntwo\n");
    temp.write("g.txt", "alpha\nbeta\n");
    temp.add_all_and_commit("base");

    temp.write("f.txt", "one\ntwo edited\n");
    temp.write("g.txt", "alpha\nbeta edited\n");

    let filtered = ENGINE
        .diff(
            &temp,
            &DiffSide::Head,
            &DiffSide::Worktree,
            Some(&["f.txt".to_string()]),
            false,
        )
        .expect("filtered diff");
    assert_eq!(filtered.len(), 1, "only the requested file");
    let all = ENGINE
        .diff(&temp, &DiffSide::Head, &DiffSide::Worktree, None, false)
        .expect("full diff");
    assert_same_file_diff(&filtered[0], find_by_path(&all, "f.txt"));
}

/// A requested-but-unchanged file yields nothing (no whole-repo scan, no
/// rename pass) while other files changed.
#[test]
fn unchanged_requested_file_returns_no_entries() {
    let temp = TempRepo::new("r7-unchanged");
    temp.write("touched.txt", "one\n");
    temp.write("requested.txt", "untouched\n");
    temp.add_all_and_commit("base");
    temp.write("touched.txt", "one edited\n");

    let files = ENGINE
        .diff(
            &temp,
            &DiffSide::Head,
            &DiffSide::Worktree,
            Some(&["requested.txt".to_string()]),
            false,
        )
        .expect("diff");
    assert!(files.is_empty(), "unchanged file: {:?}", files);
}

/// Rename detection survives the fast path: asked for by the old name AND
/// by the new name, the rename still carries its old_path.
#[test]
fn renamed_file_detected_by_old_and_new_name() {
    let temp = TempRepo::new("r7-rename");
    temp.write("a.txt", "one\ntwo\nthree\nfour\nfive\n");
    temp.add_all_and_commit("add a");
    let parent = temp.head_sha();

    temp.write("b.txt", "one\ntwo\nthree\nfour\nfive\n");
    std::fs::remove_file(temp.workdir().unwrap().join("a.txt")).expect("rm a");
    temp.stage("b.txt");
    temp.stage_removal("a.txt");
    temp.commit_tree("rename a to b");
    let head = temp.head_sha();

    for queried in ["a.txt", "b.txt"] {
        let files = ENGINE
            .diff(
                &temp,
                &DiffSide::Commit(parent.clone()),
                &DiffSide::Commit(head.clone()),
                Some(&[queried.to_string()]),
                false,
            )
            .expect("renamed diff");
        assert_eq!(files.len(), 1, "queried by {queried}");
        assert_eq!(files[0].path, "b.txt");
        assert_eq!(files[0].old_path.as_deref(), Some("a.txt"));
    }
}

/// Glob-like names match literally (no fnmatch): `[id].svelte` must not
/// act as a character class over `i.svelte`.
#[test]
fn glob_like_file_names_match_literally() {
    let temp = TempRepo::new("r7-glob-literal");
    temp.write("[id].svelte", "one\n");
    temp.write("i.svelte", "one\n");
    temp.add_all_and_commit("base");

    temp.write("[id].svelte", "one edited\n");
    temp.write("i.svelte", "one edited\n");

    let files = ENGINE
        .diff(
            &temp,
            &DiffSide::Head,
            &DiffSide::Worktree,
            Some(&["[id].svelte".to_string()]),
            false,
        )
        .expect("diff");
    assert_eq!(files.len(), 1, "literal match only: {:?}", files);
    assert_eq!(files[0].path, "[id].svelte");
}

// ----- perf: R6 — follow / path-filter Merkle short-circuit -----

/// A rename commit rejected by a date filter must still shift the followed
/// path to its historical name: follow runs ahead of the metadata filters,
/// so the original (older, date-passing) commit is found.
#[test]
fn log_follow_tracks_renames_even_when_the_rename_commit_is_date_filtered() {
    let temp = TempRepo::new("r6-follow-date");
    temp.write(
        "old.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
    );
    let c1 = commit_all_at_time(&temp, "add old", 1000);

    temp.write(
        "new.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
    );
    std::fs::remove_file(temp.workdir().unwrap().join("old.txt")).expect("rm old");
    temp.stage("new.txt");
    temp.stage_removal("old.txt");
    let c2 = commit_index_at_time(&temp, "rename old to new", 2000);

    temp.write(
        "new.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
    );
    temp.stage("new.txt");
    let c3 = commit_index_at_time(&temp, "edit new", 3000);

    // before_unix rejects the rename (2000) and the edit (3000) but passes
    // the base commit (1000) — only reachable if the shift happened while
    // filtering the rename commit.
    let follow = LogFilter {
        path: Some("new.txt".into()),
        follow: true,
        before_unix: Some(1500),
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&temp, &follow, 10, None).expect("follow log");
    assert_eq!(
        shas_of(&commits),
        [c1.as_str()],
        "rename commit date-filtered, base commit still found"
    );

    // Without the date bound the whole renamed history shows up (this walks
    // the short-circuit's rename fallback for the added/renamed-in case).
    let follow_all = LogFilter {
        path: Some("new.txt".into()),
        follow: true,
        ..Default::default()
    };
    let (commits, _) = ENGINE
        .log(&temp, &follow_all, 10, None)
        .expect("follow log");
    assert_eq!(shas_of(&commits), [c3.as_str(), c2.as_str(), c1.as_str()]);
}

/// The plain path filter (no follow) keeps its semantics through the
/// tree-lookup short-circuit: directory pathspecs match everything below,
/// glob pathspecs keep the fnmatch behavior.
#[test]
fn log_plain_path_filter_keeps_directory_and_glob_semantics() {
    let temp = TempRepo::new("r6-path-filter");
    temp.write("dir/a.txt", "one\n");
    temp.write("other.md", "x\n");
    temp.add_all_and_commit("c1 touches dir");
    let c1 = temp.head_sha();

    temp.write("dir/a.txt", "one edited\n");
    temp.write("dir/b.txt", "new\n");
    temp.add_all_and_commit("c2 touches dir again");
    let c2 = temp.head_sha();

    temp.write("other.md", "x edited\n");
    temp.add_all_and_commit("c3 touches other");
    let _c3 = temp.head_sha();

    // Directory pathspec (decided by the subtree OID comparison).
    let (by_dir, _) = ENGINE
        .log(
            &temp,
            &LogFilter {
                paths: Some(vec!["dir".into()]),
                ..Default::default()
            },
            10,
            None,
        )
        .expect("dir filter");
    assert_eq!(shas_of(&by_dir), [c2.as_str(), c1.as_str()], "dir/ only");

    // Glob pathspec (falls back to the pathspec diff).
    let (by_glob, _) = ENGINE
        .log(
            &temp,
            &LogFilter {
                paths: Some(vec!["*.txt".into()]),
                ..Default::default()
            },
            10,
            None,
        )
        .expect("glob filter");
    assert_eq!(shas_of(&by_glob), [c2.as_str(), c1.as_str()], "*.txt only");

    // A path the walk never touched yields nothing.
    let (by_missing, _) = ENGINE
        .log(
            &temp,
            &LogFilter {
                paths: Some(vec!["nope.txt".into()]),
                ..Default::default()
            },
            10,
            None,
        )
        .expect("missing filter");
    assert!(by_missing.is_empty());
}

// ----- perf: R10 — cheapest-first filters, unified pickaxe -----

/// `-S` + `-G` stay intersected (git requires both), and stacking a date
/// filter on top is conjunctive: the same result set as intersecting the
/// standalone results.
#[test]
fn pickaxe_s_and_g_stay_intersected_under_date_filters() {
    let temp = TempRepo::new("r10-sg-date");
    temp.write("f.txt", "one\n");
    temp.add_all_and_commit("c1 base");
    temp.write("f.txt", "one\nalpha NEEDLE\n");
    let c2 = commit_all_at_time(&temp, "c2 add alpha NEEDLE", 2000);
    temp.write("g.txt", "NEEDLE only\n");
    commit_all_at_time(&temp, "c3 other file", 3000);

    let sg = LogFilter {
        pickaxe: Some("NEEDLE".into()),
        pickaxe_regex: Some("alpha".into()),
        ..Default::default()
    };
    let (commits, _) = ENGINE.log(&temp, &sg, 10, None).expect("S+G");
    assert_eq!(shas_of(&commits), [c2.as_str()], "c3's patch has no alpha");

    // Date bound that keeps c2: unchanged result (conjunctive).
    let sg_before = LogFilter {
        before_unix: Some(2500),
        ..sg.clone()
    };
    let (commits, _) = ENGINE.log(&temp, &sg_before, 10, None).expect("S+G before");
    assert_eq!(shas_of(&commits), [c2.as_str()]);

    // Date bound that rejects c2: empty (the metadata filter runs first).
    let sg_after = LogFilter {
        after_unix: Some(2500),
        ..sg.clone()
    };
    let (commits, _) = ENGINE.log(&temp, &sg_after, 10, None).expect("S+G after");
    assert!(commits.is_empty(), "c2 date-filtered, c3 fails -G");
}

// ----- perf: R16 — ODB header size checks -----

/// The index-side blob read checks the ODB header size before materializing
/// the blob (the Head side is covered by `blob_refuses_oversized_files`).
#[test]
fn blob_index_side_refuses_oversized_blob() {
    let oversized = READ_FILE_MAX_BYTES + 1;
    let temp = TempRepo::new("r16-index-cap");
    temp.write("small.txt", "x\n");
    temp.add_all_and_commit("base");
    let big = temp.repo.workdir().unwrap().join("big.bin");
    std::fs::write(&big, vec![b'x'; oversized as usize]).expect("write big file");
    temp.stage("big.bin"); // staged but uncommitted → Index side

    let err = ENGINE
        .blob(&temp.repo, &DiffSide::Index, "big.bin")
        .expect_err("oversized index blob must fail");
    assert!(err.to_string().contains("read limit"), "{err}");
}

// ----- perf: R9 — refs served from the ref snapshot -----

/// The cached ref snapshot must keep `refs()` results identical to a peel
/// per reference: annotated tags peel to their commit, chained symbolic
/// refs resolve to the final target.
#[test]
fn refs_resolves_annotated_and_symbolic_refs_like_a_peel() {
    let temp = TempRepo::new("r9-refs");
    temp.write("a.txt", "one\n");
    temp.add_all_and_commit("c1");
    let sha = temp.head_sha();
    let branch = temp
        .repo
        .head()
        .expect("head")
        .shorthand()
        .expect("branch name")
        .to_string();

    // Annotated tag on the tip.
    let oid = git2::Oid::from_str(&sha).expect("oid");
    let obj = temp.repo.find_object(oid, None).expect("object");
    let tagger = git2::Signature::now("Tagger", "tag@test.local").expect("tagger");
    temp.repo
        .tag("v1", &obj, &tagger, "release", true)
        .expect("annotated tag");

    // Chained symbolic ref: origin/HEAD -> the branch.
    temp.repo
        .reference_symbolic(
            "refs/remotes/origin/HEAD",
            format!("refs/heads/{branch}").as_str(),
            true,
            "set origin/HEAD",
        )
        .expect("symbolic ref");

    let refs = ENGINE.refs(&temp.repo).expect("refs");
    let get = |name: &str| {
        refs.iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("ref {name} missing from {refs:?}"))
            .1
            .clone()
    };
    assert_eq!(get(&branch), sha);
    assert_eq!(get("v1"), sha, "annotated tag peels to the commit");
    assert_eq!(get("origin/HEAD"), sha, "chained symbolic ref resolves");
}
