//! POSIX shell quoting for remote command construction.
//!
//! russh `exec` sends a command STRING that the remote login shell parses
//! (there is no argv array on the wire). Every path, ref, or free-form value
//! interpolated into a remote command MUST pass through [`shell_quote`] —
//! a repo path like `my files; rm -rf ~` must stay one argument. Commands
//! are otherwise built from fixed literals we control.

/// Quote one argument for a POSIX shell (sh/bash/zsh): wrap in single
/// quotes, escaping embedded single quotes (`'` → `'\''`). Safe for empty
/// strings (yields `''`).
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Quote one argument for a Windows shell (cmd.exe / PowerShell): wrap in
/// double quotes. Valid Windows paths cannot contain `"`, so the `\"`
/// escape only ever fires on garbage input, where it keeps the argument
/// boundary intact for the receiving program's argv parser instead of
/// splitting the command line. (`%VAR%` expansion inside cmd.exe double
/// quotes remains a known edge for paths containing `%`.)
pub fn windows_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\\\""))
}

/// Quote a device path for an exec command line, choosing the syntax by
/// path form: Windows drive paths (any spelling) get the native
/// `G:/…` form double-quoted — accepted by cmd.exe, PowerShell, and Git
/// Bash alike — while POSIX paths keep [`shell_quote`]. Detection is by
/// path shape, the same rule the SFTP browser uses, so a Windows device
/// reachably browsed as `/G:/…` is also commandable as `G:/…`.
pub fn quote_path_for_exec(path: &str) -> String {
    match super::transport::windows_native_path(path) {
        Some(native) => windows_quote(&native),
        None => shell_quote(path),
    }
}

/// Quote a device path for a POSIX command line. A Windows drive path may
/// arrive in any spelling (`/G:/Code`, `G:\Code`, `G:/Code`); normalize it to
/// the native `G:/Code` form (which Git Bash and Windows git both resolve),
/// then POSIX-quote it. POSIX and repo-relative paths are quoted unchanged.
pub fn quote_device_path(path: &str) -> String {
    match super::transport::windows_native_path(path) {
        Some(native) => shell_quote(&native),
        None => shell_quote(path),
    }
}

/// Quote and join arguments with single spaces.
pub fn shell_quote_all<I, S>(args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .map(|a| shell_quote(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_word_is_wrapped() {
        assert_eq!(shell_quote("src/main.rs"), "'src/main.rs'");
    }

    #[test]
    fn empty_string_is_explicit_empty_arg() {
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn single_quote_is_escaped() {
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn metacharacters_stay_inside_quotes() {
        // No single quotes in the input → a plain single-quote wrap keeps
        // every metacharacter literal.
        assert_eq!(
            shell_quote("a;rm -rf ~ && echo $HOME `id` $(id) * | ><"),
            "'a;rm -rf ~ && echo $HOME `id` $(id) * | ><'"
        );
    }

    /// Naive POSIX unquoting (inverse of `shell_quote`), used to verify
    /// quoted arguments survive a shell round-trip. Understands exactly
    /// what `shell_quote` emits: quoted runs plus `'\''` escapes.
    fn shell_unquote(q: &str) -> String {
        let mut out = String::new();
        let mut in_quotes = false;
        let mut chars = q.chars().peekable();
        while let Some(c) = chars.next() {
            if in_quotes {
                if c == '\'' {
                    in_quotes = false;
                } else {
                    out.push(c);
                }
            } else if c == '\'' {
                in_quotes = true;
            } else if c == '\\' {
                // An escaped literal (the quote in a `'\''` sequence).
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
        }
        out
    }

    #[test]
    fn injection_attempt_is_inert() {
        // The quoted result must survive a shell unquote round-trip exactly.
        for evil in [
            "x'; rm -rf /; echo '",
            "a;rm -rf ~ && echo $HOME `id` $(id)",
            "path with spaces/and's Quotes.txt",
            "",
            "'",
            "''",
        ] {
            assert_eq!(
                shell_unquote(&shell_quote(evil)),
                evil,
                "roundtrip {evil:?}"
            );
        }
    }

    #[test]
    fn exec_path_quoting_picks_windows_for_drive_paths() {
        assert_eq!(
            quote_path_for_exec("/G:/Code/Sim DeAcua"),
            "\"G:/Code/Sim DeAcua\""
        );
        assert_eq!(quote_path_for_exec(r"G:\Code\X"), "\"G:/Code/X\"");
        assert_eq!(quote_path_for_exec("g:/code"), "\"g:/code\"");
        assert_eq!(quote_path_for_exec("/home/u/a b"), "'/home/u/a b'");
        // A drive-relative path is not absolute anywhere: POSIX quoting.
        assert_eq!(quote_path_for_exec("C:relative"), "'C:relative'");
    }

    #[test]
    fn quote_device_path_normalizes_windows_drive_spellings() {
        assert_eq!(
            quote_device_path("/G:/Code/Sim DeAcua"),
            "'G:/Code/Sim DeAcua'"
        );
        assert_eq!(quote_device_path(r"G:\Code\X"), "'G:/Code/X'");
        assert_eq!(quote_device_path("g:/code"), "'g:/code'");
        assert_eq!(quote_device_path("/home/u/a b"), "'/home/u/a b'");
        assert_eq!(quote_device_path("src/main.rs"), "'src/main.rs'");
        assert_eq!(quote_device_path("C:relative"), "'C:relative'");
    }

    #[test]
    fn windows_quote_wraps_and_escapes_double_quotes() {
        assert_eq!(windows_quote("G:/a b"), "\"G:/a b\"");
        assert_eq!(windows_quote("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn join_produces_command_line() {
        let cmd = format!("git -C {} status --porcelain", shell_quote("/a b/c"));
        assert_eq!(cmd, "git -C '/a b/c' status --porcelain");
        assert_eq!(
            shell_quote_all(["--", "a b", "it's"]),
            "'--' 'a b' 'it'\\''s'"
        );
    }
}
