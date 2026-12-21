use super::{CoreClient, CoreCredential, CoreError, wire};
use crate::index::{Card, IndexedThread, Urgency};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use t3voice_core::Locale;

#[derive(Deserialize)]
struct Reply {
    sources: Vec<Source>,
    content: Content,
    digests: Vec<Digest>,
}
#[derive(Deserialize)]
struct Content {
    stored: bool,
    summaries: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    environment_id: String,
    state: String,
    coverage: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    environment_id: String,
    thread_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Digest {
    thread: Key,
    updated_at: Option<String>,
    card: Option<Summary>,
    card_pending: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    goal: String,
    current_state: String,
    progress_or_blockers: Option<String>,
    expected_action: Option<String>,
    waiting_for_answer: bool,
    ready_for_review_or_settle: bool,
    urgency: Urgency,
    reason: Option<String>,
    summarized_updated_at: String,
    /// Core v1 `card.locale`: the BCP 47 tag of the language Core stored the
    /// card in. Optional and additive; Cores before localization never send it.
    #[serde(default)]
    locale: Option<String>,
}

/// Outcome of fetching Core summary cards with language verification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreDigestsResult {
    /// Cards accepted for the requested locale.
    pub cards: HashMap<String, Card>,
    /// Cards skipped because their `card.locale` is not exactly Voice's locale.
    pub language_mismatches: usize,
    /// Cards without `card.locale` (accepted only for legacy `nl`, skipped
    /// safely for other locales).
    pub unspecified_language: usize,
}

/// How a card's `card.locale` relates to the locale Voice speaks.
#[derive(Debug, PartialEq, Eq)]
enum CardLanguage {
    Matches,
    Differs,
    Unspecified,
}

impl Summary {
    /// Core spells `card.locale` as one of its canonical codes, so only that
    /// exact code (ASCII case aside) is the same language. A regional or other
    /// spelling (`nl-NL`, `pt-PT`, `zh-Hant`), an empty tag or a language Voice
    /// does not support is another language: guessing could speak the wrong one.
    fn language(&self, expected: Locale) -> CardLanguage {
        match self.locale.as_deref() {
            None => CardLanguage::Unspecified,
            Some(tag) if tag.eq_ignore_ascii_case(expected.code()) => CardLanguage::Matches,
            Some(_) => CardLanguage::Differs,
        }
    }
}

impl CoreClient {
    pub async fn summary_cards(
        &self,
        credential: &CoreCredential,
        environment: &str,
        threads: &[IndexedThread],
        context: &str,
        expected_locale: Locale,
    ) -> Result<CoreDigestsResult, CoreError> {
        if !wire::is_core_id(environment) {
            return Err(CoreError::InvalidQuery);
        }
        let eligible: Vec<_> = threads
            .iter()
            .filter(|t| t.has_fresh_read() && wire::is_core_id(&t.thread_id))
            .collect();
        let mut combined = CoreDigestsResult::default();
        for batch in eligible.chunks(50) {
            let keys: Vec<_> = batch
                .iter()
                .map(|t| serde_json::json!({"environmentId":environment,"threadId":t.thread_id}))
                .collect();
            let body = serde_json::to_vec(&serde_json::json!({"threads":keys}))
                .map_err(|_| CoreError::InvalidQuery)?;
            let data = self.digest_body(credential, body, expected_locale).await?;
            let part = parse(&data, environment, batch, context, expected_locale)?;
            combined.cards.extend(part.cards);
            combined.language_mismatches += part.language_mismatches;
            combined.unspecified_language += part.unspecified_language;
        }
        Ok(combined)
    }
}

fn parse(
    data: &[u8],
    environment: &str,
    batch: &[&IndexedThread],
    context: &str,
    expected_locale: Locale,
) -> Result<CoreDigestsResult, CoreError> {
    let reply: Reply = serde_json::from_slice(data).map_err(|_| CoreError::Malformed)?;
    if !reply.content.stored
        || !reply.content.summaries
        || !reply.sources.iter().any(|s| {
            s.environment_id == environment && s.state == "online" && s.coverage == "complete"
        })
    {
        return Err(CoreError::Inconsistent);
    }
    let mut seen = HashSet::new();
    let mut result = CoreDigestsResult::default();
    for digest in reply.digests {
        let id = digest.thread.thread_id;
        let thread = batch
            .iter()
            .find(|t| t.thread_id == id)
            .ok_or(CoreError::Inconsistent)?;
        if digest.thread.environment_id != environment || !seen.insert(id.clone()) {
            return Err(CoreError::Inconsistent);
        }
        let Some(c) = digest.card else { continue };
        if digest.card_pending
            || digest.updated_at.as_deref() != Some(&thread.updated_at)
            || c.summarized_updated_at != thread.updated_at
            || thread.updated_at.is_empty()
        {
            continue;
        }
        let card_language = match c.language(expected_locale) {
            CardLanguage::Matches => Some(expected_locale.code().to_owned()),
            CardLanguage::Differs => {
                result.language_mismatches += 1;
                continue;
            }
            CardLanguage::Unspecified => {
                result.unspecified_language += 1;
                // Cores before localization wrote Dutch cards without a tag.
                // Accept them only when Voice speaks Dutch; for every other
                // locale fall back to Voice's own thread data.
                if expected_locale != Locale::Nl {
                    continue;
                }
                None
            }
        };
        let mut state = c.current_state;
        if let Some(extra) = c
            .progress_or_blockers
            .filter(|s| !s.is_empty() && *s != state)
        {
            state.push(' ');
            state.push_str(&extra);
        }
        result.cards.insert(
            id,
            Card {
                goal: c.goal,
                state,
                action_for_owner: c.expected_action,
                waiting_for_answer: c.waiting_for_answer,
                ready_for_review_or_settle: c.ready_for_review_or_settle,
                urgency: c.urgency,
                reason: c.reason.unwrap_or_default(),
                summarized_updated_at: c.summarized_updated_at,
                summarized_context: Some(context.into()),
                summarized_fingerprint: Some(thread.summary_fingerprint()),
                language: card_language,
            },
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::ThreadIndex;
    use serde_json::json;

    #[test]
    fn only_a_current_card_from_the_right_machine_enters_triage() {
        let thread: IndexedThread = serde_json::from_value(json!({"thread_id":"a","title":"Export","status":"done","updated_at":"v2","last_read_updated_at":"v2","last_message_snippet":"fallback"})).unwrap();
        let mut reply = json!({"content":{"stored":true,"summaries":true},"sources":[{"environmentId":"local","state":"online","coverage":"complete"}],
        "digests":[{"thread":{"environmentId":"local","threadId":"a"},"updatedAt":"v2","cardPending":false,"card":{
            "summarizedUpdatedAt":"v2","goal":"Export","currentState":"Built","progressOrBlockers":"Tests passed","expectedAction":"Review",
            "waitingForAnswer":false,"readyForReviewOrSettle":true,"urgency":"medium","reason":null,"locale":"en"}}]});
        let read = |v: &serde_json::Value, locale: Locale| {
            parse(
                &serde_json::to_vec(v).unwrap(),
                "local",
                &[&thread],
                "central",
                locale,
            )
        };
        let mut index = ThreadIndex {
            threads: vec![thread.clone()],
            ..Default::default()
        };
        let en = read(&reply, Locale::En).unwrap();
        assert_eq!(en.language_mismatches, 0);
        assert_eq!(en.cards["a"].language.as_deref(), Some("en"));
        assert_eq!(
            index.apply_cards_for_context(en.cards, &[], Some("central")),
            1
        );
        assert_eq!(
            index.threads[0].effective_summary(),
            Some("Built Tests passed")
        );
        index.expire_cards_for_context(Some("other"));
        assert_eq!(index.threads[0].effective_summary(), Some("fallback"));
        reply["digests"][0]["card"]["summarizedUpdatedAt"] = json!("v1");
        assert!(read(&reply, Locale::En).unwrap().cards.is_empty());
        reply["digests"][0]["thread"]["environmentId"] = json!("other");
        assert_eq!(read(&reply, Locale::En), Err(CoreError::Inconsistent));
    }

    #[test]
    fn only_the_exact_card_locale_is_the_same_language() {
        let thread: IndexedThread = serde_json::from_value(json!({
            "thread_id":"a","title":"Export","status":"done","updated_at":"v2",
            "last_read_updated_at":"v2","last_message_snippet":"fallback"
        }))
        .unwrap();
        let reply = |locale: Option<&str>| {
            let mut card = json!({
                "summarizedUpdatedAt":"v2","goal":"Export","currentState":"Klaar",
                "progressOrBlockers":null,"expectedAction":"Review","waitingForAnswer":false,
                "readyForReviewOrSettle":true,"urgency":"medium","reason":"Klaar"
            });
            if let Some(tag) = locale {
                card["locale"] = json!(tag);
            }
            serde_json::to_vec(&json!({
                "content":{"stored":true,"summaries":true},
                "sources":[{"environmentId":"local","state":"online","coverage":"complete"}],
                "digests":[{"thread":{"environmentId":"local","threadId":"a"},"updatedAt":"v2","cardPending":false,"card":card}]
            }))
            .unwrap()
        };
        let read = |locale: Option<&str>, voice: Locale| {
            parse(&reply(locale), "local", &[&thread], "ctx", voice).unwrap()
        };

        for voice in Locale::ALL {
            let same = read(Some(voice.code()), voice);
            assert_eq!(same.cards["a"].language.as_deref(), Some(voice.code()));
            assert_eq!(
                (same.language_mismatches, same.unspecified_language),
                (0, 0)
            );
            let shouted = read(Some(&voice.code().to_ascii_uppercase()), voice);
            assert_eq!(shouted.cards.len(), 1, "{voice:?}");
            for other in Locale::ALL.into_iter().filter(|other| *other != voice) {
                let foreign = read(Some(other.code()), voice);
                assert!(foreign.cards.is_empty(), "{other:?} card for {voice:?}");
                assert_eq!(foreign.language_mismatches, 1);
            }
        }

        for (tag, voice) in [
            ("nl-NL", Locale::Nl),
            ("pt-PT", Locale::PtBr),
            ("pt", Locale::PtBr),
            ("zh-Hant", Locale::Zh),
            ("it", Locale::En),
            ("", Locale::Nl),
            (" nl", Locale::Nl),
        ] {
            let other = read(Some(tag), voice);
            assert!(
                other.cards.is_empty(),
                "{tag:?} must not count as {voice:?}"
            );
            assert_eq!(
                (other.language_mismatches, other.unspecified_language),
                (1, 0)
            );
        }

        let legacy_nl = read(None, Locale::Nl);
        assert_eq!(legacy_nl.cards.len(), 1);
        assert_eq!(legacy_nl.cards["a"].language, None);
        assert_eq!(legacy_nl.unspecified_language, 1);
        for voice in Locale::ALL.into_iter().filter(|l| *l != Locale::Nl) {
            let legacy = read(None, voice);
            assert!(legacy.cards.is_empty(), "untagged card for {voice:?}");
            assert_eq!(
                (legacy.language_mismatches, legacy.unspecified_language),
                (0, 1)
            );
        }
    }

    #[test]
    fn response_level_language_hints_are_not_the_contract() {
        let thread: IndexedThread = serde_json::from_value(json!({
            "thread_id":"a","title":"Export","status":"done","updated_at":"v2",
            "last_read_updated_at":"v2","last_message_snippet":"fallback"
        }))
        .unwrap();
        let body = serde_json::to_vec(&json!({
            "content":{"stored":true,"summaries":true,"locale":"de","summaryLocale":"de"},
            "sources":[{"environmentId":"local","state":"online","coverage":"complete"}],
            "digests":[{"thread":{"environmentId":"local","threadId":"a"},"updatedAt":"v2","cardPending":false,"card":{
                "summarizedUpdatedAt":"v2","goal":"Export","currentState":"Klaar","progressOrBlockers":null,
                "expectedAction":null,"waitingForAnswer":false,"readyForReviewOrSettle":false,
                "urgency":"low","reason":"Klaar","language":"de"}}]
        }))
        .unwrap();
        let de = parse(&body, "local", &[&thread], "ctx", Locale::De).unwrap();
        assert!(de.cards.is_empty());
        assert_eq!(de.unspecified_language, 1);
    }
}
