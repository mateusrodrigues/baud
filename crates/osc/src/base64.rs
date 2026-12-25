//! Standard base64 (RFC 4648 §4, `+` and `/`) with optional padding.
//!
//! Accepted: the canonical encoding, padded or not. Rejected: a length that
//! no encoding has (one leftover character), padding that is present but
//! wrong (`bnZpbQ=`), padding anywhere but the end, characters outside the
//! alphabet, and leftover bits that aren't zero (a non-canonical encoding).

/// Decodes `input`, or `None` if it isn't valid. Allocates at most
/// `input.len() * 3 / 4` bytes, so callers cap the input first.
pub(crate) fn decode(input: &[u8]) -> Option<Vec<u8>> {
    // Strip padding: none, or exactly enough to reach a multiple of four.
    let pad = input.iter().rev().take_while(|&&b| b == b'=').count();
    let data = &input[..input.len() - pad];
    if pad > 0 && (pad > 2 || !input.len().is_multiple_of(4)) {
        return None;
    }
    let rem = data.len() % 4;
    if rem == 1 || (pad > 0 && pad != (4 - rem) % 4) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let (chunks, tail) = data.as_chunks::<4>();
    for chunk in chunks {
        let mut n = 0u32;
        for &c in chunk {
            n = n << 6 | u32::from(sextet(c)?);
        }
        out.extend_from_slice(&n.to_be_bytes()[1..]);
    }
    if !tail.is_empty() {
        let mut n = 0u32;
        for &c in tail {
            n = n << 6 | u32::from(sextet(c)?);
        }
        // 2 chars carry 12 bits for 1 byte, 3 chars 18 bits for 2 bytes.
        let (bytes, spare) = if tail.len() == 2 { (1, 4) } else { (2, 2) };
        if n & ((1 << spare) - 1) != 0 {
            return None;
        }
        let n = n >> spare;
        let be = n.to_be_bytes();
        out.extend_from_slice(&be[4 - bytes..]);
    }
    Some(out)
}

/// Encodes `data` as standard, padded base64.
pub(crate) fn encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut n = 0u32;
        for (i, &b) in chunk.iter().enumerate() {
            n |= u32::from(b) << (16 - 8 * i);
        }
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn sextet(c: u8) -> Option<u8> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    fn ok(input: &str) -> Vec<u8> {
        decode(input.as_bytes()).unwrap_or_else(|| panic!("{input:?} should decode"))
    }

    #[test]
    fn decodes_rfc_4648_vectors_padded_and_not() {
        let cases = [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg==", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ];
        for (enc, dec) in cases {
            assert_eq!(ok(enc), dec.as_bytes(), "{enc}");
            assert_eq!(ok(enc.trim_end_matches('=')), dec.as_bytes(), "{enc}");
        }
        assert_eq!(ok("+/+/"), [0xfb, 0xff, 0xbf]);
    }

    #[test]
    fn encodes_rfc_4648_vectors_and_round_trips() {
        for (enc, dec) in [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg==", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ] {
            assert_eq!(encode(dec.as_bytes()), enc);
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(decode(encode(&all).as_bytes()).unwrap(), all);
        assert_eq!(encode(&[0xfb, 0xff, 0xbf]), "+/+/");
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "Z",
            "Zg=",
            "Zg===",
            "Zm9vY",
            "=",
            "==",
            "Zg==Zg==",
            "Z===",
            "Zm8==",
            "Zh==",
            "Zm9=",
            "Zm9v-_",
            "Zm9v YmFy",
            "Zm9v\n",
        ] {
            assert_eq!(decode(bad.as_bytes()), None, "{bad:?}");
        }
    }
}
