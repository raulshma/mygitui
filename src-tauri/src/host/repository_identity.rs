//! Repository identity (ADR 0009): the canonical remote key by which
//! Clients group the same repository's Checkouts across Hosts.
//!
//! The Host daemon computes this per Checkout from its git remotes
//! (primary = `upstream` over `origin`, forgiving SSH/HTTPS spelling
//! variants) and persists it on the `CheckoutRecord`. Grouping itself is
//! a pure Client derivation — nothing here syncs between Hosts.

use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Wire shape of one Checkout's repository identity (snake_case, single-
/// sourced to TS via ts-rs like the other Host records).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct RepositoryIdentity {
    /// Normalized `host/owner/repo` key (whole-key lowercase).
    pub canonical_key: String,
    /// `owner/repo` path in its original case (row/tab labels).
    pub display_name: String,
    /// The `origin` remote's canonical key when it differs from the
    /// primary remote's — forks group under their origin (ADR 0009).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_key: Option<String>,
    /// Primary remote URL as configured (locator for clone-on-target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}

impl RepositoryIdentity {
    /// The key Clients bucket this Checkout under.
    pub fn grouping_key(&self) -> &str {
        self.origin_key.as_deref().unwrap_or(&self.canonical_key)
    }
}

/// One remote URL normalized to its canonical key + display path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedRemote {
    pub canonical_key: String,
    pub display_name: String,
}

/// Normalizes a git remote URL to `host/path` form: credentials, ports,
/// a `www.` host prefix and a trailing `.git` are stripped, the whole
/// key is lowercased (so SSH and HTTPS spellings of one repository
/// collapse), and SSH host aliases are resolved through the local
/// `ssh -G` config where they differ. Local-path remotes have no host
/// and yield `None` — such Checkouts can never group (ADR 0009).
pub fn normalize_git_remote(url: &str) -> Option<NormalizedRemote> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let (host_raw, path_raw) = split_remote(url)?;
    let host = normalize_host(&host_raw);
    if host.is_empty() || host.contains(' ') || host.contains('/') {
        return None;
    }
    let host = resolve_ssh_alias(&normalize_host_token(&host));
    if host.is_empty() {
        return None;
    }
    let path = path_raw.trim().trim_end_matches('/');
    let path = strip_git_suffix(path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() || segments.iter().any(|s| *s == "." || *s == "..") {
        return None;
    }
    let display_name = segments.join("/");
    let canonical_key = format!("{host}/{display_name}").to_lowercase();
    Some(NormalizedRemote {
        canonical_key,
        display_name,
    })
}

/// Splits `scheme://[user@]host[:port]/path` and scp-like
/// `[user@]host:path` forms into (host token, path). Rejects local
/// paths outright (a `/` before any `:` means a filesystem path).
fn split_remote(url: &str) -> Option<(String, String)> {
    if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx + 1..]),
            None => (rest, ""),
        };
        return Some((authority_host(authority), path.to_string()));
    }
    // Windows drive / absolute / relative local paths are not remotes.
    if url.starts_with(['/', '.', '~', '\\']) || url.contains('\\') {
        return None;
    }
    let colon = url.find(':')?;
    let authority = &url[..colon];
    if authority.contains('/') || authority.len() == 1 {
        // `host/path:...` or a drive letter (`C:`) — a local path.
        return None;
    }
    Some((authority_host(authority), url[colon + 1..].to_string()))
}

/// authority -> host token: drop userinfo, drop `:port` (bracketed IPv6
/// keeps its brackets so the port split stays unambiguous).
fn authority_host(authority: &str) -> String {
    let host_port = match authority.rsplit_once('@') {
        Some((_, rest)) => rest,
        None => authority,
    };
    if let Some(rest) = host_port.strip_prefix('[') {
        return match rest.split_once(']') {
            Some((inside, _)) => format!("[{inside}]"),
            None => host_port.to_string(),
        };
    }
    match host_port.split_once(':') {
        Some((host, _port)) => host.to_string(),
        None => host_port.to_string(),
    }
}

/// Lowercases a host token and strips a leading `www.`.
fn normalize_host_token(token: &str) -> String {
    let lower = token.trim().to_lowercase();
    lower.strip_prefix("www.").unwrap_or(&lower).to_string()
}

fn normalize_host(token: &str) -> String {
    normalize_host_token(token)
}

fn strip_git_suffix(path: &str) -> &str {
    match path.get(path.len().saturating_sub(4)..) {
        Some(suffix) if suffix.eq_ignore_ascii_case(".git") => &path[..path.len() - 4],
        _ => path,
    }
}

/// Resolves an SSH host alias via `ssh -G <host>` (the Host machine's own
/// config): `git@github-work:…` and `git@github.com:…` then collapse to
/// one key. Any failure (no ssh binary, no alias) yields the raw host.
fn resolve_ssh_alias(host: &str) -> String {
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    let is_ip = bare.parse::<std::net::IpAddr>().is_ok();
    if is_ip || bare == "localhost" || bare.is_empty() {
        return host.to_string();
    }
    let out = match crate::process::command("ssh").arg("-G").arg(bare).output() {
        Ok(out) if out.status.success() => out.stdout,
        _ => return host.to_string(),
    };
    let text = String::from_utf8_lossy(&out);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("hostname ") {
            let resolved = rest.split_whitespace().next().unwrap_or("").trim();
            if !resolved.is_empty() {
                let resolved = normalize_host_token(resolved);
                if resolved.is_empty() {
                    break;
                }
                // Preserve bracket form for IPv6 literals.
                let resolved = if bare.contains(':') {
                    format!("[{resolved}]")
                } else {
                    resolved
                };
                return resolved;
            }
            break;
        }
    }
    host.to_string()
}

/// Preference order for the primary remote (ADR 0009): `upstream` over
/// `origin` (fork workflows group by the repo PRs target), then the
/// rest alphabetically. Local-path remotes are skipped, not primary.
fn primary_candidates(names: &[String]) -> Vec<String> {
    let mut ordered: Vec<String> = Vec::new();
    for preferred in ["upstream", "origin"] {
        if names.iter().any(|n| n == preferred) {
            ordered.push(preferred.to_string());
        }
    }
    let mut rest: Vec<String> = names
        .iter()
        .filter(|n| n.as_str() != "upstream" && n.as_str() != "origin")
        .cloned()
        .collect();
    rest.sort();
    ordered.extend(rest);
    ordered
}

/// Computes the repository identity for the Checkout at `path` (which
/// may be a subdirectory of the working copy), or `None` when the path
/// is not in a git repository with a usable remote.
pub fn compute_identity(path: &Path) -> Option<RepositoryIdentity> {
    let repo = git2::Repository::discover(path).ok()?;
    let mut remotes: Vec<(String, String)> = Vec::new();
    if let Ok(list) = repo.remotes() {
        for name in list.iter().flatten().flatten() {
            if let Ok(remote) = repo.find_remote(name) {
                // Raw configured URL, NOT `remote.url()`: libgit2 applies
                // `url.<base>.insteadOf` rewriting to the latter, so a Host
                // with a rewrite rule would group this Checkout under the
                // rewrite target while the Client mirror (raw config)
                // groups it under the written URL — the same Repository
                // splits into two Overview rows (QA-ALIGN-2).
                let raw = repo
                    .config()
                    .ok()
                    .and_then(|c| c.get_string(&format!("remote.{name}.url")).ok())
                    .filter(|u| !u.trim().is_empty());
                let url = match raw {
                    Some(u) => Some(u),
                    None => remote.url().ok().map(str::to_string),
                };
                if let Some(url) = url {
                    remotes.push((name.to_string(), url.trim().to_string()));
                }
            }
        }
    }
    identity_from_remotes(&remotes)
}

/// Computes the repository identity from `(name, url)` remote pairs —
/// the shared core of [`compute_identity`], factored out so the
/// Device lane (remotes read over SSH, ADR 0009 Phase 2/3) derives
/// the identical grouping key. `None` when no remote normalizes.
pub fn identity_from_remotes(remotes: &[(String, String)]) -> Option<RepositoryIdentity> {
    if remotes.is_empty() {
        return None;
    }
    let names: Vec<String> = remotes.iter().map(|(name, _)| name.clone()).collect();

    let remote_normalized = |name: &str| -> Option<(NormalizedRemote, String)> {
        let (_, url) = remotes.iter().find(|(n, _)| n == name)?;
        let normalized = normalize_git_remote(url)?;
        Some((normalized, url.clone()))
    };

    let mut primary: Option<(String, NormalizedRemote, String)> = None;
    for name in primary_candidates(&names) {
        if let Some((normalized, url)) = remote_normalized(&name) {
            primary = Some((name, normalized, url));
            break;
        }
    }
    let (primary_name, normalized, remote_url) = primary?;

    // Forks group under their `origin` key when origin isn't primary.
    let origin_key = if primary_name != "origin" && names.iter().any(|n| n == "origin") {
        remote_normalized("origin").and_then(|(n, _)| {
            if n.canonical_key != normalized.canonical_key {
                Some(n.canonical_key)
            } else {
                None
            }
        })
    } else {
        None
    };

    Some(RepositoryIdentity {
        canonical_key: normalized.canonical_key,
        display_name: normalized.display_name,
        origin_key,
        remote_url: Some(remote_url),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(url: &str) -> Option<String> {
        normalize_git_remote(url).map(|n| n.canonical_key)
    }

    #[test]
    fn ssh_and_https_spellings_collapse() {
        let expected = Some("github.com/acme/jellyplay".to_string());
        assert_eq!(key("git@github.com:acme/jellyplay.git"), expected);
        assert_eq!(key("https://github.com/acme/jellyplay.git"), expected);
        assert_eq!(key("https://github.com/acme/jellyplay"), expected);
        assert_eq!(key("https://github.com/acme/jellyplay/"), expected);
        assert_eq!(key("ssh://git@github.com:22/acme/jellyplay.git"), expected);
        assert_eq!(key("git://github.com/Acme/JellyPlay"), expected);
    }

    #[test]
    fn credentials_port_and_www_are_stripped() {
        assert_eq!(
            key("https://user:secret@www.github.com:8443/Owner/Repo.git"),
            Some("github.com/owner/repo".to_string())
        );
        assert_eq!(
            key("https://gitlab.example.com:443/group/sub/repo.git"),
            Some("gitlab.example.com/group/sub/repo".to_string())
        );
    }

    #[test]
    fn display_name_keeps_original_case() {
        let n = normalize_git_remote("git@GitHub.com:Acme/JellyPlay.git").unwrap();
        assert_eq!(n.display_name, "Acme/JellyPlay");
        assert_eq!(n.canonical_key, "github.com/acme/jellyplay");
    }

    #[test]
    fn local_paths_and_junk_are_rejected() {
        assert_eq!(key("/home/u/repo"), None);
        assert_eq!(key("../repo"), None);
        assert_eq!(key("./repo"), None);
        assert_eq!(key("~/repo"), None);
        assert_eq!(key(r"C:\repos\jellyplay"), None);
        assert_eq!(key(""), None);
        assert_eq!(key("https://github.com/"), None);
        assert_eq!(key("https://github.com/../etc"), None);
    }

    #[test]
    fn primary_preference_is_upstream_then_origin_then_alpha() {
        let names = vec![
            "origin".to_string(),
            "upstream".to_string(),
            "fork".to_string(),
        ];
        assert_eq!(
            primary_candidates(&names),
            vec!["upstream", "origin", "fork"]
        );
        let names = vec!["zeta".to_string(), "alpha".to_string()];
        assert_eq!(primary_candidates(&names), vec!["alpha", "zeta"]);
    }

    fn init_repo(dir: &Path, remotes: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).unwrap();
        let repo = git2::Repository::init(dir).unwrap();
        for (name, url) in remotes {
            repo.remote(name, url).unwrap();
        }
    }

    #[test]
    fn compute_identity_from_a_real_checkout() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-repo-identity-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        init_repo(
            &dir,
            &[
                ("origin", "git@github.com:acme/jellyplay-fork.git"),
                ("upstream", "https://github.com/acme/jellyplay.git"),
            ],
        );
        let identity = compute_identity(&dir).expect("identity");
        assert_eq!(identity.canonical_key, "github.com/acme/jellyplay");
        assert_eq!(identity.display_name, "acme/jellyplay");
        // Fork: origin differs from primary upstream → group by origin.
        assert_eq!(
            identity.origin_key.as_deref(),
            Some("github.com/acme/jellyplay-fork")
        );
        assert_eq!(identity.grouping_key(), "github.com/acme/jellyplay-fork");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// QA-ALIGN-2: libgit2's `remote.url()` applies
    /// `url.<base>.insteadOf` rewriting; identity must use the raw
    /// configured URL or this Checkout groups under the rewrite target
    /// while the Client mirror groups it under the written URL.
    #[test]
    fn compute_identity_ignores_insteadof_rewriting() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-repo-identity-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        init_repo(
            &dir,
            &[("origin", "https://github.com/qa-align/align-repo.git")],
        );
        let repo = git2::Repository::open(&dir).unwrap();
        repo.config()
            .unwrap()
            .set_str(
                "url.git://gitserver/.insteadOf",
                "https://github.com/qa-align/",
            )
            .unwrap();
        // Sanity: libgit2 really does rewrite `remote.url()` here.
        let remote = repo.find_remote("origin").unwrap();
        assert_eq!(
            remote.url().unwrap(),
            "git://gitserver/align-repo.git",
            "precondition: insteadOf is active for libgit2 remote.url()"
        );
        let identity = compute_identity(&dir).expect("identity");
        assert_eq!(identity.canonical_key, "github.com/qa-align/align-repo");
        assert_eq!(
            identity.remote_url.as_deref(),
            Some("https://github.com/qa-align/align-repo.git")
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compute_identity_origin_only_has_no_origin_key() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-repo-identity-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        init_repo(&dir, &[("origin", "git@github.com:acme/jellyplay.git")]);
        let identity = compute_identity(&dir).expect("identity");
        assert_eq!(identity.canonical_key, "github.com/acme/jellyplay");
        assert_eq!(identity.origin_key, None);
        assert_eq!(identity.grouping_key(), "github.com/acme/jellyplay");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn identity_from_remotes_matches_compute_identity_rules() {
        // Upstream is primary; a differing origin becomes the grouping
        // key (fork rule) — same result the on-disk path produces.
        let fork = identity_from_remotes(&[
            ("origin".into(), "git@github.com:acme/jellyplay.git".into()),
            (
                "upstream".into(),
                "https://github.com/upstream/jellyplay.git".into(),
            ),
        ])
        .expect("identity");
        assert_eq!(fork.canonical_key, "github.com/upstream/jellyplay");
        assert_eq!(
            fork.origin_key.as_deref(),
            Some("github.com/acme/jellyplay")
        );
        assert_eq!(fork.grouping_key(), "github.com/acme/jellyplay");

        // SSH/HTTPS spellings of the same remote collapse (Device lane
        // reads the URL as configured on the device).
        let same = identity_from_remotes(&[(
            "origin".into(),
            "https://github.com/Acme/JellyPlay.git".into(),
        )])
        .expect("identity");
        assert_eq!(same.grouping_key(), "github.com/acme/jellyplay");

        // Local-path-only remotes never group.
        assert_eq!(
            identity_from_remotes(&[("origin".into(), "/some/local/path".into())]),
            None
        );
        assert_eq!(identity_from_remotes(&[]), None);
    }

    #[test]
    fn compute_identity_none_without_usable_remote() {
        let dir = std::env::temp_dir().join(format!(
            "mygitui-repo-identity-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        init_repo(&dir, &[("origin", "/some/local/path")]);
        assert_eq!(compute_identity(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
