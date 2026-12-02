//! M12 lane B: commit signature detection (in-process via libgit2) and
//! verification via the git CLI.
//!
//! Signature presence and kind (`gpgsig` / `gpgsig-sha256`) are extracted
//! directly from the ODB via `Repository::extract_signature` with zero
//! process spawns. Signed commits are verified with `git verify-commit --raw`
//! — the same gpg/ssh-agent plumbing the terminal uses, honoring
//! `gpg.ssh.allowedSignersFile` for SSH signatures. The contract lives in
//! [`super::git_engine::GitEngineM12`].
//!
//! WIRING NOTE (M2-lane convention): the crate's single
//! `impl GitEngineM12 for Libgit2Engine` lives in trash.rs (Rust coherence);
//! its `commit_signature` forwards to [`Libgit2Engine::commit_signature_impl`]
//! here.

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;

use git2::{ErrorCode, Oid, Repository};

use super::git_engine::{EngineError, EngineResult};
use super::libgit2::Libgit2Engine;
use super::types::{CommitSignature, SignatureKind};

/// Commit metadata extracted under `repo.lock()` so `git verify-commit --raw`
/// can execute off-lock on a blocking thread.
pub(crate) struct CommitSignaturePrep {
    pub(crate) sha_hex: String,
    pub(crate) kind: Option<SignatureKind>,
    pub(crate) workdir: PathBuf,
}

/// Resolve `sha` to a commit and inspect its signature header in-process via
/// `Repository::extract_signature` (zero subprocesses).
pub(crate) fn prepare_commit_signature(
    repo: &Repository,
    sha: &str,
) -> EngineResult<CommitSignaturePrep> {
    // Resolve first so callers get the engine's usual Invalid-ref error
    // (and we verify against the full 40-char sha, not user input).
    let commit = repo
        .revparse_single(sha)
        .map_err(|e| EngineError::Invalid(format!("cannot resolve `{sha}`: {e}")))?
        .peel_to_commit()
        .map_err(|e| EngineError::Invalid(format!("`{sha}` is not a commit: {e}")))?;
    let oid = commit.id();
    let kind = extract_signature_kind(repo, oid)?;
    let workdir = workdir(repo)
        .unwrap_or_else(|_| Path::new("."))
        .to_path_buf();
    Ok(CommitSignaturePrep {
        sha_hex: oid.to_string(),
        kind,
        workdir,
    })
}

/// Finish verification of a prepared commit without touching `Repository`.
/// Unsigned commits return immediately; signed commits run
/// `git verify-commit --raw <sha_hex>`.
pub(crate) fn verify_prepared_signature(prep: &CommitSignaturePrep) -> CommitSignature {
    let Some(kind) = prep.kind else {
        return CommitSignature {
            signed: false,
            kind: None,
            valid: None,
            detail: "unsigned".into(),
        };
    };

    // Signed: `verify-commit --raw` speaks for gpg and ssh alike.
    let (ok, output) = run_git_captured(
        &prep.workdir,
        &[
            "verify-commit".to_string(),
            "--raw".to_string(),
            prep.sha_hex.clone(),
        ],
    );
    if ok {
        return CommitSignature {
            signed: true,
            kind: Some(kind),
            valid: Some(true),
            detail: output.trim().to_string(),
        };
    }
    // Nonzero exit: either a genuinely bad signature or "we lack the
    // material to check" (no public key / no allowed_signers entry). The
    // latter must NOT read as tampering — the user may just need to
    // import a key — so it maps to valid: None.
    if let Some(reason) = not_verifiable_reason(&output) {
        return CommitSignature {
            signed: true,
            kind: Some(kind),
            valid: None,
            detail: reason,
        };
    }
    CommitSignature {
        signed: true,
        kind: Some(kind),
        valid: Some(false),
        detail: output.trim().to_string(),
    }
}

impl Libgit2Engine {
    /// Verification status of one commit's signature. Three outcomes for a
    /// signed commit: valid (`Some(true)`), bad (`Some(false)`), or "signed
    /// but not verifiable here" (`None` — missing key / no allowed_signers).
    /// Unsigned commits report `signed: false` and never touch the CLI
    /// verifier.
    pub(crate) fn commit_signature_impl(
        &self,
        repo: &Repository,
        sha: &str,
    ) -> EngineResult<CommitSignature> {
        let prep = prepare_commit_signature(repo, sha)?;
        Ok(verify_prepared_signature(&prep))
    }
}

/// Classify an extracted signature buffer (raw ODB bytes, safe with non-UTF-8
/// commit headers): SSH signatures carry the `SSH SIGNATURE` armor banner;
/// everything else (`PGP SIGNATURE` / `gpgsig-sha256`) is OpenPGP.
fn classify_signature_bytes(sig: &[u8]) -> SignatureKind {
    const SSH_MARKER: &[u8] = b"SSH SIGNATURE";
    if sig.windows(SSH_MARKER.len()).any(|w| w == SSH_MARKER) {
        SignatureKind::Ssh
    } else {
        SignatureKind::Gpg
    }
}

/// Inspect `gpgsig` and `gpgsig-sha256` directly from libgit2's ODB.
fn extract_signature_kind(repo: &Repository, oid: Oid) -> EngineResult<Option<SignatureKind>> {
    for field in [None, Some("gpgsig-sha256")] {
        match repo.extract_signature(&oid, field) {
            Ok((sig, _signed_data)) => return Ok(Some(classify_signature_bytes(sig.as_ref()))),
            Err(err) if err.code() == ErrorCode::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

/// Substrings in a failed `verify-commit` output that mean "cannot check",
/// not "bad". Returns the matching trimmed lines (the tooltip detail).
fn not_verifiable_reason(output: &str) -> Option<String> {
    const MARKERS: [&str; 4] = [
        "No public key",
        "can't check signature: No public key",
        "gpg.ssh.allowedSignersFile",
        "allowed_signers",
    ];
    let mut hits = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if MARKERS.iter().any(|m| trimmed.contains(m)) {
            hits.push(trimmed.to_string());
        }
    }
    if hits.is_empty() {
        None
    } else {
        Some(hits.join("\n"))
    }
}

/// Workdir to run git in (a bare repo still works — git discovers the
/// object store from its gitdir).
fn workdir(repo: &Repository) -> EngineResult<&Path> {
    repo.workdir()
        .or_else(|| repo.path().parent())
        .ok_or_else(|| EngineError::Invalid("repository has no readable path".into()))
}

/// Spawn variant that keeps both streams and the exit status: signature
/// verification FAILS on purpose all the time (that is its data).
fn run_git_captured(cwd: &Path, args: &[String]) -> (bool, String) {
    let mut cmd = crate::process::command("git");
    cmd.current_dir(cwd);
    cmd.args(args);
    crate::cli::apply_sanitized_env(&mut cmd);
    match cmd.output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&stderr);
            }
            (out.status.success(), text)
        }
        Err(err) => (false, format!("failed to spawn git: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use git2::{Repository, RepositoryInitOptions};

    use super::*;
    use crate::engine::git_engine::GitEngineM12;

    static ENGINE: Libgit2Engine = Libgit2Engine::new();

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("mygitui-signing-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let dir = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let _ = std::fs::remove_dir_all(dir);
            });
        }
    }

    fn init_repo(name: &str) -> (Repository, TempDir) {
        let dir = TempDir::new(name);
        let mut opts = RepositoryInitOptions::new();
        opts.bare(false).initial_head("main");
        let repo = Repository::init_opts(dir.path(), &opts).expect("init temp repo");
        repo.config()
            .and_then(|mut c| {
                c.set_str("user.name", "Signing Test")?;
                c.set_str("user.email", "signing@test.local")?;
                c.set_bool("core.autocrlf", false)?;
                c.set_bool("commit.gpgsign", false)
            })
            .expect("configure identity");
        (repo, dir)
    }

    /// One `git <args>` with the sanitized env; returns (ok, stdout+stderr).
    fn git(dir: &Path, args: &[&str]) -> (bool, String) {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut cmd = Command::new("git");
        cmd.current_dir(dir).args(&owned);
        crate::cli::apply_sanitized_env(&mut cmd);
        match cmd.output() {
            Ok(out) => {
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                (out.status.success(), text)
            }
            Err(err) => (false, format!("failed to spawn git: {err}")),
        }
    }

    fn head_sha(repo: &Repository) -> String {
        repo.head()
            .expect("head")
            .peel_to_commit()
            .expect("commit")
            .id()
            .to_string()
    }

    // ---- pure signature classification -----------------------------------

    #[test]
    fn classify_signature_bytes_reads_armor_markers() {
        let gpg =
            b"-----BEGIN PGP SIGNATURE-----\niQEcBAABCgAG\n=abcd\n-----END PGP SIGNATURE-----\n";
        assert_eq!(classify_signature_bytes(gpg), SignatureKind::Gpg);

        let ssh = b"-----BEGIN SSH SIGNATURE-----\nb25zaG90\n-----END SSH SIGNATURE-----\n";
        assert_eq!(classify_signature_bytes(ssh), SignatureKind::Ssh);

        // Non-UTF-8 raw ODB bytes still classify safely without panicking.
        let raw_ssh = b"\xff\xfe-----BEGIN SSH SIGNATURE-----\n\x80";
        assert_eq!(classify_signature_bytes(raw_ssh), SignatureKind::Ssh);
        let raw_gpg = b"\xff\xfe-----BEGIN PGP SIGNATURE-----\n\x80";
        assert_eq!(classify_signature_bytes(raw_gpg), SignatureKind::Gpg);
    }

    #[test]
    fn not_verifiable_reason_matches_tool_wording() {
        // Missing GPG key: not verifiable, and NOT a bad signature.
        let out = "gpg: can't check signature: No public key\nerror: could not verify the tag 'x'";
        let reason = not_verifiable_reason(out).expect("no public key is not-verifiable");
        assert!(reason.contains("No public key"), "{reason}");
        // SSH without allowed_signers: same class.
        let out = "error: gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification";
        assert!(not_verifiable_reason(out).is_some());
        // Anything else (BAD signature) must NOT be downgraded to
        // not-verifiable.
        assert_eq!(
            not_verifiable_reason("gpg: BAD signature from Tester"),
            None
        );
        assert_eq!(not_verifiable_reason(""), None);
    }

    // ---- end-to-end through the engine ------------------------------------

    #[test]
    fn unsigned_commit_reports_unsigned() {
        let (repo, _dir) = init_repo("unsigned");
        let (ok, out) = git(
            repo.workdir().unwrap(),
            &["commit", "--allow-empty", "-m", "plain"],
        );
        assert!(ok, "git commit failed: {out}");
        let sig = ENGINE
            .commit_signature_impl(&repo, &head_sha(&repo))
            .expect("commit_signature");
        assert!(!sig.signed);
        assert_eq!(sig.kind, None);
        assert_eq!(sig.valid, None);
        assert_eq!(sig.detail, "unsigned");

        // Same answer through the trait method (trash.rs forwarder).
        let sig = GitEngineM12::commit_signature(&ENGINE, &repo, &head_sha(&repo))
            .expect("trait commit_signature");
        assert!(!sig.signed);
        assert_eq!(sig.detail, "unsigned");
    }

    #[test]
    fn unknown_sha_is_invalid() {
        let (repo, _dir) = init_repo("bad-sha");
        match ENGINE.commit_signature_impl(&repo, "deadbeef") {
            Err(EngineError::Invalid(msg)) => assert!(msg.contains("cannot resolve"), "{msg}"),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    /// ssh-keygen availability probe (it ships with git; skip the SSH
    /// end-to-end test where it is missing).
    fn ssh_keygen_available() -> bool {
        Command::new("ssh-keygen")
            .arg("-h")
            .output()
            .map(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty())
            .unwrap_or(false)
    }

    /// Create an SSH-signing fixture: ed25519 key pair + repo-local config
    /// (gpg.format=ssh, commit.gpgsign=true) + an allowed_signers file that
    /// trusts `signer@test.local` (the repo's committer email). Returns the
    /// allowed_signers path so tests can revoke it. Key material lives in an
    /// untracked `keys/` subdir of the throwaway worktree (nothing in these
    /// tests asserts status), so it is cleaned up with the repo.
    fn setup_ssh_signing(repo: &Repository, name: &str) -> PathBuf {
        let dir = repo.workdir().unwrap().join("keys");
        std::fs::create_dir_all(&dir).expect("mkdir keys");
        let key = dir.join(format!("signing-{name}-key"));
        let pub_key = dir.join(format!("signing-{name}-key.pub"));
        let mut cmd = Command::new("ssh-keygen");
        cmd.arg("-q")
            .arg("-t")
            .arg("ed25519")
            .arg("-N")
            .arg("")
            .arg("-C")
            .arg("signer@test.local")
            .arg("-f")
            .arg(&key);
        crate::cli::apply_sanitized_env(&mut cmd);
        let out = cmd.output().expect("run ssh-keygen");
        assert!(out.status.success(), "ssh-keygen failed: {:?}", out.stderr);

        let pub_text = std::fs::read_to_string(&pub_key).expect("read pub key");
        let signers = dir.join(format!("signing-{name}-signers"));
        std::fs::write(&signers, format!("signer@test.local {pub_text}")).expect("write signers");

        // NOTE: paths stay as-is (already absolute via temp_dir) —
        // `canonicalize` would hand git `\\?\` verbatim paths it rejects, and
        // `user.signingkey` must name the PUBLIC key (or its file), never the
        // private half.
        let mut repo_cfg = repo.config().expect("config");
        repo_cfg.set_str("gpg.format", "ssh").unwrap();
        repo_cfg
            .set_str("user.signingkey", pub_key.to_string_lossy().as_ref())
            .unwrap();
        repo_cfg.set_bool("commit.gpgsign", true).unwrap();
        repo_cfg
            .set_str(
                "gpg.ssh.allowedSignersFile",
                signers.to_string_lossy().as_ref(),
            )
            .unwrap();
        signers
    }

    #[test]
    fn ssh_signed_commit_verifies() {
        if !ssh_keygen_available() {
            eprintln!("skipping ssh_signed_commit_verifies: ssh-keygen not available");
            return;
        }
        let (repo, _dir) = init_repo("ssh-ok");
        setup_ssh_signing(&repo, "ok");
        let (ok, out) = git(
            repo.workdir().unwrap(),
            &["commit", "--allow-empty", "-m", "signed via ssh"],
        );
        assert!(ok, "signed commit failed: {out}");

        let sig = ENGINE
            .commit_signature_impl(&repo, &head_sha(&repo))
            .expect("commit_signature");
        assert!(sig.signed);
        assert_eq!(sig.kind, Some(SignatureKind::Ssh));
        assert_eq!(sig.valid, Some(true), "detail: {}", sig.detail);
        assert!(!sig.detail.is_empty(), "stdout of verify-commit is kept");
    }

    #[test]
    fn ssh_signed_commit_without_matching_signer_is_not_verified() {
        if !ssh_keygen_available() {
            eprintln!(
                "skipping ssh_signed_commit_without_matching_signer: ssh-keygen not available"
            );
            return;
        }
        let (repo, _dir) = init_repo("ssh-empty-signers");
        let signers = setup_ssh_signing(&repo, "revoked");
        // Revoke trust: an allowed_signers file with no matching principal.
        std::fs::write(&signers, "").expect("truncate signers");
        let (ok, out) = git(
            repo.workdir().unwrap(),
            &["commit", "--allow-empty", "-m", "signed but untrusted"],
        );
        assert!(ok, "signed commit failed: {out}");

        let sig = ENGINE
            .commit_signature_impl(&repo, &head_sha(&repo))
            .expect("commit_signature");
        assert!(sig.signed);
        assert_eq!(sig.kind, Some(SignatureKind::Ssh));
        // DOCUMENTED BEHAVIOR: which side of "not verifiable here" (None) vs
        // "bad" (Some(false)) a signature that fails trust lookup lands on
        // depends on the git/gpg.ssh wording of the host toolchain — both are
        // accepted here; the invariant is that it is NEVER Some(true), and
        // the detail always carries the tool output for the tooltip.
        assert_ne!(sig.valid, Some(true), "detail: {}", sig.detail);
        assert!(!sig.detail.is_empty(), "failure detail is preserved");
    }

    #[test]
    fn extract_signature_in_process_classifies_gpg_gpgsig_sha256_ssh_and_unsigned() {
        let (repo, _dir) = init_repo("in-process-extract");
        let empty_tree = repo.treebuilder(None).unwrap().write().unwrap();
        let odb = repo.odb().unwrap();

        let write_raw_commit = |header: &str| -> String {
            let body = format!(
                "tree {empty_tree}\n\
                 author Test <t@test.local> 1700000000 +0000\n\
                 committer Test <t@test.local> 1700000000 +0000\n\
                 {header}\n\
                 msg\n"
            );
            odb.write(git2::ObjectType::Commit, body.as_bytes())
                .unwrap()
                .to_string()
        };

        let unsigned_sha = write_raw_commit("");
        let prep = prepare_commit_signature(&repo, &unsigned_sha).unwrap();
        assert_eq!(prep.sha_hex, unsigned_sha);
        assert_eq!(prep.kind, None);
        let sig = verify_prepared_signature(&prep);
        assert!(!sig.signed);
        assert_eq!(sig.detail, "unsigned");

        let gpg_sha = write_raw_commit(
            "gpgsig -----BEGIN PGP SIGNATURE-----\n iQEcBAABCgAG\n -----END PGP SIGNATURE-----\n",
        );
        let prep = prepare_commit_signature(&repo, &gpg_sha).unwrap();
        assert_eq!(prep.kind, Some(SignatureKind::Gpg));

        let gpg_sha256 = write_raw_commit(
            "gpgsig-sha256 -----BEGIN PGP SIGNATURE-----\n iQEcBAABCgAG\n -----END PGP SIGNATURE-----\n",
        );
        let prep = prepare_commit_signature(&repo, &gpg_sha256).unwrap();
        assert_eq!(prep.kind, Some(SignatureKind::Gpg));

        let ssh_sha = write_raw_commit(
            "gpgsig -----BEGIN SSH SIGNATURE-----\n b25zaG90\n -----END SSH SIGNATURE-----\n",
        );
        let prep = prepare_commit_signature(&repo, &ssh_sha).unwrap();
        assert_eq!(prep.kind, Some(SignatureKind::Ssh));
    }
}
