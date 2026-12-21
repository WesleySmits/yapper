//! Follows a thread until its agent is done and puts the outcome in a short
//! spoken text in the active locale.

use crate::client::{ThreadAddress, read_digest};
use crate::host::ToolServer;
use crate::speech;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use t3voice_core::{Error, Locale, ThreadDigest, Update, UpdateSink, t, tf};
use tokio::time::Instant;

const POLL_EVERY: Duration = Duration::from_secs(3);
const FOLLOW_UP_LIMIT: Duration = Duration::from_secs(10 * 60);
/// A just-sent message may need a moment before the thread shows as working.
const START_GRACE: Duration = Duration::from_secs(20);
const MAX_READ_FAILURES: u32 = 5;

/// Which follow-up is in charge of each thread. A newer one takes over, so a
/// thread is never reported by two at the same time.
#[derive(Default)]
pub(crate) struct Follows(Mutex<Register>);

#[derive(Default)]
struct Register {
    last: u64,
    active: HashMap<String, u64>,
}

impl Follows {
    fn register(&self) -> MutexGuard<'_, Register> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn begin(&self, thread_id: &str) -> u64 {
        let mut register = self.register();
        register.last += 1;
        let turn = register.last;
        register.active.insert(thread_id.to_owned(), turn);
        turn
    }

    fn in_charge(&self, thread_id: &str, turn: u64) -> bool {
        self.register().active.get(thread_id) == Some(&turn)
    }

    /// Whether `turn` was still in charge, and so may report.
    fn finish(&self, thread_id: &str, turn: u64) -> bool {
        let mut register = self.register();
        let in_charge = register.active.get(thread_id) == Some(&turn);
        if in_charge {
            register.active.remove(thread_id);
        }
        in_charge
    }
}

/// Reports the thread's answer once its turn ends. `before` is the newest
/// answer from before this turn, so that it is never presented as new.
pub(crate) fn follow(
    server: Arc<dyn ToolServer>,
    follows: Arc<Follows>,
    locale: Locale,
    environment: Option<String>,
    thread_id: String,
    before: Option<String>,
    sink: Arc<dyn UpdateSink>,
) {
    let turn = follows.begin(&thread_id);
    tokio::spawn(async move {
        let address = ThreadAddress {
            environment: environment.as_deref(),
            id: &thread_id,
        };
        let current = || follows.in_charge(&thread_id, turn);
        if let Some(text) = watch(
            server.as_ref(),
            locale,
            address,
            before.as_deref(),
            &current,
        )
        .await
            && follows.finish(&thread_id, turn)
        {
            sink.send(None, Update::Commentary(text));
        }
    });
}

/// The text to speak when the turn ends, or `None` when a newer follow-up on
/// the same thread took over.
async fn watch(
    server: &dyn ToolServer,
    locale: Locale,
    address: ThreadAddress<'_>,
    before: Option<&str>,
    current: &(dyn Fn() -> bool + Send + Sync),
) -> Option<String> {
    let started = Instant::now();
    let mut seen_working = false;
    let mut failures = 0;
    loop {
        tokio::time::sleep(POLL_EVERY).await;
        if !current() {
            return None;
        }
        match read_digest(server, address).await {
            Ok(digest) => {
                failures = 0;
                if let Some(question) = question_for_user(locale, &digest) {
                    return Some(question);
                }
                seen_working |= digest.working;
                let answer = digest
                    .latest_assistant_text
                    .as_deref()
                    .filter(|a| Some(*a) != before);
                let ended = seen_working || answer.is_some() || started.elapsed() >= START_GRACE;
                if !digest.working && ended {
                    return Some(result_text(locale, &digest, answer));
                }
            }
            Err(error) => {
                failures += 1;
                let fatal = matches!(error, Error::AuthRequired(_));
                if fatal || failures >= MAX_READ_FAILURES {
                    let err_text = failure(locale, &error);
                    return Some(tf(locale, "follow.cannot_fetch", &[("error", &err_text)]));
                }
            }
        }
        if started.elapsed() >= FOLLOW_UP_LIMIT {
            return Some(t(locale, "follow.timeout").into());
        }
    }
}

fn failure(locale: Locale, error: &Error) -> String {
    let short = |why: &str| speech::shorten(&speech::plain_for(locale, why).0, 160).0;
    match error {
        Error::NotConnected(_) => t(locale, "follow.err.not_connected").into(),
        Error::AuthRequired(_) => t(locale, "follow.err.auth_required").into(),
        Error::Network(_) => t(locale, "follow.err.network").into(),
        Error::Protocol(why) => {
            let detail = short(why);
            tf(locale, "follow.err.protocol", &[("detail", &detail)])
        }
        Error::Other(why) => {
            let detail = short(why);
            tf(locale, "follow.err.other", &[("detail", &detail)])
        }
    }
}

fn question_for_user(locale: Locale, digest: &ThreadDigest) -> Option<String> {
    let question = speech::plain_for(locale, digest.pending_question.as_deref()?).0;
    let title = speech::name_for(locale, &digest.thread.title);
    let short_q = speech::shorten(&question, 500).0;
    Some(tf(
        locale,
        "follow.question",
        &[("title", &title), ("question", &short_q)],
    ))
}

/// How an ended turn ended, with its answer.
fn result_text(locale: Locale, digest: &ThreadDigest, answer: Option<&str>) -> String {
    let title = speech::name_for(locale, &digest.thread.title);
    let answer = answer.map(|text| speech::answer_for(locale, text));
    match (digest.thread.state.as_deref(), answer) {
        (Some("failed"), Some(text)) => tf(
            locale,
            "follow.result.failed_with_answer",
            &[("title", &title), ("answer", &text)],
        ),
        (Some("failed"), None) => tf(
            locale,
            "follow.result.failed_no_answer",
            &[("title", &title)],
        ),
        (Some("interrupted" | "cancelled"), Some(text)) => tf(
            locale,
            "follow.result.stopped_with_answer",
            &[("title", &title), ("answer", &text)],
        ),
        (Some("interrupted" | "cancelled"), None) => tf(
            locale,
            "follow.result.stopped_no_answer",
            &[("title", &title)],
        ),
        (_, Some(text)) => tf(
            locale,
            "follow.result.done",
            &[("title", &title), ("answer", &text)],
        ),
        (_, None) => tf(locale, "follow.result.idle_no_answer", &[("title", &title)]),
    }
}
