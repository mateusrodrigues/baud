//! What counts as an absolute path and as a bare command name in a report
//! (rev 0.6). Absolute paths depend on the platform the server runs on, so
//! they are checked under a [`PathStyle`]; bare command names are the same
//! on every platform.

/// The path rules a report's `argv[0]` and `cwd` are checked under: the
/// server's platform's. [`PathStyle::HOST`] is the one the server uses;
/// the others exist so every platform's rules can be tested anywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PathStyle {
    /// Linux, macOS, FreeBSD and the other Unixes: an absolute path starts
    /// with `/`.
    Unix,
    /// Windows: an absolute path starts with a drive letter and a separator
    /// (`C:\Users\me`, `C:/Users/me`) or names a network share
    /// (`\\server\share\code`).
    Windows,
}

impl PathStyle {
    /// The rules of the platform this was built for.
    pub const HOST: Self = if cfg!(windows) {
        Self::Windows
    } else {
        Self::Unix
    };

    /// Whether `path` is absolute under these rules.
    ///
    /// - Unix: it starts with `/`.
    /// - Windows: a drive letter, `:`, then `\` or `/` (`C:\code`,
    ///   `C:/code`), or a network share, `\\server\share`, with a server
    ///   and a share name that are neither empty nor hold a separator.
    ///   `\code`, `/code`, `C:code` and `/C:/code` are not absolute. Nor
    ///   are the `\\?\` and `\\.\` device namespaces, which aren't
    ///   network shares.
    pub fn is_absolute(self, path: &str) -> bool {
        match self {
            Self::Unix => path.starts_with('/'),
            Self::Windows => {
                let b = path.as_bytes();
                (has_drive_letter(path) && matches!(b.get(2), Some(b'\\' | b'/')))
                    || is_network_share(path)
            }
        }
    }

    /// Whether `program`, a report's `argv[0]`, is one Baud may record:
    /// a bare command name (looked up on `PATH` at resume time) or an
    /// absolute path under these rules, and never empty or a flag.
    pub fn is_program(self, program: &str) -> bool {
        !program.is_empty()
            && !program.starts_with('-')
            && (is_bare_name(program) || self.is_absolute(program))
    }
}

/// A bare command name: no `/`, no `\` and no drive letter, on every
/// platform (rev 0.6). So `foo\bar` and `C:foo` are not bare names on Unix
/// either.
pub fn is_bare_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\']) && !has_drive_letter(name)
}

/// Starts with an ASCII letter and `:`, as `C:` does.
fn has_drive_letter(s: &str) -> bool {
    matches!(s.as_bytes(), [l, b':', ..] if l.is_ascii_alphabetic())
}

/// `\\server\share`, optionally followed by `\` or `/` and more. Server and
/// share are non-empty and hold no `\` or `/`; a server of `?` or `.` is a
/// device namespace, not a share.
fn is_network_share(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(r"\\") else {
        return false;
    };
    let mut parts = rest.splitn(3, ['\\', '/']);
    let server = parts.next().unwrap_or_default();
    let share = parts.next().unwrap_or_default();
    !server.is_empty() && server != "?" && server != "." && !share.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_absolute() {
        for p in ["/", "/home/user", "/C:/Users/me/code", r"/a\b"] {
            assert!(PathStyle::Unix.is_absolute(p), "{p}");
        }
        for p in ["", "home", "./x", r"\code", r"C:\Users\me", "C:/Users/me"] {
            assert!(!PathStyle::Unix.is_absolute(p), "{p}");
        }
    }

    #[test]
    fn windows_absolute() {
        for p in [
            r"C:\Users\me\code",
            "C:/Users/me/code",
            r"c:\",
            "z:/",
            r"\\server\share\code",
            r"\\server\share",
            r"\\server\share\",
            r"\\server\share/code",
        ] {
            assert!(PathStyle::Windows.is_absolute(p), "{p}");
        }
        for p in [
            "",
            r"\code",
            "/code",
            "C:code",
            "C:",
            "/C:/Users/me/code",
            r"\\server",
            r"\\server\",
            r"\\\share",
            r"\\?\C:\code",
            r"\\.\pipe\x",
            "//server/share",
            r"1:\code",
            r"CC:\code",
        ] {
            assert!(!PathStyle::Windows.is_absolute(p), "{p}");
        }
    }

    #[test]
    fn bare_names() {
        for n in ["nvim", "lazygit", "ab:c", "foo.exe", "x-y_z"] {
            assert!(is_bare_name(n), "{n}");
        }
        for n in ["", "bin/x", r"foo\bar", "C:code", "c:", "/nvim", r"\nvim"] {
            assert!(!is_bare_name(n), "{n}");
        }
    }

    #[test]
    fn programs() {
        let (u, w) = (PathStyle::Unix, PathStyle::Windows);
        assert!(u.is_program("nvim") && w.is_program("nvim"));
        assert!(u.is_program("/usr/bin/nvim") && !w.is_program("/usr/bin/nvim"));
        assert!(!u.is_program(r"C:\nvim.exe") && w.is_program(r"C:\nvim.exe"));
        assert!(w.is_program(r"\\server\share\nvim.exe"));
        for p in ["", "-S", "-", "./run.sh", r"foo\bar", "C:nvim", r"\nvim"] {
            assert!(!u.is_program(p) && !w.is_program(p), "{p}");
        }
    }
}
