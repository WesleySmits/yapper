//! `POST /v1/decisions`.

use crate::text::{is_safe_target, safe_code};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::time::Duration;
use t3voice_core::{Answer, Decider, Error, Question, Result, active_locale, t, tf};

const MODEL: &str = "gpt-6-luna";
const TIMEOUT: Duration = Duration::from_secs(10);

/// [`Decider`] backed by `POST {api_base}/v1/decisions`.
pub struct OpenAiDecider {
    api_key: String,
    url: String,
    /// Built on first use, then reused for its connection pool.
    client: OnceLock<reqwest::Client>,
}

impl OpenAiDecider {
    pub fn new(api_key: String, api_base: String) -> Self {
        Self {
            api_key,
            url: format!("{}/v1/decisions", api_base.trim_end_matches('/')),
            client: OnceLock::new(),
        }
    }

    fn client(&self) -> Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| Error::Other(t(active_locale(), "decisions.error.http_client").into()))?;
        Ok(self.client.get_or_init(|| client))
    }
}

fn name_of(question: &Question) -> &str {
    match question {
        Question::Predicate { name, .. } | Question::Choice { name, .. } => name,
    }
}

fn request_body(input: &str, questions: &[Question]) -> Value {
    let questions: Vec<Value> = questions
        .iter()
        .map(|question| match question {
            Question::Predicate { name, instructions } => json!({
                "type": "predicate", "name": name, "instructions": instructions,
            }),
            Question::Choice {
                name,
                instructions,
                choices,
            } => {
                let choices: Vec<Value> = choices
                    .iter()
                    .map(|choice| match &choice.description {
                        Some(text) => json!({ "value": choice.value, "description": text }),
                        None => json!({ "value": choice.value }),
                    })
                    .collect();
                json!({
                    "type": "choice", "name": name,
                    "instructions": instructions, "choices": choices,
                })
            }
        })
        .collect();
    json!({ "model": MODEL, "input": input, "questions": questions })
}

#[derive(Deserialize)]
struct Response {
    answers: Vec<RawAnswer>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum RawAnswer {
    Predicate {
        name: Option<String>,
        probability: f64,
    },
    Choice {
        name: Option<String>,
        choice: String,
        confidence: Option<f64>,
    },
    Refusal {
        name: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

impl RawAnswer {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Predicate { name, .. } | Self::Choice { name, .. } | Self::Refusal { name } => {
                name.as_deref()
            }
            Self::Unknown => None,
        }
    }
}

fn parse_answers(body: &[u8], questions: &[Question]) -> Result<Vec<Answer>> {
    let locale = active_locale();
    let mut answers = serde_json::from_slice::<Response>(body)
        .map_err(|_| Error::Protocol(t(locale, "decisions.error.unreadable").into()))?
        .answers;
    let unit = 0.0..=1.0;
    questions
        .iter()
        .map(|question| {
            let name = name_of(question);
            let answer = answers
                .iter()
                .position(|answer| answer.name() == Some(name))
                .map(|index| answers.swap_remove(index))
                .ok_or_else(|| {
                    Error::Protocol(tf(
                        locale,
                        "decisions.error.missing_answer",
                        &[("name", name)],
                    ))
                })?;
            let name = name.to_owned();
            match (question, answer) {
                (Question::Predicate { .. }, RawAnswer::Predicate { probability, .. })
                    if unit.contains(&probability) =>
                {
                    Ok(Answer::Predicate { name, probability })
                }
                (
                    Question::Choice { choices, .. },
                    RawAnswer::Choice {
                        choice, confidence, ..
                    },
                ) if choices.iter().any(|c| c.value == choice) => Ok(Answer::Choice {
                    name,
                    choice,
                    confidence: confidence.filter(|c| unit.contains(c)),
                }),
                (_, RawAnswer::Refusal { .. }) => Err(Error::Other(tf(
                    locale,
                    "decisions.error.refused",
                    &[("name", &name)],
                ))),
                _ => Err(Error::Protocol(tf(
                    locale,
                    "decisions.error.unexpected",
                    &[("name", &name)],
                ))),
            }
        })
        .collect()
}

/// Only the status and the machine-readable code are used; the message could
/// quote the request.
fn http_error(status: u16, body: &[u8]) -> Error {
    let locale = active_locale();
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let code = body["error"]["code"]
        .as_str()
        .or(body["error"]["type"].as_str())
        .and_then(safe_code)
        .map(|code| format!(", {code}"))
        .unwrap_or_default();
    let status_s = status.to_string();
    let detail = tf(
        locale,
        "decisions.error.http",
        &[("status", &status_s), ("code", &code)],
    );
    match status {
        401 | 403 => Error::AuthRequired(detail),
        _ => Error::Other(detail),
    }
}

fn network_error(error: reqwest::Error) -> Error {
    let locale = active_locale();
    Error::Network(if error.is_timeout() {
        t(locale, "decisions.error.timeout").into()
    } else {
        t(locale, "decisions.error.unreachable").into()
    })
}

#[async_trait]
impl Decider for OpenAiDecider {
    async fn decide(&self, input: &str, questions: &[Question]) -> Result<Vec<Answer>> {
        if questions.is_empty() {
            return Ok(Vec::new());
        }
        if !is_safe_target(&self.url, "https") {
            return Err(Error::Other(
                t(active_locale(), "decisions.error.unsafe_url").into(),
            ));
        }
        let response = self
            .client()?
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .header("Content-Type", "application/json")
            .body(request_body(input, questions).to_string())
            .send()
            .await
            .map_err(network_error)?;
        let status = response.status();
        let body = response.bytes().await.map_err(network_error)?;
        if !status.is_success() {
            return Err(http_error(status.as_u16(), &body));
        }
        parse_answers(&body, questions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn predicate(name: &str) -> Question {
        Question::Predicate {
            name: name.into(),
            instructions: "?".into(),
        }
    }

    #[test]
    fn answers_follow_question_order() {
        let body = br#"{"answers":[
            {"type":"predicate","name":"b","probability":0.2},
            {"type":"predicate","name":"a","probability":1}]}"#;
        let answers = parse_answers(body, &[predicate("a"), predicate("b")]).unwrap();
        assert_eq!(answers[0].name(), "a");
        assert_eq!(answers[1].name(), "b");
    }

    #[test]
    fn refusals_and_missing_answers_are_errors() {
        let refusal = br#"{"answers":[{"type":"refusal","name":"a"}]}"#;
        assert!(matches!(
            parse_answers(refusal, &[predicate("a")]),
            Err(Error::Other(_))
        ));
        assert!(matches!(
            parse_answers(br#"{"answers":[]}"#, &[predicate("a")]),
            Err(Error::Protocol(_))
        ));
    }
}
