//! Diffs, blame, and raw file/blob reads.
//!
//! `repo_diff_stream` pushes pages of [`DIFF_PAGE_SIZE`] files over a
//! `tauri::ipc::Channel`; large diffs stream instead of materializing
//! whole-hunk JSON up front. `repo_read_file` / `repo_blob` ship raw bytes
//! as `tauri::ipc::Response` ArrayBuffers (the conflict editor and image
//! diffs), both bounded by [`READ_FILE_MAX_BYTES`] — the cap the blame
//! engine shares. `repo_blob_info` names a blob's kind/MIME/size from a
//! bounded head read and `repo_read_range` pages bytes for the hex
//! fallback preview (ADR 0020).

use std::path::Path;
use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::State;

use crate::engine::git_engine::{EngineError, GitEngine};
use crate::engine::pushed;
use crate::engine::types::{
    BlameLine, BlameQuery, BlobInfo, DiffQuery, DiffRenderOptions, DiffSide, FileDiff,
    RemoteContains, RepoId,
};
use crate::repo::{RepoHandle, RepoManager, StreamHandle, StreamKind};

use super::{engine_err, enqueue_read, enqueue_remote_read, finish_op, get_handle};

/// Files per `repo_diff_stream` page.
const DIFF_PAGE_SIZE: usize = 50;

/// Blame one file. `query` carries the full option surface
/// ([`BlameQuery`]); the legacy standalone `from` argument is kept for
/// backward compatibility — `query.from` wins when both arrive.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_blame(
    repo_id: RepoId,
    path: String,
    from: Option<String>,
    query: Option<BlameQuery>,
    state: State<'_, RepoManager>,
) -> Result<Vec<BlameLine>, String> {
    let handle = get_handle(&state, &repo_id)?;
    // Legacy `from` merges into the query; an explicit query wins.
    let mut blame = query.unwrap_or_default();
    if blame.from.is_none() {
        blame.from = from;
    }
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "blame",
            move |git, _ws| git.blame(&path, &blame),
        ))
        .await;
    }
    let engine = handle.engine();
    let git_dir = handle.git_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Fresh read-only handle off the single read-lane worker so heavy
        // blame walks never head-of-line block status/diff reads or hold
        // `handle.repo.lock()`.
        let repo = git2::Repository::open(&git_dir)
            .map_err(EngineError::from)
            .map_err(engine_err)?;
        engine.blame(&repo, &path, &blame).map_err(engine_err)
    })
    .await
    .map_err(|e| format!("repo_blame task failed: {e}"))?
}

/// One-shot diff for small/medium changes; large diffs use
/// [`repo_diff_stream`].
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_diff(
    repo_id: RepoId,
    old: DiffSide,
    new: DiffSide,
    query: Option<DiffQuery>,
    state: State<'_, RepoManager>,
) -> Result<Vec<FileDiff>, String> {
    let handle = get_handle(&state, &repo_id)?;
    let (paths, render) = diff_query_parts(query);
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "diff",
            move |git, _ws| git.diff(&old, &new, paths.as_deref(), render),
        ))
        .await;
    }
    let engine = handle.engine();
    let repo = handle.repo()?;
    finish_op(enqueue_read(&handle, &repo, "diff", move |_ctx, repo| {
        engine.diff_with_options(repo, &old, &new, paths.as_deref(), render)
    }))
    .await
}

/// Split a diff query into the engine-shaped parts: `None`/empty paths is
/// "all paths", and the render options resolve the whitespace mode (explicit
/// `whitespace` wins over the legacy bool, tasks 1.8/1.9) plus the hunk
/// context (`None` = engine default).
fn diff_query_parts(query: Option<DiffQuery>) -> (Option<Vec<String>>, DiffRenderOptions) {
    match query {
        Some(q) => {
            let render = q.render_options();
            (
                if q.paths.is_empty() {
                    None
                } else {
                    Some(q.paths)
                },
                render,
            )
        }
        None => (None, DiffRenderOptions::default()),
    }
}

/// Stream a diff in pages of [`DIFF_PAGE_SIZE`] files over `on_page`.
/// Carries a per-consumer stream slot (see [`repo_log_stream`]); stops
/// early when the channel send fails (client gone) or the stream is
/// cancelled (a new request for the same repo+kind+consumer).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_diff_stream(
    repo_id: RepoId,
    old: DiffSide,
    new: DiffSide,
    query: Option<DiffQuery>,
    consumer_id: Option<String>,
    on_page: Channel<Vec<FileDiff>>,
    state: State<'_, RepoManager>,
) -> Result<(), String> {
    let handle = get_handle(&state, &repo_id)?;
    let (paths, render) = diff_query_parts(query);
    let token = handle.begin_stream(StreamKind::Diff, consumer_id.as_deref());
    if let Some(remote) = handle.remote() {
        // The remote engine returns the complete diff in one shot: one
        // queued read, then page it out exactly like the local result.
        let diffs = finish_op(enqueue_remote_read(
            &handle,
            remote,
            "diff",
            move |git, _ws| git.diff(&old, &new, paths.as_deref(), render),
        ))
        .await?;
        for page in chunk_vec(diffs, DIFF_PAGE_SIZE) {
            if token.is_cancelled() || handle.is_closed() {
                return Ok(());
            }
            if on_page.send(page).is_err() {
                break; // client dropped the channel
            }
        }
        return Ok(());
    }
    let engine = handle.engine();
    let git_dir = handle.git_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        stream_diff_local(
            &handle,
            &*engine,
            &git_dir,
            &old,
            &new,
            paths.as_deref(),
            render,
            on_page,
            &token,
        )
    })
    .await
    .map_err(|e| format!("diff task failed: {e}"))??;
    Ok(())
}

/// Explicitly cancel the in-flight diff stream for one consumer slot
/// (`repo+diff+consumer_id`; omitted consumer → "default", matching
/// [`repo_diff_stream`]). The stream thread checks its token per page and
/// stops building patches promptly; a client that simply navigates away
/// (without starting a replacement stream) relies on this to free the
/// backend work. Best-effort: cheap (one slot-map lock + an atomic store),
/// so it runs inline off the repo mutex. Returns `true` when a stream slot
/// existed and was cancelled.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_diff_stream_cancel(
    repo_id: RepoId,
    consumer_id: Option<String>,
    state: State<'_, RepoManager>,
) -> Result<bool, String> {
    let handle = get_handle(&state, &repo_id)?;
    Ok(handle.cancel_stream(StreamKind::Diff, consumer_id.as_deref()))
}

/// Local diff-stream body on a dedicated read-only `git2::Repository` opened
/// from `git_dir` so streaming large diffs never holds `handle.repo.lock()`
/// across patch construction or `on_page.send(...)`.
#[allow(clippy::too_many_arguments)]
fn stream_diff_local(
    handle: &Arc<RepoHandle>,
    engine: &dyn GitEngine,
    git_dir: &Path,
    old: &DiffSide,
    new: &DiffSide,
    paths: Option<&[String]>,
    render: DiffRenderOptions,
    on_page: Channel<Vec<FileDiff>>,
    token: &Arc<StreamHandle>,
) -> Result<(), String> {
    if token.is_cancelled() || handle.is_closed() {
        return Ok(());
    }
    let repo = git2::Repository::open(git_dir)
        .map_err(EngineError::from)
        .map_err(engine_err)?;
    // Page while patches build: the first page ships after DIFF_PAGE_SIZE
    // files instead of after the whole diff (every hunk, every line) is
    // materialized; a client that leaves mid-stream also stops paying for the
    // rest.
    let mut page: Vec<FileDiff> = Vec::with_capacity(DIFF_PAGE_SIZE);
    let mut cancelled = false;
    engine
        .diff_stream_with_options(&repo, old, new, paths, render, &mut |file| {
            // Per-page cancel check (same rule as the log walk): a
            // superseded/closed stream stops building patches.
            if token.is_cancelled() || handle.is_closed() {
                cancelled = true;
                return false;
            }
            page.push(file);
            if page.len() < DIFF_PAGE_SIZE {
                return true;
            }
            // Full page: ship it; a failed send = client gone.
            on_page.send(std::mem::take(&mut page)).is_ok()
        })
        .map_err(engine_err)?;
    if cancelled {
        return Ok(());
    }
    if !page.is_empty() {
        let _ = on_page.send(page);
    }
    Ok(())
}

/// Merge base of two commitishes — the three-dot compare's `A...B` anchor.
/// `None` for unrelated histories (`git merge-base` exits 1 there) or a
/// criss-cross criss: the first of several bases is reported (the compare
/// only anchors one side; see `GitEngine::merge_base`).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_merge_base(
    repo_id: RepoId,
    a: String,
    b: String,
    state: State<'_, RepoManager>,
) -> Result<Option<String>, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "diff",
            move |git, _ws| git.merge_base(&a, &b),
        ))
        .await;
    }
    let engine = handle.engine();
    let repo = handle.repo()?;
    finish_op(enqueue_read(&handle, &repo, "diff", move |_ctx, repo| {
        engine.merge_base(repo, &a, &b)
    }))
    .await
}

/// Per sha, the remotes whose remote-tracking refs can reach it
/// (`git branch -r --contains` semantics; `engine/pushed.rs`). Drives the
/// reset dialog's pushed-commit awareness: a reset never removes commits a
/// remote holds, so the UI needs to know which ones are safe to assume
/// gone. Rows come back in request order; `unknown: true` marks an
/// incomplete check (walk cap, missing object, failed lane command) that
/// the UI must treat as "assume pushed". At most 64 shas per call.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_remote_contains(
    repo_id: RepoId,
    shas: Vec<String>,
    state: State<'_, RepoManager>,
) -> Result<Vec<RemoteContains>, String> {
    if shas.len() > pushed::MAX_SHAS {
        return Err(format!(
            "at most {} shas per remote-contains request (got {})",
            pushed::MAX_SHAS,
            shas.len()
        ));
    }
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "diff",
            move |git, _ws| git.remote_contains(&shas),
        ))
        .await;
    }
    let repo = handle.repo()?;
    finish_op(enqueue_read(&handle, &repo, "diff", move |_ctx, repo| {
        pushed::remote_contains(repo, &shas)
    }))
    .await
}

/// Split `items` into consecutive chunks of at most `size` (the last may be
/// smaller); empty input yields no pages.
pub fn chunk_vec<T>(items: Vec<T>, size: usize) -> Vec<Vec<T>> {
    assert!(size > 0, "chunk size must be positive");
    let mut pages: Vec<Vec<T>> = Vec::new();
    for item in items {
        match pages.last_mut() {
            Some(page) if page.len() < size => page.push(item),
            _ => pages.push(vec![item]),
        }
    }
    pages
}

// ---------------------------------------------------------------------------
// M3 E1: conflict editor file access
// ---------------------------------------------------------------------------

/// Raw bytes of one workdir file (`path` workdir-relative). Backs the
/// conflict editor: conflicted paths carry marker previews in the workdir
/// (see `engine::merge`) and no other command returns raw file content.
/// A path that escapes the workdir (`..` components, absolute or
/// drive-prefixed forms) or is not a regular file rejects; a file that does
/// not exist resolves to an empty vec (the editor treats that as "no
/// marker preview written yet"). Workdir reads need no engine call, so the
/// repo mutex is not taken.
///
/// Returns a raw IPC response (`tauri::ipc::Response`): the webview receives
/// an `ArrayBuffer` instead of a JSON number array — a 2 MB file used to
/// serialize as ~8 MB of JSON and a 2M-element JS array (~16 MB heap).
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_read_file(
    repo_id: RepoId,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<tauri::ipc::Response, String> {
    let handle = get_handle(&state, &repo_id)?;
    let content = if let Some(remote) = handle.remote() {
        // Remote repos read the workdir over SFTP through the workspace
        // (no engine call needed locally, none needed remotely either).
        finish_op(enqueue_remote_read(
            &handle,
            remote,
            "read_file",
            move |_git, ws| {
                // Missing file → empty content (documented "no preview
                // written"), mirroring the local fs path.
                if !ws.exists(&path)? {
                    return Ok(Vec::new());
                }
                ws.read_file(&path)
            },
        ))
        .await?
    } else {
        let root = handle.root.clone();
        tauri::async_runtime::spawn_blocking(move || read_workdir_file(&root, &path))
            .await
            .map_err(|e| format!("read_file task failed: {e}"))??
    };
    Ok(tauri::ipc::Response::new(content))
}

/// Largest file `repo_read_file` will ship over IPC. Anything bigger fails
/// with a clear error instead of freezing the bridge (and the editor) on
/// a multi-GB read; real source files are orders of magnitude smaller.
/// One preview cap for every lane (ADR 0020), defined by the classifier's
/// module; shared with the blame engine, which materializes the same file
/// (see `engine::libgit2::blame`).
pub(crate) const READ_FILE_MAX_BYTES: u64 = crate::filekind::PREVIEW_MAX_BYTES;

/// Synchronous body of [`repo_read_file`]: the shared guarded read
/// (`workspace::read_file_impl`), with a missing file as empty content.
fn read_workdir_file(root: &Path, path: &str) -> Result<Vec<u8>, String> {
    crate::workspace::read_file_impl(root, path, READ_FILE_MAX_BYTES).map(Option::unwrap_or_default)
}

/// Raw bytes of one blob at `path` on diff `side` (`repo_blob`): image
/// diffs need both sides of commit-to-commit comparisons, and only the
/// worktree side lives on disk (`repo_read_file`). Missing paths,
/// traversal/absolute paths, and blobs above [`READ_FILE_MAX_BYTES`] all
/// reject — the FE renders the "unavailable" placeholder for them. Unlike
/// [`repo_read_file`] there is no missing-file fallback: a side without
/// the path (a deleted file's new side) IS the placeholder case.
///
/// Returns a raw IPC response (`tauri::ipc::Response`) like
/// [`repo_read_file`] — bytes ship as an `ArrayBuffer`, never a JSON
/// number array.
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_blob(
    repo_id: RepoId,
    side: DiffSide,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<tauri::ipc::Response, String> {
    let handle = get_handle(&state, &repo_id)?;
    let content = if let Some(remote) = handle.remote() {
        finish_op(enqueue_remote_read(
            &handle,
            remote,
            "blob",
            move |git, ws| {
                // Worktree blobs are device files: the workspace's SFTP
                // reader (missing file → error, the placeholder case).
                if matches!(side, DiffSide::Worktree) {
                    ws.read_file(&path)
                } else {
                    git.blob(&side, &path)
                }
            },
        ))
        .await?
    } else {
        let engine = handle.engine();
        let repo = handle.repo()?;
        finish_op(enqueue_read(&handle, &repo, "blob", move |_ctx, repo| {
            engine.blob(repo, &side, &path)
        }))
        .await?
    };
    Ok(tauri::ipc::Response::new(content))
}

/// Kind, MIME and size of the blob at `path` on diff `side`
/// (`repo_blob_info`, ADR 0020): a bounded head read, cheap for any file
/// size, and how a diff host learns which renderer a file needs when it
/// is expanded. Rejects like [`repo_blob`] for missing paths and
/// traversal/absolute paths; a submodule entry rejects as "not a file".
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_blob_info(
    repo_id: RepoId,
    side: DiffSide,
    path: String,
    state: State<'_, RepoManager>,
) -> Result<BlobInfo, String> {
    let handle = get_handle(&state, &repo_id)?;
    if let Some(remote) = handle.remote() {
        return finish_op(enqueue_remote_read(
            &handle,
            remote,
            "blob_info",
            move |git, ws| {
                if matches!(side, DiffSide::Worktree) {
                    ws.blob_info(&path)
                } else {
                    git.blob_info(&side, &path)
                }
            },
        ))
        .await;
    }
    let engine = handle.engine();
    let repo = handle.repo()?;
    finish_op(enqueue_read(
        &handle,
        &repo,
        "blob_info",
        move |_ctx, repo| engine.blob_info(repo, &side, &path),
    ))
    .await
}

/// At most `length` bytes of the blob at `path` on diff `side` starting
/// at `offset` (`repo_read_range`, ADR 0020): the bounded probe behind
/// the hex fallback preview's first page and its "Load more" steps, and
/// the chunk a whole-file read is assembled from on the Host-daemon lane.
/// One call returns at most `READ_RANGE_MAX_BYTES`; an offset at or past
/// the end yields empty bytes. A file-backed side (the worktree) pages
/// through a file of any size; a blob stored in the object database has
/// no partial read on the local engine, so one over the preview cap
/// rejects like [`repo_blob`]. Returns a raw IPC response (`ArrayBuffer`)
/// like [`repo_read_file`].
#[tauri::command(rename_all = "snake_case")]
pub async fn repo_read_range(
    repo_id: RepoId,
    side: DiffSide,
    path: String,
    offset: u64,
    length: usize,
    state: State<'_, RepoManager>,
) -> Result<tauri::ipc::Response, String> {
    let handle = get_handle(&state, &repo_id)?;
    let content = if let Some(remote) = handle.remote() {
        finish_op(enqueue_remote_read(
            &handle,
            remote,
            "read_range",
            move |git, ws| {
                if matches!(side, DiffSide::Worktree) {
                    ws.read_range(&path, offset, length)
                } else {
                    git.blob_range(&side, &path, offset, length)
                }
            },
        ))
        .await?
    } else {
        let engine = handle.engine();
        let repo = handle.repo()?;
        finish_op(enqueue_read(
            &handle,
            &repo,
            "read_range",
            move |_ctx, repo| engine.blob_range(repo, &side, &path, offset, length),
        ))
        .await?
    };
    Ok(tauri::ipc::Response::new(content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_vec_splits_into_pages() {
        let items: Vec<u32> = (0..120).collect();
        let pages = chunk_vec(items, 50);
        assert_eq!(pages.len(), 3);
        assert_eq!(
            [pages[0].len(), pages[1].len(), pages[2].len()],
            [50, 50, 20]
        );
        assert_eq!(pages[2][0], 100);
        let flat: Vec<u32> = pages.into_iter().flatten().collect();
        assert_eq!(flat, (0..120).collect::<Vec<u32>>());
    }

    #[test]
    fn chunk_vec_exact_multiple_and_empty() {
        assert!(chunk_vec(Vec::<u8>::new(), 50).is_empty());
        let pages = chunk_vec(vec![1u8; 50], 50);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].len(), 50);
    }

    #[test]
    fn stream_diff_local_runs_without_holding_shared_repo_lock_and_respects_cancel() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-diff-stream-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        {
            let sig = git2::Signature::now("t", "t@example.test").unwrap();
            std::fs::write(dir.join("a.txt"), "one\n").unwrap();
            let mut idx = repo.index().unwrap();
            idx.add_path(Path::new("a.txt")).unwrap();
            idx.write().unwrap();
            let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        drop(repo);

        let manager = RepoManager::new();
        let info = manager.open_unwatched(&dir).unwrap();
        let handle = manager.get(&info.repo_id).unwrap();
        let engine = handle.engine();
        let shared = handle.repo().expect("local repo");

        // Hold the shared repo mutex across the entire diff stream — opening a
        // dedicated read-only Repository must never block on it.
        let _held = shared.lock();
        let pages: Arc<parking_lot::Mutex<Vec<Vec<FileDiff>>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = pages.clone();
        let channel = Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                let page: Vec<FileDiff> = serde_json::from_str(&json).unwrap();
                sink.lock().push(page);
            }
            Ok(())
        });
        let token = handle.begin_stream(StreamKind::Diff, None);
        stream_diff_local(
            &handle,
            &*engine,
            &handle.git_dir,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            DiffRenderOptions::default(),
            channel,
            &token,
        )
        .expect("diff stream succeeds while shared repo lock is held");
        let received = pages.lock();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].len(), 1);
        assert_eq!(received[0][0].path, "a.txt");
        drop(received);

        // Cancelled token stops immediately without emitting pages.
        let pages2: Arc<parking_lot::Mutex<Vec<Vec<FileDiff>>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink2 = pages2.clone();
        let channel2 = Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                let page: Vec<FileDiff> = serde_json::from_str(&json).unwrap();
                sink2.lock().push(page);
            }
            Ok(())
        });
        let cancelled_token = handle.begin_stream(StreamKind::Diff, None);
        cancelled_token.cancel();
        stream_diff_local(
            &handle,
            &*engine,
            &handle.git_dir,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            DiffRenderOptions::default(),
            channel2,
            &cancelled_token,
        )
        .expect("cancelled stream exits cleanly");
        assert!(pages2.lock().is_empty());

        drop(_held);
        manager.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_stream_cancel_cancels_only_the_named_consumer_slot() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-diff-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        {
            let sig = git2::Signature::now("t", "t@example.test").unwrap();
            std::fs::write(dir.join("a.txt"), "one\n").unwrap();
            let mut idx = repo.index().unwrap();
            idx.add_path(Path::new("a.txt")).unwrap();
            idx.write().unwrap();
            let tree = repo.find_tree(idx.write_tree().unwrap()).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        drop(repo);

        let manager = RepoManager::new();
        let info = manager.open_unwatched(&dir).unwrap();
        let handle = manager.get(&info.repo_id).unwrap();

        let workspace = handle.begin_stream(StreamKind::Diff, Some("repo-diff"));
        let popout = handle.begin_stream(StreamKind::Diff, Some("popout-diff"));
        let default = handle.begin_stream(StreamKind::Diff, None);

        // Cancelling one consumer leaves the other consumers (and the
        // "default" slot) running.
        assert!(handle.cancel_stream(StreamKind::Diff, Some("repo-diff")));
        assert!(workspace.is_cancelled());
        assert!(!popout.is_cancelled());
        assert!(!default.is_cancelled());

        // The slot is gone: a second cancel reports nothing cancelled.
        assert!(!handle.cancel_stream(StreamKind::Diff, Some("repo-diff")));

        // Kinds are independent maps: no log stream exists for this consumer.
        assert!(!handle.cancel_stream(StreamKind::Log, Some("popout-diff")));
        assert!(!popout.is_cancelled());

        // Omitted consumer targets the "default" slot (same defaulting as
        // `begin_stream` / `repo_diff_stream`).
        assert!(handle.cancel_stream(StreamKind::Diff, None));
        assert!(default.is_cancelled());
        assert!(!popout.is_cancelled());

        // Explicit cancel stops patch building: a stream whose token was
        // cancelled via the slot emits no pages and exits cleanly.
        let engine = handle.engine();
        let pages: Arc<parking_lot::Mutex<Vec<Vec<FileDiff>>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = pages.clone();
        let channel = Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                let page: Vec<FileDiff> = serde_json::from_str(&json).unwrap();
                sink.lock().push(page);
            }
            Ok(())
        });
        let token = handle.begin_stream(StreamKind::Diff, Some("repo-diff"));
        assert!(handle.cancel_stream(StreamKind::Diff, Some("repo-diff")));
        assert!(token.is_cancelled());
        stream_diff_local(
            &handle,
            &*engine,
            &handle.git_dir,
            &DiffSide::Index,
            &DiffSide::Worktree,
            None,
            DiffRenderOptions::default(),
            channel,
            &token,
        )
        .expect("explicitly cancelled stream exits cleanly");
        assert!(pages.lock().is_empty());

        manager.close(&info.repo_id);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
