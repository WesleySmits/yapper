//! JSON events of the GPT-Live primary WebSocket, as documented in OpenAI's
//! primary WebSocket reference (see `docs/openai/README.md`). Only what this
//! client uses.

use crate::LiveConfig;
use crate::audio::SAMPLE_RATE;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use t3voice_core::Update;

pub fn session_start(config: &LiveConfig, event_id: &str) -> Value {
    let backend = &config.backend;
    let tools: Vec<Value> = backend
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "strict": false,
            })
        })
        .collect();
    let mut responses = json!({
        "model": backend.model,
        "instructions": backend.instructions,
        "tools": tools,
        "tool_choice": "auto",
        "parallel_tool_calls": true,
    });
    if let Some(effort) = &backend.reasoning_effort {
        responses["reasoning"] = json!({ "effort": effort });
    }
    if let Some(tier) = backend
        .service_tier
        .as_deref()
        .map(str::trim)
        .filter(|tier| !tier.is_empty())
    {
        responses["service_tier"] = json!(tier);
    }
    let mut session = json!({
        "model": config.model,
        "instructions": config.instructions,
        "audio": {
            "format": { "type": "audio/pcm", "rate": SAMPLE_RATE },
            "output": { "voice": config.voice },
        },
        "delegation": { "type": "responses", "responses": responses },
    });
    if let Some(greeting) = config.greeting.as_deref().filter(|g| !g.trim().is_empty()) {
        session["input"] = json!([{
            "type": "message",
            "role": "developer",
            "content": [{ "type": "input_text", "text": greeting }],
        }]);
    }
    json!({ "type": "session.start", "event_id": event_id, "session": session })
}

pub fn audio_append(samples: &[i16]) -> Value {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    json!({ "type": "session.input_audio.append", "audio": STANDARD.encode(bytes) })
}

pub fn mute(muted: bool, event_id: &str) -> Value {
    let kind = if muted {
        "session.input_audio.mute"
    } else {
        "session.input_audio.unmute"
    };
    json!({ "type": kind, "event_id": event_id })
}

pub fn close(event_id: &str) -> Value {
    json!({ "type": "session.close", "event_id": event_id })
}

/// General session context. `content` must already fit the append limit.
pub fn append(update: &Update, event_id: &str) -> Value {
    let (kind, content) = match update {
        Update::Thinking(text) => ("session.thinking.append", text),
        Update::Commentary(text) => ("session.commentary.append", text),
    };
    json!({
        "type": kind,
        "event_id": event_id,
        "delegation_id": null,
        "content": content,
    })
}

/// The result of one function call of the Responses backend.
pub fn function_output(call_id: &str, output: &str, event_id: &str) -> Value {
    json!({
        "type": "response.item.create",
        "event_id": event_id,
        "item": { "type": "function_call_output", "call_id": call_id, "output": output },
    })
}

/// Lets the Responses backend continue after its function outputs.
pub fn response_create(event_id: &str) -> Value {
    json!({ "type": "response.create", "event_id": event_id })
}

#[derive(Debug, Deserialize)]
pub struct SessionRef {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct TranscriptDelta {
    pub delta: String,
    #[serde(default)]
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct Delegation {
    pub id: String,
    pub target: String,
}

#[derive(Debug, Deserialize)]
pub struct Usage {
    pub seconds: u64,
}

#[derive(Debug, Default, Deserialize)]
pub struct ErrorBody {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub code: Option<String>,
    pub message: Option<String>,
    pub client_event_id: Option<String>,
}

/// A lifecycle snapshot. `output` is always empty in here: function calls only
/// arrive as separate output items.
#[derive(Debug, Deserialize)]
pub struct ResponseRef {
    pub id: String,
    pub usage: Option<TokenUsage>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Default, Deserialize)]
pub struct InputTokensDetails {
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub input_tokens_details: Option<InputTokensDetails>,
}

impl TokenUsage {
    pub fn cached_tokens(&self) -> u64 {
        self.input_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .unwrap_or(0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum OutputItem {
    #[serde(rename = "function_call")]
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(other)]
    Other,
}

/// The Responses streaming event nested in `response.event`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum BackendEvent {
    #[serde(rename = "response.created")]
    Created { response: ResponseRef },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone { item: OutputItem },
    #[serde(rename = "response.completed")]
    Completed { response: ResponseRef },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: ResponseRef },
    #[serde(rename = "response.failed")]
    Failed { response: ResponseRef },
    #[serde(rename = "error")]
    Error {
        code: Option<String>,
        message: Option<String>,
        /// The shape of top-level errors, accepted here as well.
        error: Option<ErrorBody>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum ServerEvent {
    #[serde(rename = "session.started")]
    Started { session: SessionRef },
    #[serde(rename = "session.output_audio.delta")]
    OutputAudio { delta: String },
    #[serde(rename = "session.input_transcript.delta")]
    InputTranscript(TranscriptDelta),
    #[serde(rename = "session.output_transcript.delta")]
    OutputTranscript(TranscriptDelta),
    #[serde(rename = "session.delegation.created")]
    DelegationCreated { delegation: Delegation },
    #[serde(rename = "response.event")]
    Backend {
        delegation_id: Option<String>,
        event: BackendEvent,
    },
    #[serde(rename = "session.usage.updated")]
    UsageUpdated { usage: Usage },
    #[serde(
        rename = "session.thinking.appended",
        alias = "session.commentary.appended"
    )]
    Appended { client_event_id: Option<String> },
    #[serde(rename = "session.closed")]
    Closed {
        reason: String,
        usage: Option<Usage>,
    },
    #[serde(rename = "error")]
    Error {
        error: ErrorBody,
        client_event_id: Option<String>,
    },
    /// Acknowledgements and events this client has no use for.
    #[serde(other)]
    Other,
}

pub fn decode_audio(delta: &str) -> Option<Vec<u8>> {
    STANDARD.decode(delta).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioMode, Backend};

    fn config_with_tier(service_tier: Option<&str>) -> LiveConfig {
        LiveConfig {
            api_key: "test".into(),
            url: "ws://127.0.0.1:1/v1/live/sessions".into(),
            model: crate::DEFAULT_MODEL.into(),
            voice: crate::DEFAULT_VOICE.into(),
            instructions: "Wees kort.".into(),
            greeting: None,
            initial_thinking: None,
            initial_thinking_expires_at: None,
            backend: Backend {
                model: crate::DEFAULT_BACKEND_MODEL.into(),
                instructions: "Gebruik de tools.".into(),
                tools: Vec::new(),
                reasoning_effort: None,
                service_tier: service_tier.map(str::to_owned),
            },
            audio: AudioMode::Null,
            idle: None,
            locale: t3voice_core::Locale::En,
        }
    }

    #[test]
    fn session_start_includes_service_tier_only_when_non_empty() {
        let with_priority = session_start(&config_with_tier(Some(" priority ")), "e1");
        assert_eq!(
            with_priority["session"]["delegation"]["responses"]["service_tier"],
            json!("priority")
        );

        for omitted in [None, Some(""), Some("   ")] {
            let start = session_start(&config_with_tier(omitted), "e2");
            assert!(
                start["session"]["delegation"]["responses"]
                    .get("service_tier")
                    .is_none(),
                "expected service_tier omitted for {omitted:?}"
            );
        }
    }

    #[test]
    fn token_usage_parses_optional_cached_tokens() {
        let with_cache: TokenUsage = serde_json::from_value(json!({
            "input_tokens": 1200,
            "output_tokens": 45,
            "input_tokens_details": { "cached_tokens": 900, "cache_write_tokens": 0 }
        }))
        .unwrap();
        assert_eq!(with_cache.cached_tokens(), 900);

        for raw in [
            json!({ "input_tokens": 120, "output_tokens": 8 }),
            json!({ "input_tokens": 120, "output_tokens": 8, "input_tokens_details": null }),
            json!({ "input_tokens": 120, "output_tokens": 8, "input_tokens_details": {} }),
            json!({ "input_tokens": 120, "output_tokens": 8, "input_tokens_details": { "cached_tokens": null } }),
        ] {
            let usage: TokenUsage = serde_json::from_value(raw).unwrap();
            assert_eq!(usage.cached_tokens(), 0);
        }
    }
}
