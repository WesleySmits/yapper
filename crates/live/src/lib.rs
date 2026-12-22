//! Audio I/O, the GPT-Live primary WebSocket, and the Decisions API client.
//!
//! The public surface below is the contract the app compiles against. Keep the
//! names and signatures; fill in the behaviour.

mod audio;
mod backend;
mod decisions;
mod idle;
mod protocol;
mod session;
mod summarizer;
mod text;

pub use audio::buffers::PlaybackStats;
pub use decisions::OpenAiDecider;
pub use idle::IdlePolicy;
pub use summarizer::{
    DEFAULT_MAX_CONCURRENCY as DEFAULT_SUMMARY_CONCURRENCY, DEFAULT_SUMMARIZER_MODEL,
    OpenAiSummarizer, SUMMARIZER_MODEL_ENV, SUMMARIZER_PROMPT_VERSION, SummaryUrgency,
    ThreadSummarizer, ThreadSummary, ThreadSummaryInput, parse_summarizer_model,
    summarizer_model_from_env,
};
pub use text::{APPEND_TOKEN_BUDGET, estimated_tokens, fit_single_append};

use audio::buffers::Playback;
use session::{AudioDiagnostics, Command};
use std::sync::Arc;
use std::time::Duration;
use t3voice_core::{Fragment, Locale, ToolHost, ToolSpec};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

pub const DEFAULT_LIVE_URL: &str = "wss://api.openai.com/v1/live/sessions";
pub const DEFAULT_API_BASE: &str = "https://api.openai.com";
pub const DEFAULT_MODEL: &str = "gpt-live-1.1";
pub const DEFAULT_VOICE: &str = "marin";
pub const DEFAULT_BACKEND_MODEL: &str = "gpt-6.2-sol";
pub const DEFAULT_SERVICE_TIER: &str = "priority";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMode {
    /// Default input and output devices, with echo cancellation.
    Device,
    /// No devices: sends paced silence, discards output. For headless checks.
    Null,
}

/// The Responses model that GPT-Live delegates work to (`delegation.responses`).
#[derive(Clone)]
pub struct Backend {
    pub model: String,
    pub instructions: String,
    pub tools: Vec<ToolSpec>,
    /// `delegation.responses.reasoning.effort`; omitted from the request when None.
    pub reasoning_effort: Option<String>,
    /// `delegation.responses.service_tier`; omitted from the request when None.
    pub service_tier: Option<String>,
}

#[derive(Clone)]
pub struct LiveConfig {
    pub api_key: String,
    /// Overridable so tests can point at a local mock server (`ws://127.0.0.1:…`).
    pub url: String,
    pub model: String,
    pub voice: String,
    /// Conversation prompt: style, and when to delegate.
    pub instructions: String,
    /// Optional `developer` message in `session.input` so the model greets first.
    pub greeting: Option<String>,
    /// Optional silent background briefing sent once via `session.thinking.append`
    /// right after `session.started`, strictly truncated to fit a single append.
    pub initial_thinking: Option<String>,
    /// Optional absolute deadline at which the silent startup briefing expires.
    /// If already elapsed before `session.started`, the stale briefing is
    /// skipped; if reached mid-call, the session sends a short silent
    /// `session.thinking.append` telling GPT-Live that the snapshot is stale.
    pub initial_thinking_expires_at: Option<std::time::Instant>,
    pub backend: Backend,
    pub audio: AudioMode,
    /// Ends a call nobody uses; None leaves it open.
    pub idle: Option<IdlePolicy>,
    /// Active UI and spoken locale for session errors and silent notices.
    pub locale: Locale,
}

/// Read-only audio diagnostics collected during a call for close logging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioStats {
    pub underruns: u64,
    pub prebuffer_ms: u64,
    pub max_audio_gap_ms: u64,
    pub local_barge_ins: u64,
    pub transcript_barge_ins: u64,
}

impl From<PlaybackStats> for AudioStats {
    fn from(stats: PlaybackStats) -> Self {
        Self {
            underruns: stats.underruns,
            prebuffer_ms: stats.prebuffer_ms,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallEvent {
    /// WebSocket connected and `session.start` sent.
    Connecting,
    /// `session.started` received; audio is flowing.
    Started { session_id: String },
    /// A transcript delta from either speaker.
    Transcript(Fragment),
    /// True while assistant audio is queued or playing locally.
    Speaking(bool),
    /// GPT-Live delegated work to the Responses backend.
    Delegated { delegation_id: String },
    /// A function call was handed to the host.
    ToolStarted {
        name: String,
        thread_id: Option<String>,
        environment_id: Option<String>,
    },
    /// The output of a function call was sent to the session.
    ToolFinished { name: String },
    /// Tokens of one completed backend response.
    BackendUsage {
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
    },
    /// Latest cumulative `session.usage.updated` seconds.
    Usage { seconds: u64 },
    /// Nobody has used the call for a while: it ends after this long, unless
    /// [`CallEvent::IdleCancelled`] comes first.
    IdleWarning { closes_in: Duration },
    /// The warning was withdrawn.
    IdleCancelled,
    /// The call is being closed because nobody used it.
    IdleClosing,
    /// Non-fatal `error` event or local problem. Never contains secrets.
    Error(String),
    /// Terminal. `confirmed` is true only when `session.closed` was received.
    Closed {
        reason: String,
        seconds: Option<u64>,
        confirmed: bool,
    },
}

/// A running call. Dropping it stops the call like [`LiveCall::stop`].
pub struct LiveCall {
    commands: UnboundedSender<Command>,
    playback: Arc<Playback>,
    diagnostics: Arc<AudioDiagnostics>,
}

impl LiveCall {
    /// Starts capture, playback, and the session on `runtime`. Returns at once;
    /// progress arrives on `events`, ending with exactly one [`CallEvent::Closed`].
    pub fn start(
        runtime: &tokio::runtime::Handle,
        config: LiveConfig,
        host: Arc<dyn ToolHost>,
        events: UnboundedSender<CallEvent>,
    ) -> Self {
        let (commands, receiver) = unbounded_channel();
        let playback = Arc::new(Playback::default());
        let diagnostics = Arc::new(AudioDiagnostics::default());
        runtime.spawn(session::run(
            config,
            host,
            events,
            commands.clone(),
            receiver,
            playback.clone(),
            diagnostics.clone(),
        ));
        Self {
            commands,
            playback,
            diagnostics,
        }
    }

    /// Snapshot of live audio diagnostics for this call (underruns, adaptive
    /// prebuffer size, max incoming audio gap, and barge-in counts). Remains
    /// accurate even after abnormal termination or runtime cancellation.
    pub fn audio_stats(&self) -> AudioStats {
        self.diagnostics.snapshot(&self.playback)
    }

    /// Drops locally queued assistant audio right now. Also shows that the
    /// user is there, which withdraws an idle warning.
    pub fn interrupt(&self) {
        self.playback.flush();
        let _ = self.commands.send(Command::Present);
    }

    /// `session.input_audio.mute` / `unmute`. While muted, silence is sent
    /// instead of microphone audio, also before the server has confirmed.
    pub fn set_muted(&self, muted: bool) {
        let _ = self.commands.send(Command::Mute(muted));
    }

    /// Graceful end: `session.close`, wait briefly for `session.closed`, release
    /// the devices. Idempotent.
    pub fn stop(&self) {
        self.playback.flush();
        let _ = self.commands.send(Command::Stop);
    }
}

impl Drop for LiveCall {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Opens the default devices for two seconds and describes the result. No
/// network. Only for `examples/audio_check.rs`.
#[doc(hidden)]
pub fn audio_check() -> String {
    audio::check()
}
