//! The `key=value:key=value` body of OSC 7501. (OSC 7577 uses the same
//! grammar strictly, without stripping whitespace or capping keys, so it
//! splits its own pairs; see `resume`.)
//!
//! ```text
//! pairs := pair (":" pair)*
//! key   := [a-z]+          (at most MAX_KEY_LEN bytes)
//! value := [A-Za-z0-9_.,+/=-]*
//! ```
//!
//! Whitespace around keys and values is stripped. The tokenizer only splits
//! and classifies; what a fault means is the caller's choice (OSC 7501
//! skips the pair, OSC 7577 rejects the report).

/// The longest key, in bytes.
pub(crate) const MAX_KEY_LEN: usize = 16;

/// One `:`-separated piece of a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Token<'a> {
    /// A well-formed key. `value_ok` is false when the value has a byte
    /// outside the value set; `value` is then the stripped raw bytes.
    Pair {
        key: &'a [u8],
        value: &'a [u8],
        value_ok: bool,
    },
    /// No `=`, an empty key, a key over [`MAX_KEY_LEN`] bytes, or a key with
    /// a byte outside `[a-z]`.
    Malformed,
}

/// Splits `body` into tokens, in order.
pub(crate) fn tokens(body: &[u8]) -> impl Iterator<Item = Token<'_>> {
    body.split(|&b| b == b':').map(token)
}

fn token(piece: &[u8]) -> Token<'_> {
    let Some(eq) = piece.iter().position(|&b| b == b'=') else {
        return Token::Malformed;
    };
    let (key, rest) = piece.split_at(eq);
    let key = key.trim_ascii();
    let value = rest.get(1..).unwrap_or_default().trim_ascii();
    if key.is_empty() || key.len() > MAX_KEY_LEN || !key.iter().all(u8::is_ascii_lowercase) {
        return Token::Malformed;
    }
    Token::Pair {
        key,
        value,
        value_ok: value.iter().all(|&b| is_value_byte(b)),
    }
}

/// Whether `b` is in the value set `[A-Za-z0-9_.,+/=-]`.
pub(crate) fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair<'a>(key: &'a str, value: &'a str, value_ok: bool) -> Token<'a> {
        Token::Pair {
            key: key.as_bytes(),
            value: value.as_bytes(),
            value_ok,
        }
    }

    #[test]
    fn splits_pairs_and_strips_whitespace() {
        let t: Vec<_> = tokens(b" state = working :id=a/b:junk::x=").collect();
        assert_eq!(
            t,
            [
                pair("state", "working", true),
                pair("id", "a/b", true),
                Token::Malformed,
                Token::Malformed,
                pair("x", "", true),
            ]
        );
    }

    #[test]
    fn splits_on_the_first_equals_sign() {
        let t: Vec<_> = tokens(b"msg=QQ==").collect();
        assert_eq!(t, [pair("msg", "QQ==", true)]);
    }

    #[test]
    fn classifies_bad_keys_and_values() {
        let long = format!("{}=1", "a".repeat(MAX_KEY_LEN + 1));
        let max = format!("{}=1", "a".repeat(MAX_KEY_LEN));
        assert_eq!(token(long.as_bytes()), Token::Malformed);
        assert!(matches!(token(max.as_bytes()), Token::Pair { .. }));
        assert_eq!(token(b"=1"), Token::Malformed);
        assert_eq!(token(b"Key=1"), Token::Malformed);
        assert_eq!(token(b"k1=1"), Token::Malformed);
        assert_eq!(token(b"id=a b"), pair("id", "a b", false));
        assert_eq!(token(b"id=a\x07"), pair("id", "a\x07", false));
        assert_eq!(token("id=é".as_bytes()), pair("id", "é", false));
    }
}
