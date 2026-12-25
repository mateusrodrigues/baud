//! OSC 9;4, ConEmu's progress report, parsed into a [`ProgressReport`].
//!
//! The sequence is `ESC ] 9 ; 4 ; st ; pr ST` (or BEL), where `st` is one
//! digit and `pr` a percentage:
//!
//! | `st` | Meaning | Report |
//! |---|---|---|
//! | `0` | remove the progress | [`ProgressReport::Remove`] |
//! | `1` | set the progress to `pr` | working at `pr` (0 if absent) |
//! | `2` | error | [`ProgressReport::Error`] |
//! | `3` | indeterminate | working, no percentage |
//! | `4` | paused (shown as a warning) | working at `pr`, if given |
//!
//! A percentage over 100 is clamped to 100; one that isn't a number makes
//! the progress indeterminate. Fields after `pr` are ignored. These follow
//! libghostty-vt's parser, which is also the clients' engine, except that
//! `st` must be a single digit followed by `;` or the end. Other OSC 9
//! sequences (ConEmu's other commands, iTerm2's notifications) are not
//! progress reports.

use super::ProgressReport;

/// The OSC command number, shared with ConEmu's other `OSC 9` commands.
pub const PROGRESS_OSC_NUMBER: u32 = 9;

/// Parses an OSC body (the bytes between `ESC ]` and the terminator), or
/// returns `None` if it isn't a valid OSC 9;4 progress report.
pub fn parse_progress(body: &[u8]) -> Option<ProgressReport> {
    let rest = body.strip_prefix(b"9;4;")?;
    let (&st, rest) = rest.split_first()?;
    let pr = match rest {
        [] => None,
        [b';', pr @ ..] => Some(pr.split(|&b| b == b';').next().unwrap_or_default()),
        _ => return None,
    };
    Some(match st {
        b'0' => ProgressReport::Remove,
        b'1' => ProgressReport::Working(match pr {
            None | Some([]) => Some(0),
            Some(pr) => percent(pr),
        }),
        b'2' => ProgressReport::Error,
        b'3' => ProgressReport::Working(None),
        b'4' => ProgressReport::Working(pr.and_then(percent)),
        _ => return None,
    })
}

/// Decimal digits as a percentage, clamped to 100; `None` if `digits` is
/// empty or has anything but digits.
fn percent(digits: &[u8]) -> Option<u8> {
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = digits.iter().fold(0u32, |n, &d| {
        n.saturating_mul(10).saturating_add(u32::from(d - b'0'))
    });
    Some(value.min(100) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(body: &str) -> Option<ProgressReport> {
        parse_progress(body.as_bytes())
    }

    #[test]
    fn states_map_to_reports() {
        use ProgressReport::*;
        assert_eq!(p("9;4;0"), Some(Remove));
        assert_eq!(p("9;4;0;"), Some(Remove));
        assert_eq!(p("9;4;0;100"), Some(Remove));
        assert_eq!(p("9;4;1;30"), Some(Working(Some(30))));
        assert_eq!(p("9;4;1;7"), Some(Working(Some(7))));
        assert_eq!(p("9;4;1"), Some(Working(Some(0))));
        assert_eq!(p("9;4;1;"), Some(Working(Some(0))));
        assert_eq!(p("9;4;1;100;"), Some(Working(Some(100))));
        assert_eq!(p("9;4;1;100;whatever"), Some(Working(Some(100))));
        assert_eq!(p("9;4;2"), Some(Error));
        assert_eq!(p("9;4;2;50"), Some(Error));
        assert_eq!(p("9;4;3"), Some(Working(None)));
        assert_eq!(p("9;4;3;50"), Some(Working(None)));
        assert_eq!(p("9;4;4;40"), Some(Working(Some(40))));
        assert_eq!(p("9;4;4"), Some(Working(None)));
    }

    #[test]
    fn percentages_clamp_and_bad_ones_are_indeterminate() {
        use ProgressReport::*;
        assert_eq!(p("9;4;1;101"), Some(Working(Some(100))));
        assert_eq!(p("9;4;1;0100"), Some(Working(Some(100))));
        assert_eq!(p("9;4;1;99999999999999999999999"), Some(Working(Some(100))));
        assert_eq!(p("9;4;1;4_2"), Some(Working(None)));
        assert_eq!(p("9;4;1;-5"), Some(Working(None)));
        assert_eq!(p("9;4;1; 5"), Some(Working(None)));
    }

    #[test]
    fn other_sequences_are_not_progress() {
        for body in [
            "",
            "9",
            "9;",
            "9;4",
            "9;4;",
            "9;4;5",
            "9;4;9;10",
            "9;4;10",
            "9;4;1x",
            "9;hello",
            "9;1;100",
            "99;4;1;50",
            "19;4;1;50",
            "9 ;4;1;50",
        ] {
            assert_eq!(p(body), None, "{body:?}");
        }
    }
}
