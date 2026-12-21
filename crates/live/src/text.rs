//! Splitting updates to fit the 500-token limit per append, and keeping
//! secrets out of messages.

/// The server limit is 500. Counting is an estimate, so stay well below it.
pub const APPEND_TOKEN_BUDGET: usize = 400;

/// Scale factor for [`cost`]: units are fifths of a token.
///
/// Every UTF-8 byte costs at least 4/5 of a token (`is_ascii_lowercase`), other
/// ASCII bytes cost 1 full token (`5`), and every non-ASCII character costs
/// `len_utf8()` full tokens (`len_utf8() * 5`). Because any byte-level BPE
/// tokenizer (including `o200k_base` and `cl100k_base`) emits at most 1 token
/// per UTF-8 byte, any string with `estimated_tokens(s) <= 400` (`weight <= 2000`)
/// is mathematically bounded to at most `2000 / 4 = 500` UTF-8 bytes and
/// therefore at most 500 BPE tokens on any Unicode or adversarial ASCII input.
const TOKEN_SCALE: usize = 5;

fn cost(c: char) -> usize {
    if c.is_ascii_lowercase() {
        4
    } else if c.is_ascii() {
        TOKEN_SCALE
    } else {
        c.len_utf8() * TOKEN_SCALE
    }
}

fn weight(text: &str) -> usize {
    text.chars().map(cost).sum()
}

/// Conservative token estimate for append budgeting. Guarantees that any string
/// with `estimated_tokens(text) <= APPEND_TOKEN_BUDGET` has at most 500 UTF-8
/// bytes and therefore cannot exceed the 500-token server limit under any
/// byte-level BPE tokenizer (`o200k_base`, `cl100k_base`, etc.).
pub fn estimated_tokens(text: &str) -> usize {
    weight(text).div_ceil(TOKEN_SCALE)
}

/// Fits `text` into a single append within `max_tokens` (never splitting into
/// multiple messages). Truncates cleanly at a line boundary when it preserves a
/// substantial prefix, otherwise at a sentence end, whitespace, or character
/// boundary.
pub fn fit_single_append(text: &str, max_tokens: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_tokens == 0 {
        return String::new();
    }
    let budget = max_tokens.saturating_mul(TOKEN_SCALE);
    if weight(trimmed) <= budget {
        return trimmed.to_owned();
    }
    let mut used = 0;
    let mut last_line: Option<(usize, usize)> = None;
    let mut last_sentence: Option<usize> = None;
    let mut last_space: Option<usize> = None;
    let mut hard = 0;
    let mut previous = ' ';
    for (i, c) in trimmed.char_indices() {
        // `trimmed[..i]` has weight `used <= budget`, so a whitespace boundary
        // right at `i` is always valid even when `c` itself overflows `budget`.
        if c.is_whitespace() && i > 0 {
            last_space = Some(i);
            if c == '\n' {
                last_line = Some((i, used));
                last_sentence = Some(i);
            } else if matches!(previous, '.' | '!' | '?' | '…' | ';' | ':') {
                last_sentence = Some(i);
            }
        }
        let c_cost = cost(c);
        if used + c_cost > budget {
            hard = i;
            break;
        }
        used += c_cost;
        previous = c;
        hard = i + c.len_utf8();
    }
    let cut = match last_line {
        Some((line_end, line_weight)) if line_weight >= budget / 3 => line_end,
        _ => last_sentence
            .or_else(|| last_line.map(|(end, _)| end))
            .or(last_space)
            .unwrap_or(hard),
    };
    trimmed[..cut].trim_end().to_owned()
}

/// Splits `text` into pieces that each fit one append: at sentence ends, else at
/// whitespace, else anywhere. Nothing but whitespace between pieces is lost.
pub fn split_for_append(text: &str) -> Vec<String> {
    split(text, APPEND_TOKEN_BUDGET * TOKEN_SCALE)
}

fn split(text: &str, budget: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut rest = text.trim();
    while weight(rest) > budget {
        let mut used = 0;
        let mut sentence = None;
        let mut space = None;
        let mut hard = rest.len();
        let mut previous = ' ';
        for (i, c) in rest.char_indices() {
            used += cost(c);
            if used > budget {
                hard = i;
                break;
            }
            if c.is_whitespace() && i > 0 {
                space = Some(i);
                if c == '\n' || matches!(previous, '.' | '!' | '?' | '…' | ';' | ':') {
                    sentence = Some(i);
                }
            }
            previous = c;
        }
        let cut = sentence.or(space).unwrap_or(hard);
        pieces.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        pieces.push(rest.to_owned());
    }
    pieces
}

/// Makes a server message safe to show: no API key (also not a masked or partial
/// one), no control characters, bounded length.
pub fn sanitize(message: &str, api_key: &str) -> String {
    let message = if api_key.is_empty() {
        message.to_owned()
    } else {
        message.replace(api_key, "[verborgen]")
    };
    let words: Vec<&str> = message
        .split_whitespace()
        .map(|word| {
            if word.contains("sk-") || word.eq_ignore_ascii_case("bearer") {
                "[verborgen]"
            } else {
                word
            }
        })
        .collect();
    let mut text = words.join(" ");
    if let Some((end, _)) = text.char_indices().nth(300) {
        text.truncate(end);
        text.push('…');
    }
    text
}

/// A machine-readable code from a server, or nothing when it is not one.
pub fn safe_code(code: &str) -> Option<&str> {
    (!code.is_empty()
        && code.len() <= 64
        && !code.starts_with("sk-")
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
    .then_some(code)
}

/// The API key may only travel over TLS, or to this machine (tests).
pub fn is_safe_target(url: &str, secure_scheme: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    url.scheme() == secure_scheme
        || matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn squash(text: &str) -> String {
        text.split_whitespace().collect()
    }

    #[test]
    fn short_text_stays_whole() {
        assert_eq!(
            split_for_append("  Klaar. Alles werkt. "),
            ["Klaar. Alles werkt."]
        );
        assert!(split_for_append(" \n").is_empty());
    }

    #[test]
    fn long_text_splits_at_sentence_ends_without_loss() {
        let text = "De build is geslaagd en alle tests zijn groen. ".repeat(80);
        let pieces = split_for_append(&text);
        assert!(pieces.len() > 1);
        for piece in &pieces {
            assert!(piece.ends_with("groen.") && piece.starts_with("De build"));
            assert!(weight(piece) <= APPEND_TOKEN_BUDGET * TOKEN_SCALE);
            assert!(piece.len() <= 500);
        }
        assert_eq!(squash(&pieces.join(" ")), squash(&text));
    }

    #[test]
    fn text_without_sentences_or_spaces_still_fits() {
        for text in [
            "woord ".repeat(900),
            "x".repeat(5000),
            "日本語🙂".repeat(400),
        ] {
            let pieces = split_for_append(&text);
            assert!(
                pieces
                    .iter()
                    .all(|p| weight(p) <= APPEND_TOKEN_BUDGET * TOKEN_SCALE && p.len() <= 500)
            );
            assert_eq!(squash(&pieces.concat()), squash(&text));
        }
    }

    #[test]
    fn fit_single_append_truncates_cleanly_within_token_budget() {
        assert_eq!(fit_single_append("  \n  ", APPEND_TOKEN_BUDGET), "");
        assert_eq!(fit_single_append("Kort overzicht.", 0), "");
        assert_eq!(
            fit_single_append("  Kort overzicht. ", APPEND_TOKEN_BUDGET),
            "Kort overzicht."
        );

        let lines: String = (1..=30)
            .map(|i| {
                format!(
                    "- [wacht op jou] Project {i} / Thread {i} (waiting): Beantwoord de open vraag over caching."
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fitted = fit_single_append(&lines, APPEND_TOKEN_BUDGET);
        assert!(estimated_tokens(&fitted) <= APPEND_TOKEN_BUDGET);
        assert!(fitted.len() <= 500);
        assert!(fitted.ends_with("caching."));
        assert!(fitted.lines().count() >= 4);

        let paragraph = "De build is geslaagd en alle tests zijn groen. ".repeat(80);
        let fitted_para = fit_single_append(&paragraph, APPEND_TOKEN_BUDGET);
        assert!(estimated_tokens(&fitted_para) <= APPEND_TOKEN_BUDGET);
        assert!(fitted_para.len() <= 500);
        assert!(fitted_para.ends_with("groen."));

        // Regression: Latin-Extended (U+0080..U+024F), CJK, emoji, and
        // adversarial ASCII must stay strictly within 500 UTF-8 bytes
        // (the byte-level BPE upper bound for 500 tokens).
        let latin_ext = "ǿǄƀ£§©±µ¶¼¿ÆÐÞßþéëïöü".repeat(35);
        for extreme in [
            latin_ext,
            "aBcDeFgHiJkLmNoPqRsTuVwXyZ".repeat(40),
            "woord ".repeat(900),
            "x".repeat(5000),
            "日本語🙂".repeat(400),
        ] {
            let fitted = fit_single_append(&extreme, APPEND_TOKEN_BUDGET);
            assert!(!fitted.is_empty());
            assert!(estimated_tokens(&fitted) <= APPEND_TOKEN_BUDGET);
            assert!(
                fitted.len() <= 500,
                "UTF-8 byte length {} exceeds BPE 500-token upper bound",
                fitted.len()
            );
        }
    }

    #[test]
    fn keys_never_survive() {
        let text = sanitize(
            "Incorrect API key provided: sk-ab***yz. (secret1)",
            "secret1",
        );
        assert_eq!(
            text,
            "Incorrect API key provided: [verborgen] ([verborgen])"
        );
        assert_eq!(safe_code("sk-abc"), None);
        assert_eq!(safe_code("invalid_api_key"), Some("invalid_api_key"));
    }

    #[test]
    fn the_key_only_goes_to_tls_or_loopback() {
        assert!(is_safe_target(
            "wss://api.openai.com/v1/live/sessions",
            "wss"
        ));
        assert!(is_safe_target("ws://127.0.0.1:99/x", "wss"));
        assert!(!is_safe_target(
            "ws://api.openai.com/v1/live/sessions",
            "wss"
        ));
        assert!(!is_safe_target("http://127.0.0.1.example.com", "https"));
    }
}
