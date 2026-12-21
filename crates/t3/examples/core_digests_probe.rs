//! Drives Voice's real Core digest consumer against a running Core, for the
//! cross-repo locale integration test. Never reads the Keychain.
//!
//! Reads one step per stdin line: `{"label","baseUrl","credential",
//! "environmentId","locale","threads":[{"threadId","updatedAt","snippet"}]}`,
//! and answers each with one JSON line on stdout, so the caller can restart
//! Core between steps. One [`ThreadIndex`] lives across all steps, like
//! Voice's index cache across a language switch. Each step does what the app's index sync does with
//! central summaries: expire cards of another summarizer context, fetch the
//! cards through [`CoreClient::summary_cards`], replace every card with the
//! accepted ones (none when Core fails) and read the effective summary.

use serde::Deserialize;
use std::io::{BufRead as _, Write as _};
use std::process::ExitCode;
use t3voice_core::Locale;
use t3voice_t3::core_api::{CoreBaseUrl, CoreClient, CoreClientConfig, CoreCredential};
use t3voice_t3::{IndexedThread, ThreadIndex, summary_context_key};

const MODEL: &str = "gpt-6-luna";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    label: String,
    base_url: String,
    credential: String,
    environment_id: String,
    locale: String,
    threads: Vec<PlannedThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlannedThread {
    thread_id: String,
    updated_at: String,
    snippet: String,
}

fn indexed(planned: &PlannedThread) -> Result<IndexedThread, String> {
    serde_json::from_value(serde_json::json!({
        "thread_id": planned.thread_id,
        "title": "Synthetic thread",
        "status": "idle",
        "updated_at": planned.updated_at,
        "last_read_updated_at": planned.updated_at,
        "last_message_snippet": planned.snippet,
    }))
    .map_err(|_| "invalid planned thread".to_owned())
}

/// Keeps the cards of threads whose `updated_at` did not move, as a reloaded
/// index cache does, and takes every other field from the step.
fn carried_index(previous: ThreadIndex, step: &Step) -> Result<ThreadIndex, String> {
    let mut threads = Vec::with_capacity(step.threads.len());
    for planned in &step.threads {
        let mut thread = indexed(planned)?;
        thread.card = previous
            .threads
            .iter()
            .find(|old| old.thread_id == thread.thread_id && old.updated_at == thread.updated_at)
            .and_then(|old| old.card.clone());
        threads.push(thread);
    }
    Ok(ThreadIndex {
        threads,
        ..previous
    })
}

async fn run_step(index: &mut ThreadIndex, step: &Step) -> Result<serde_json::Value, String> {
    let locale = Locale::parse(&step.locale)
        .filter(|parsed| parsed.code() == step.locale)
        .ok_or_else(|| format!("unsupported plan locale for step {}", step.label))?;
    let context = summary_context_key(
        &format!("core|{}|{}", step.base_url, step.environment_id),
        MODEL,
        &format!("digest-v1|{}", locale.code()),
        None,
    );
    let carried_before = index.threads.iter().filter(|t| t.card.is_some()).count();
    let expired = index.expire_cards_for_context(Some(&context));
    let base = CoreBaseUrl::parse(&step.base_url).map_err(|_| "invalid base url".to_owned())?;
    let client = CoreClient::new(CoreClientConfig::new(base)).map_err(|e| e.kind().to_owned())?;
    let credential =
        CoreCredential::parse(&step.credential).ok_or_else(|| "invalid credential".to_owned())?;
    let fetched = client
        .summary_cards(
            &credential,
            &step.environment_id,
            &index.threads,
            &context,
            locale,
        )
        .await;
    for thread in &mut index.threads {
        thread.card = None;
    }
    let (error, accepted, mismatches, unspecified) = match fetched {
        Ok(result) => {
            let counts = (result.language_mismatches, result.unspecified_language);
            let applied = index.apply_cards_for_context(result.cards, &[], Some(&context));
            (None, applied, counts.0, counts.1)
        }
        Err(error) => (Some(error.kind()), 0, 0, 0),
    };
    let threads: Vec<_> = index
        .threads
        .iter()
        .map(|thread| {
            serde_json::json!({
                "threadId": thread.thread_id,
                "cardGoal": thread.card.as_ref().map(|card| card.goal.clone()),
                "cardLanguage": thread.card.as_ref().and_then(|card| card.language.clone()),
                "effectiveSummary": thread.effective_summary(),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "label": step.label,
        "locale": locale.code(),
        "carriedBefore": carried_before,
        "expiredByContext": expired,
        "error": error,
        "accepted": accepted,
        "languageMismatches": mismatches,
        "unspecifiedLanguage": unspecified,
        "threads": threads,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut index = ThreadIndex::default();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else {
            eprintln!("core_digests_probe: unreadable stdin");
            return ExitCode::FAILURE;
        };
        let Ok(step) = serde_json::from_str::<Step>(&line) else {
            eprintln!("core_digests_probe: invalid step");
            return ExitCode::FAILURE;
        };
        let outcome = match carried_index(std::mem::take(&mut index), &step) {
            Ok(next) => {
                index = next;
                run_step(&mut index, &step).await
            }
            Err(error) => Err(error),
        };
        match outcome {
            Ok(answer) => {
                let mut out = std::io::stdout().lock();
                if writeln!(out, "{answer}")
                    .and_then(|()| out.flush())
                    .is_err()
                {
                    return ExitCode::FAILURE;
                }
            }
            Err(error) => {
                eprintln!("core_digests_probe: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
