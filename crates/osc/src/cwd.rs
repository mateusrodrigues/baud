//! OSC 7, the working directory a shell reports: `ESC ] 7 ; file://host/path
//! ST` (or BEL).
//!
//! [`parse`] checks the URL and decodes its path; deciding whether `host` is
//! this machine is left to the caller. The server only acts on OSC 7 when
//! the person opts in, and never takes a resume record's folder from it
//! (the folder could be anything a program printed).
//!
//! Accepted: the `file` scheme (any case), a host of letters, digits, `-`,
//! `.` and `_` (empty means this machine), then an absolute path. The path
//! is percent-decoded; bytes that shells leave unescaped (spaces, `#`, `?`,
//! UTF-8) are taken as they are, since shells differ in what they escape.
//! Rejected: another scheme, a host with anything else in it or over
//! [`MAX_HOST_LEN`], a malformed `%` escape, a control character (raw or
//! decoded, NUL included) and a path over [`MAX_PATH_LEN`] once decoded.

/// The OSC command number.
pub const OSC_NUMBER: u32 = 7;

/// The longest host, in bytes (a DNS name's limit).
pub const MAX_HOST_LEN: usize = 253;

/// The longest path, in bytes, once decoded (Linux's `PATH_MAX`).
pub const MAX_PATH_LEN: usize = 4096;

/// A working directory report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CwdReport {
    /// The URL's host, as written: empty, `localhost`, or a machine's
    /// name. Compare it with the local host name before trusting `path`.
    pub host: String,
    /// The absolute path, decoded. Not necessarily UTF-8.
    pub path: Vec<u8>,
}

impl CwdReport {
    /// Whether `host` names this machine, whose name is `local`: an empty
    /// host, `localhost`, or `local` itself, ignoring case. A host and a
    /// local name that differ only after their first `.` (a short name
    /// and its fully qualified form) match too.
    pub fn is_local(&self, local: &str) -> bool {
        let host = self.host.as_str();
        let short = |s: &str| s.split('.').next().unwrap_or_default().to_owned();
        host.is_empty()
            || host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case(local)
            || (!short(host).is_empty() && short(host).eq_ignore_ascii_case(&short(local)))
    }
}

/// Parses an OSC body (the bytes between `ESC ]` and the terminator), or
/// returns `None` if it isn't a valid OSC 7 report.
pub fn parse(body: &[u8]) -> Option<CwdReport> {
    let url = body.strip_prefix(b"7;")?;
    let (scheme, rest) = url.split_at_checked(7)?;
    if !scheme.eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (host, path) = rest.split_at(slash);
    if host.len() > MAX_HOST_LEN
        || !host
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return None;
    }
    let path = decode_path(path)?;
    Some(CwdReport {
        host: String::from_utf8(host.to_vec()).ok()?,
        path,
    })
}

fn decode_path(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len().min(MAX_PATH_LEN));
    let mut i = 0;
    while i < raw.len() {
        let b = match raw[i] {
            b'%' => {
                let hex = raw.get(i + 1..i + 3)?;
                i += 3;
                (hex_digit(hex[0])? << 4) | hex_digit(hex[1])?
            }
            b => {
                i += 1;
                b
            }
        };
        if b < 0x20 || b == 0x7f || out.len() == MAX_PATH_LEN {
            return None;
        }
        out.push(b);
    }
    Some(out)
}

fn hex_digit(b: u8) -> Option<u8> {
    Some(match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(body: &str) -> CwdReport {
        parse(body.as_bytes()).unwrap_or_else(|| panic!("{body:?} should parse"))
    }

    #[test]
    fn parses_hosts_and_decodes_paths() {
        let r = ok("7;file://box/home/me/src");
        assert_eq!(
            (r.host.as_str(), r.path.as_slice()),
            ("box", &b"/home/me/src"[..])
        );
        let r = ok("7;file:///tmp");
        assert_eq!((r.host.as_str(), r.path.as_slice()), ("", &b"/tmp"[..]));
        let r = ok("7;FILE://box.example.org/");
        assert_eq!(r.path, b"/");
        assert_eq!(ok("7;file://h/a%20b/%C3%A9").path, "/a b/é".as_bytes());
        assert_eq!(ok("7;file://h/a b/é#1?x").path, "/a b/é#1?x".as_bytes());
        assert_eq!(ok("7;file://h/%ff").path, b"/\xff");
        assert_eq!(ok("7;file://my_host-1/x").host, "my_host-1");
    }

    #[test]
    fn rejects_what_isnt_a_local_path_url() {
        let long_host = format!("7;file://{}/x", "h".repeat(MAX_HOST_LEN + 1));
        let long_path = format!("7;file://h/{}", "a".repeat(MAX_PATH_LEN));
        for body in [
            "",
            "7",
            "7;",
            "7;/tmp",
            "7;file:/tmp",
            "7;file://",
            "7;file://host",
            "7;http://host/tmp",
            "7;kitty-shell-cwd://host/tmp",
            "7;file://user@host/tmp",
            "7;file://host:22/tmp",
            "7;file://ho st/tmp",
            "7;file://h/a%2",
            "7;file://h/a%zz",
            "7;file://h/a%00b",
            "7;file://h/a%0ab",
            "7;file://h/a\tb",
            "7;file://h/a\u{7f}",
            "77;file:///tmp",
            long_host.as_str(),
            long_path.as_str(),
        ] {
            assert_eq!(parse(body.as_bytes()), None, "{body:?}");
        }
        // The longest path that fits.
        let path = format!("7;file://h/{}", "a".repeat(MAX_PATH_LEN - 1));
        assert_eq!(ok(&path).path.len(), MAX_PATH_LEN);
    }

    #[test]
    fn local_hosts() {
        let host = |h: &str| CwdReport {
            host: h.into(),
            path: b"/".to_vec(),
        };
        for h in [
            "",
            "localhost",
            "LocalHost",
            "box",
            "BOX",
            "box.lan",
            "box.example.org",
        ] {
            assert!(host(h).is_local("box.example.org"), "{h}");
            assert!(host(h).is_local("box"), "{h}");
        }
        for h in ["other", "boxer", "other.example.org", "bo"] {
            assert!(!host(h).is_local("box.example.org"), "{h}");
        }
        assert!(!host("box").is_local(""));
        assert!(host("").is_local(""));
    }
}
