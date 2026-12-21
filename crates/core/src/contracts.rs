//! Shared contracts between the three parts of T3 Voice.
//!
//! * `t3voice-live` (audio + GPT-Live WebSocket + Decisions) implements [`Decider`]
//!   and drives a [`ToolHost`].
//! * `t3voice-t3` (T3 Code MCP client + tool host) implements [`T3`] and [`ToolHost`].
//! * the app (GPUI shell, prompts, packaging) wires them together.
//!
//! The Live session always runs with `delegation.type = "responses"`. That type
//! is fixed for the lifetime of a session; nothing here may try to change it.

use crate::i18n::{Locale, active_locale, tf};
use async_trait::async_trait;
use std::fmt;
use std::sync::Arc;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Error messages are shown in the UI and may be spoken, so they never contain
/// secrets, tokens, or raw HTTP bodies that could echo an `Authorization` header.
#[derive(Debug, Clone)]
pub enum Error {
    NotConnected(String),
    AuthRequired(String),
    Protocol(String),
    Network(String),
    Other(String),
}

impl Error {
    /// Renders this error message in `locale`.
    pub fn display_for(&self, locale: Locale) -> String {
        match self {
            Self::NotConnected(detail) => {
                tf(locale, "core.error.not_connected", &[("detail", detail)])
            }
            Self::AuthRequired(detail) => {
                tf(locale, "core.error.auth_required", &[("detail", detail)])
            }
            Self::Protocol(detail) => tf(locale, "core.error.protocol", &[("detail", detail)]),
            Self::Network(detail) => tf(locale, "core.error.network", &[("detail", detail)]),
            Self::Other(detail) => detail.clone(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_for(active_locale()))
    }
}

impl std::error::Error for Error {}

// ---------------------------------------------------------------- transcript

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    User,
    Assistant,
}

/// One `session.input_transcript.delta` / `session.output_transcript.delta`.
/// `text` is the delta exactly as received (spaces preserved).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub speaker: Speaker,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

// ------------------------------------------------------------------- updates

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    /// `session.thinking.append`: context the model may use, not spoken on arrival.
    Thinking(String),
    /// `session.commentary.append`: a verified result the model should say aloud.
    Commentary(String),
}

/// Sends updates into the running Live session. Implementations must be cheap to
/// clone behind an `Arc`, must outlive the tool call (late results from a
/// followed thread arrive minutes later), must split content above the 500-token
/// append limit, and must silently drop updates once the session has closed.
pub trait UpdateSink: Send + Sync {
    /// `delegation_id = None` sends general session context (`delegation_id: null`).
    fn send(&self, delegation_id: Option<&str>, update: Update);
}

// ---------------------------------------------------------------- free tools
//
// The free setup: the Live session runs with `delegation.type = "responses"`.
// GPT-Live hands work to a Responses model that sees every tool in
// [`ToolSpec`] form and chooses for itself. The app executes each function
// call through a [`ToolHost`] and returns the text as `function_call_output`.

/// One function tool offered to the delegated Responses model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing the arguments.
    pub parameters: serde_json::Value,
}

/// One completed `function_call` item from the delegated model.
#[derive(Clone, Debug)]
pub struct ToolCall {
    /// The Live delegation the call belongs to, when the event carried one.
    pub delegation_id: Option<String>,
    pub call_id: String,
    pub name: String,
    /// The arguments exactly as the model wrote them: JSON text.
    pub arguments: String,
    /// Every transcript fragment so far, both speakers, in arrival order.
    pub transcript: Vec<Fragment>,
}

/// Executes function calls for the delegated model. Called once per call,
/// possibly several at the same time.
#[async_trait]
pub trait ToolHost: Send + Sync {
    /// Returns the text for `function_call_output`. A failure, a refusal or a
    /// request for confirmation is returned as text the model can act on; this
    /// never panics and never returns secrets. The host may keep `sink` and
    /// send late results with `delegation_id = None` after returning.
    async fn call(&self, call: ToolCall, sink: Arc<dyn UpdateSink>) -> String;
}

// ----------------------------------------------------------------- decisions

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub value: String,
    pub description: Option<String>,
}

impl Choice {
    pub fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            description: Some(description.into()),
        }
    }
}

/// A Decisions API question. Only bounded, typed questions exist: there is no
/// free-text generation behind this port.
#[derive(Clone, Debug, PartialEq)]
pub enum Question {
    Predicate {
        name: String,
        instructions: String,
    },
    Choice {
        name: String,
        instructions: String,
        choices: Vec<Choice>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// Estimated probability (0..=1) that the condition is true.
    Predicate { name: String, probability: f64 },
    /// The selected value and, when the API reports it, its confidence (0..=1).
    Choice {
        name: String,
        choice: String,
        confidence: Option<f64>,
    },
}

impl Answer {
    pub fn name(&self) -> &str {
        match self {
            Answer::Predicate { name, .. } | Answer::Choice { name, .. } => name,
        }
    }
}

/// `POST /v1/decisions`. `input` is shared evidence (usually transcript text).
/// Answers come back in question order and echo each question's `name`.
#[async_trait]
pub trait Decider: Send + Sync {
    async fn decide(&self, input: &str, questions: &[Question]) -> Result<Vec<Answer>>;
}

// ------------------------------------------------------------------- T3 Code

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRef {
    pub id: String,
    pub name: String,
    pub path: Option<String>,
    /// ISO 8601, so that text order is time order.
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRef {
    pub id: String,
    pub title: String,
    pub project_id: Option<String>,
    /// Server-reported state label, verbatim (for example `working`, `idle`).
    pub state: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadDigest {
    pub thread: ThreadRef,
    /// True while the thread's agent is still producing its turn.
    pub working: bool,
    /// The newest assistant message, plain text, possibly long.
    pub latest_assistant_text: Option<String>,
    /// Set when the thread is blocked on a question or approval for the user.
    pub pending_question: Option<String>,
}

/// What `initialize` + `tools/list` reported. Proof of a real connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct T3Info {
    pub endpoint: String,
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: String,
    pub tool_names: Vec<String>,
}

/// T3 Code over MCP. The first four methods are read-only. `start_thread` and
/// `send_to_thread` change the user's workspace: never call them from tests or
/// self-checks against the real server.
#[async_trait]
pub trait T3: Send + Sync {
    /// `initialize`, `notifications/initialized`, `tools/list`. Idempotent.
    /// Returns [`Error::AuthRequired`] when no valid credential is stored.
    async fn connect(&self) -> Result<T3Info>;
    async fn list_projects(&self) -> Result<Vec<ProjectRef>>;
    /// Newest first. `project_id = None` means across projects.
    async fn list_threads(&self, project_id: Option<&str>, limit: usize) -> Result<Vec<ThreadRef>>;
    async fn read_thread(&self, thread_id: &str) -> Result<ThreadDigest>;
    async fn start_thread(&self, project_id: &str, prompt: &str) -> Result<ThreadRef>;
    async fn send_to_thread(&self, thread_id: &str, message: &str) -> Result<()>;
}
