/// Minimum character length for an indexed `[token]` span.
pub const MIN_BRACKETED_TOKEN_LEN: usize = 4;
/// Maximum character length for an indexed `[token]` span.
pub const MAX_BRACKETED_TOKEN_LEN: usize = 64;
/// Maximum ASCII alphabetic prefix length before `_` or `-` for emitting an unprefixed alias.
const MAX_PLATFORM_PREFIX_LEN: usize = 6;

/// Visit every valid `[token]` span (and any unprefixed alias such as `dQw4w9WgXcQ` from
/// `[yt_dQw4w9WgXcQ]`) embedded in a single terminal filename.
///
/// The same scanner drives index construction and query-time case-sensitive verification so
/// indexing and matching never diverge.
pub fn for_each_bracketed_token(file_name: &str, mut visit: impl FnMut(&str)) {
    let bytes = file_name.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != b'[' {
            index += 1;
            continue;
        }

        let start = index + 1;
        let mut end = start;
        let mut valid = true;
        let mut closed = false;

        while end < bytes.len() {
            let byte = bytes[end];
            if byte == b']' {
                closed = true;
                break;
            }
            if byte == b'[' {
                // Restart scanning from the inner `[` so `[outer [yt_abc12345678]]` still indexes
                // the inner valid token.
                valid = false;
                break;
            }
            if !is_valid_token_byte(byte) {
                valid = false;
            }
            end += 1;
        }

        if closed {
            let token_len = end - start;
            if valid
                && (MIN_BRACKETED_TOKEN_LEN..=MAX_BRACKETED_TOKEN_LEN).contains(&token_len)
                && let Some(token) = file_name.get(start..end)
            {
                visit(token);
                if let Some(alias) = strip_platform_prefix(token) {
                    visit(alias);
                }
            }
            index = end + 1;
        } else if end < bytes.len() && bytes[end] == b'[' {
            index = end;
        } else {
            break;
        }
    }
}

/// Normalize a user-supplied bracketed token needle by stripping optional outer `[` and `]`.
#[must_use]
pub fn strip_outer_brackets(needle: &str) -> &str {
    needle
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(needle)
}

/// Verify whether a terminal filename contains a bracketed token matching `needle`.
#[must_use]
pub fn terminal_matches_bracketed_token(
    display_terminal: &str,
    raw_needle: &str,
    case_sensitive: bool,
) -> bool {
    let needle = strip_outer_brackets(raw_needle);
    if needle.is_empty() {
        return false;
    }

    let mut matched = false;
    for_each_bracketed_token(display_terminal, |token| {
        if matched {
            return;
        }
        matched = if case_sensitive {
            token == needle
        } else {
            token.eq_ignore_ascii_case(needle)
        };
    });
    matched
}

fn is_valid_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':')
}

fn strip_platform_prefix(token: &str) -> Option<&str> {
    let bytes = token.as_bytes();
    let max_sep = bytes.len().min(MAX_PLATFORM_PREFIX_LEN + 1);
    for sep in 1..max_sep {
        let byte = bytes[sep];
        if byte == b'_' || byte == b'-' {
            let prefix = &bytes[..sep];
            let suffix = &token[sep + 1..];
            if prefix.iter().all(u8::is_ascii_alphabetic) && suffix.len() >= MIN_BRACKETED_TOKEN_LEN
            {
                return Some(suffix);
            }
            return None;
        }
        if !byte.is_ascii_alphabetic() {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::for_each_bracketed_token;
    use super::strip_outer_brackets;
    use super::terminal_matches_bracketed_token;

    fn collect_tokens(file_name: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        for_each_bracketed_token(file_name, |token| tokens.push(token.to_owned()));
        tokens
    }

    #[test]
    fn extracts_raw_and_prefixed_media_tokens_with_aliases() {
        assert_eq!(
            collect_tokens("Video Title [yt_dQw4w9WgXcQ].mkv"),
            vec!["yt_dQw4w9WgXcQ", "dQw4w9WgXcQ"]
        );
        assert_eq!(
            collect_tokens("Legacy Title [dQw4w9WgXcQ].mp4"),
            vec!["dQw4w9WgXcQ"]
        );
        assert_eq!(
            collect_tokens("20261225T050000Z.dl.completed.[x_1893204912345678901].json"),
            vec!["x_1893204912345678901", "1893204912345678901"]
        );
        assert_eq!(
            collect_tokens("Clip [ig_C8xYz_12345].mp4"),
            vec!["ig_C8xYz_12345", "C8xYz_12345"]
        );
    }

    #[test]
    fn skips_short_or_whitespace_brackets_and_handles_nested_open_bracket() {
        assert_eq!(collect_tokens("file [ab].txt"), Vec::<String>::new());
        assert_eq!(
            collect_tokens("file [not a token].txt"),
            Vec::<String>::new()
        );
        assert_eq!(
            collect_tokens("outer [title [yt_abc123def45]].mkv"),
            vec!["yt_abc123def45", "abc123def45"]
        );
    }

    #[test]
    fn verifies_case_sensitive_and_case_insensitive_matches() {
        assert!(terminal_matches_bracketed_token(
            "Title [yt_dQw4w9WgXcQ].mkv",
            "dQw4w9WgXcQ",
            true
        ));
        assert!(terminal_matches_bracketed_token(
            "Title [yt_dQw4w9WgXcQ].mkv",
            "[yt_dQw4w9WgXcQ]",
            true
        ));
        assert!(!terminal_matches_bracketed_token(
            "Title [yt_dQw4w9WgXcQ].mkv",
            "dqw4w9wgxcq",
            true
        ));
        assert!(terminal_matches_bracketed_token(
            "Title [yt_dQw4w9WgXcQ].mkv",
            "dqw4w9wgxcq",
            false
        ));
        assert!(!terminal_matches_bracketed_token(
            "Title [yt_dQw4w9WgXcQ_extra].mkv",
            "dQw4w9WgXcQ",
            true
        ));
        assert_eq!(strip_outer_brackets("[yt_abc1]"), "yt_abc1");
        assert_eq!(strip_outer_brackets("yt_abc1"), "yt_abc1");
    }
}
