//! Turns markdown answers into short text that can be read aloud.

use t3voice_core::{Locale, active_locale, t, tf};

/// Longest excerpt of an answer that is spoken.
pub(crate) const ANSWER_LIMIT: usize = 900;
const NAME_LIMIT: usize = 80;

/// Plain text without code blocks, markup, links and ids. The flag tells
/// whether something with content (code, a table) was left out.
pub(crate) fn plain(markdown: &str) -> (String, bool) {
    plain_for(active_locale(), markdown)
}

pub(crate) fn plain_for(locale: Locale, markdown: &str) -> (String, bool) {
    let mut out: Vec<String> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut dropped = false;
    for line in markdown.lines() {
        let line = line.trim();
        let marker = ["```", "~~~"].into_iter().find(|m| line.starts_with(m));
        match (fence, marker) {
            (Some(open), Some(m)) if open == m => fence = None,
            (Some(_), _) => {}
            (None, Some(m)) => {
                fence = Some(m);
                dropped = true;
            }
            (None, None) if line.starts_with('|') => dropped = true,
            (None, None) => {
                let text = inline(locale, strip_block_marker(line));
                // Rules such as `---` have nothing to say.
                if text.chars().any(char::is_alphanumeric) {
                    let ends =
                        text.ends_with(['.', '!', '?', ':', ';', ',', '…', '。', '！', '？']);
                    out.push(if ends { text } else { format!("{text}.") });
                }
            }
        }
    }
    (out.join(" "), dropped)
}

fn strip_block_marker(line: &str) -> &str {
    let mut line = line.trim_start_matches(['>', ' ']);
    let heading = line.trim_start_matches('#');
    if heading.len() < line.len() && heading.starts_with(' ') {
        line = heading.trim_start();
    }
    for bullet in ["- [ ] ", "- [x] ", "- ", "* ", "+ ", "• "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return rest;
        }
    }
    line
}

fn inline(locale: Locale, line: &str) -> String {
    let mut text = String::new();
    let mut rest = line;
    while let Some(at) = rest.find('[') {
        let (before, tail) = rest.split_at(at);
        let link = tail
            .split_once("](")
            .and_then(|(label, after)| Some((&label[1..], after.split_once(')')?.1)));
        match link {
            Some((label, after)) if !label.contains(['[', ']']) => {
                text.push_str(before.strip_suffix('!').unwrap_or(before));
                text.push_str(label);
                rest = after;
            }
            _ => {
                text.push_str(before);
                text.push('[');
                rest = &tail[1..];
            }
        }
    }
    text.push_str(rest);
    text.replace(['*', '`'], "")
        .replace("__", "")
        .replace("~~", "")
        .split_whitespace()
        .filter_map(|word| speakable_word(locale, word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Replaces web addresses and drops ids, which are useless when spoken.
fn speakable_word(locale: Locale, word: &str) -> Option<String> {
    let core = word.trim_matches(|c: char| !c.is_alphanumeric());
    if core.starts_with("http://") || core.starts_with("https://") {
        return Some(t(locale, "speech.link").into());
    }
    let hex = core.chars().filter(char::is_ascii_hexdigit).count();
    let dashes = core.chars().filter(|c| *c == '-').count();
    let id = hex >= 20
        && hex + dashes == core.chars().count()
        && core.chars().any(|c| c.is_ascii_digit());
    (!id).then(|| word.to_owned())
}

/// At most `limit` characters, preferably ending at a sentence. The flag tells
/// whether text was cut off.
pub(crate) fn shorten(text: &str, limit: usize) -> (String, bool) {
    if text.chars().count() <= limit {
        return (text.to_owned(), false);
    }
    let head: String = text.chars().take(limit - 1).collect();
    let sentence = head
        .char_indices()
        .filter(|(at, c)| {
            matches!(c, '.' | '!' | '?' | '。' | '！' | '？')
                && (matches!(c, '。' | '！' | '？') || head[at + c.len_utf8()..].starts_with(' '))
        })
        .map(|(at, c)| at + c.len_utf8())
        .next_back()
        .filter(|end| *end >= head.len() / 2);
    let short = match sentence {
        Some(end) => head[..end].to_owned(),
        None => {
            let end = head.rfind(' ').unwrap_or(head.len());
            format!("{}…", head[..end].trim_end_matches([',', ';', ':']))
        }
    };
    (short, true)
}

/// The spoken beginning of an answer, saying so when it is not all of it.
pub(crate) fn answer_for(locale: Locale, markdown: &str) -> String {
    let (text, dropped) = plain_for(locale, markdown);
    let (text, cut) = shorten(&text, ANSWER_LIMIT);
    match (text.is_empty(), dropped || cut) {
        (true, _) => t(locale, "speech.code_only").into(),
        (false, true) => tf(locale, "speech.full_in_t3", &[("text", &text)]),
        (false, false) => text,
    }
}

/// A title or project name within a sentence.
pub(crate) fn name_for(locale: Locale, text: &str) -> String {
    let text = shorten(&inline(locale, text), NAME_LIMIT).0;
    if text.is_empty() {
        t(locale, "speech.unnamed").into()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_becomes_plain_speech() {
        let (text, dropped) = plain_for(
            Locale::Nl,
            "## Klaar\n\nDe **fix** zit in [`http.ts`](/a/b.ts:4) en `run()`.\n\n- Eerste punt\n- [ ] Tweede\n\n---\n```rust\nlet x = 1;\n```\n| a | b |\nZie https://example.com/x voor thread 00000000-0000-4000-8000-000000000001.",
        );
        assert_eq!(
            text,
            "Klaar. De fix zit in http.ts en run(). Eerste punt. Tweede. Zie een link voor thread."
        );
        assert!(dropped);
        assert_eq!(
            plain_for(Locale::En, "See https://example.com/x").0,
            "See a link."
        );
        assert_eq!(
            plain_for(Locale::Nl, "a [b] c_d 3 - 2"),
            ("a [b] c_d 3 - 2.".into(), false)
        );
    }

    #[test]
    fn long_answers_stop_at_a_sentence_and_say_so() {
        let spoken = answer_for(Locale::Nl, &"Dit is een zin met é. ".repeat(100));
        assert!(spoken.ends_with("é. Het volledige antwoord staat in T3 Code."));
        assert!(spoken.chars().count() < ANSWER_LIMIT + 50);
        assert!(answer_for(Locale::Nl, &"x".repeat(2000)).contains('…'));
        assert_eq!(answer_for(Locale::Nl, "Kort."), "Kort.");
        assert!(answer_for(Locale::Nl, "```\ncode\n```").contains("staat in T3 Code"));
        assert!(answer_for(Locale::En, "```\ncode\n```").contains("is in T3 Code"));
    }
}
