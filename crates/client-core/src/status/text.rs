//! Program text (`msg`, `title`) made safe to show outside the grid.

/// The longest text kept from a record, in characters: the decoded size
/// limit of `msg` (2048 bytes) can't hold more. A server that sends more is
/// cut here.
pub const MAX_TEXT_CHARS: usize = 2048;

/// Makes untrusted program text safe for chrome (notifications, rows,
/// banners): plain text, one line, at most `max_chars` characters.
///
/// - Control characters and invisible formatting characters (bidi embeds,
///   overrides and isolates, zero-width characters, word joiners, the BOM)
///   become visible escapes such as `<U+202E>`, as the implementation note
///   asks, so text can't reorder or hide what follows it. The server already
///   rejects control characters; a client doesn't rely on that.
/// - Text longer than `max_chars` is cut and ends with `…`; the result,
///   ellipsis included, is never longer than `max_chars`. An escape is
///   never cut in half.
///
/// Shells still show the result as plain text, never as markup.
pub fn sanitize(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut len = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let escape = needs_escape(c).then(|| format!("<U+{:04X}>", u32::from(c)));
        let width = escape.as_ref().map_or(1, |e| e.len());
        // Room for this piece, and for an ellipsis if more follows.
        let more = chars.peek().is_some();
        let reserve = usize::from(more);
        if len + width + reserve > max_chars {
            // Doesn't fit: end here, with an ellipsis if one fits at all.
            // (Only the last piece may fill the space the ellipsis needs.)
            if !more && len + width <= max_chars {
                push(&mut out, c, escape.as_deref());
            } else if max_chars > 0 {
                out.push('…');
            }
            return out;
        }
        push(&mut out, c, escape.as_deref());
        len += width;
    }
    out
}

fn push(out: &mut String, c: char, escape: Option<&str>) {
    match escape {
        Some(e) => out.push_str(e),
        None => out.push(c),
    }
}

/// Characters shown as escapes: C0, DEL and C1 controls, and the invisible
/// formatting characters the implementation note lists (U+200B to U+200F,
/// U+202A to U+202E, U+2066 to U+2069), plus the other invisible ones that
/// do the same tricks: the Arabic letter mark, word joiner and invisible
/// operators (U+2060 to U+2064), and the BOM (U+FEFF). The line and
/// paragraph separators (U+2028, U+2029) too: they aren't controls, but
/// text layout breaks lines at them.
fn needs_escape(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn plain_text_is_kept() {
        assert_eq!(sanitize("Apply 3 changes?", 100), "Apply 3 changes?");
        assert_eq!(sanitize("", 10), "");
        assert_eq!(sanitize("héllo, 世界", 100), "héllo, 世界");
    }

    #[test]
    fn bidi_overrides_are_escaped() {
        // S25: msg containing U+202E is shown with the override escaped.
        assert_eq!(
            sanitize("rm -rf \u{202E}txt.exe", 100),
            "rm -rf <U+202E>txt.exe"
        );
        for c in [
            '\u{200B}', '\u{200F}', '\u{202A}', '\u{2066}', '\u{2069}', '\u{FEFF}', '\u{061C}',
            '\u{2060}',
        ] {
            let s = sanitize(&format!("a{c}b"), 100);
            assert_eq!(s, format!("a<U+{:04X}>b", u32::from(c)));
        }
    }

    #[test]
    fn line_and_paragraph_separators_are_escaped() {
        assert_eq!(sanitize("a\u{2028}b\u{2029}c", 100), "a<U+2028>b<U+2029>c");
    }

    #[test]
    fn controls_are_escaped() {
        assert_eq!(
            sanitize("a\nb\u{7}\u{9B}", 100),
            "a<U+000A>b<U+0007><U+009B>"
        );
    }

    #[test]
    fn long_text_ends_with_an_ellipsis() {
        assert_eq!(sanitize("abcdef", 6), "abcdef");
        assert_eq!(sanitize("abcdefg", 6), "abcde…");
        assert_eq!(sanitize("abcdefg", 1), "…");
        assert_eq!(sanitize("abcdefg", 0), "");
        assert_eq!(sanitize("a", 0), "");
        assert_eq!(sanitize("a", 1), "a");
    }

    #[test]
    fn an_escape_is_never_cut() {
        // "ab" + 8-char escape + "c" = 11 chars.
        assert_eq!(sanitize("ab\u{202E}c", 11), "ab<U+202E>c");
        assert_eq!(sanitize("ab\u{202E}c", 10), "ab…");
        assert_eq!(sanitize("ab\u{202E}", 10), "ab<U+202E>");
        assert_eq!(sanitize("ab\u{202E}", 9), "ab…");
    }

    proptest! {
        #[test]
        fn output_is_bounded_and_clean(s in any::<String>(), max in 0usize..64) {
            let out = sanitize(&s, max);
            prop_assert!(out.chars().count() <= max);
            prop_assert!(!out.chars().any(needs_escape));
            if s.chars().count() <= max && !s.chars().any(needs_escape) {
                prop_assert_eq!(out, s);
            }
        }
    }
}
