//! The session task: one event loop that owns the WebSocket, the transcript and
//! the timing. Devices and the tool host run elsewhere, so nothing in
//! here blocks.

use crate::audio::barge_in::SpeechDetector;
use crate::audio::buffers::{AUDIBLE_PEAK, Capture, Playback};
use crate::audio::{BLOCK_MS, BLOCK_SAMPLES, Block, Engine, EngineEvent, rms};
use crate::backend::{Key, Tracker};
use crate::idle::{IdleTimer, Step};
use crate::protocol::{
    self, BackendEvent, ErrorBody, OutputItem, ResponseRef, ServerEvent, TranscriptDelta,
};
use crate::text::{
    APPEND_TOKEN_BUDGET, fit_single_append, is_safe_target, safe_code, sanitize, split_for_append,
};
use crate::{AudioMode, AudioStats, CallEvent, LiveConfig};
use futures_util::{SinkExt as _, StreamExt as _};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use t3voice_core::redact::redact_text;
use t3voice_core::{Fragment, Locale, Speaker, ToolCall, ToolHost, Update, UpdateSink, t, tf};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

const BLOCK: Duration = Duration::from_millis(BLOCK_MS);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Goodbye to the socket after the session itself is over.
const HANGUP_TIMEOUT: Duration = Duration::from_millis(500);
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// Without any frame (not even a pong) for this long, the connection is dead.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(20);
/// Silence is sent in place of the microphone when it is quiet for this long.
const CAPTURE_GAP: Duration = Duration::from_millis(250);
/// How long after the last speech was played the assistant still counts as
/// speaking: a pause between words is not the end of the answer.
const SPEAKING_HANGOVER: Duration = Duration::from_millis(600);
/// After a barge-in, audio the model sent before it noticed is dropped while
/// the user is still talking, at most this long.
const BARGE_IN_HOLD: Duration = Duration::from_millis(600);
/// Margin for comparing transcript times with our own count of sent audio.
const TIMELINE_MARGIN_MS: u64 = 300;
/// Older user speech than this says nothing about the audio playing now.
const FRESH_SPEECH_MS: u64 = 2000;
const REPEATED_ERROR: Duration = Duration::from_secs(5);

pub enum Command {
    Mute(bool),
    /// The user did something in the app.
    Present,
    Stop,
    Update(Update),
    /// The host finished a function call.
    ToolDone(ToolDone),
}

pub struct ToolDone {
    response: Key,
    call_id: String,
    name: String,
    output: String,
}

/// How a session ended.
enum End {
    /// `session.closed` was received.
    Confirmed {
        reason: String,
        seconds: Option<u64>,
    },
    Unconfirmed {
        reason: &'static str,
        /// Shown as [`CallEvent::Error`]; absent when the user asked for it.
        error: Option<String>,
        seconds: Option<u64>,
    },
}

impl End {
    fn failed(reason: &'static str, error: impl Into<String>) -> Self {
        Self::Unconfirmed {
            reason,
            error: Some(error.into()),
            seconds: None,
        }
    }

    fn stopped() -> Self {
        Self::Unconfirmed {
            reason: "stopped",
            error: None,
            seconds: None,
        }
    }
}

/// Live atomic audio counters shared between [`Session`] and [`crate::LiveCall`]
/// so diagnostics remain accurate even on abnormal close or runtime cancellation.
#[derive(Default)]
pub struct AudioDiagnostics {
    max_audio_gap_ms: AtomicU64,
    local_barge_ins: AtomicU64,
    transcript_barge_ins: AtomicU64,
}

impl AudioDiagnostics {
    fn record_audio_gap_ms(&self, gap_ms: u64) {
        self.max_audio_gap_ms.fetch_max(gap_ms, Ordering::Relaxed);
    }

    fn record_local_barge_in(&self) {
        self.local_barge_ins.fetch_add(1, Ordering::Relaxed);
    }

    fn record_transcript_barge_in(&self) {
        self.transcript_barge_ins.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self, playback: &Playback) -> AudioStats {
        let stats = playback.stats();
        AudioStats {
            underruns: stats.underruns,
            prebuffer_ms: stats.prebuffer_ms,
            max_audio_gap_ms: self.max_audio_gap_ms.load(Ordering::Relaxed),
            local_barge_ins: self.local_barge_ins.load(Ordering::Relaxed),
            transcript_barge_ins: self.transcript_barge_ins.load(Ordering::Relaxed),
        }
    }
}

/// Guarantees exactly one `Closed`, also when the task panics or the runtime
/// shuts down underneath it.
struct Terminal {
    events: UnboundedSender<CallEvent>,
    end: End,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let end = std::mem::replace(&mut self.end, End::stopped());
        let (reason, seconds, confirmed) = match end {
            End::Confirmed { reason, seconds } => (reason, seconds, true),
            End::Unconfirmed {
                reason,
                error,
                seconds,
            } => {
                if let Some(error) = error {
                    let _ = self.events.send(CallEvent::Error(error));
                }
                (reason.to_owned(), seconds, false)
            }
        };
        let _ = self.events.send(CallEvent::Closed {
            reason,
            seconds,
            confirmed,
        });
    }
}

pub async fn run(
    config: LiveConfig,
    host: Arc<dyn ToolHost>,
    events: UnboundedSender<CallEvent>,
    command_tx: UnboundedSender<Command>,
    mut commands: UnboundedReceiver<Command>,
    playback: Arc<Playback>,
    diagnostics: Arc<AudioDiagnostics>,
) {
    let locale = config.locale;
    let mut terminal = Terminal {
        events: events.clone(),
        end: End::failed("aborted", t(locale, "live.error.aborted")),
    };
    let capture = Arc::new(Capture::default());
    let (engine_tx, mut engine_events) = unbounded_channel();
    let mut engine = (config.audio == AudioMode::Device)
        .then(|| Engine::start(playback.clone(), capture.clone(), engine_tx));
    let mut muted = false;

    terminal.end = 'call: {
        // Only connect (and pay) once the microphone may be used.
        if engine.is_some() {
            tokio::select! {
                () = stop_requested(&mut commands, &mut muted) => break 'call End::stopped(),
                event = engine_events.recv() => match event {
                    Some(EngineEvent::Permitted) => {}
                    Some(EngineEvent::Failed(message)) => {
                        break 'call End::failed("audio_failed", message);
                    }
                    None => break 'call End::failed("audio_failed", t(locale, "live.error.audio_stopped")),
                },
            }
        }
        let socket = tokio::select! {
            () = stop_requested(&mut commands, &mut muted) => break 'call End::stopped(),
            result = connect(&config) => match result {
                Ok(socket) => socket,
                Err(message) => break 'call End::failed("connect_failed", message),
            },
        };
        let (mut sink, mut stream) = socket.split();
        let (out, mut outgoing) = unbounded_channel::<Message>();
        // Writing has its own task: a slow uplink must not delay reading.
        let mut writer = tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                if sink.send(message).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });

        let mut session = Session::new(
            &config,
            host,
            Channels {
                events,
                command_tx,
                out,
            },
            Audio {
                playback,
                capture,
                engine: engine.take(),
            },
            diagnostics,
        );
        session.muted = muted;
        let id = session.event_id("start");
        session.send(protocol::session_start(&config, &id));
        session.emit(CallEvent::Connecting);

        let mut ticker = interval(BLOCK);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut end = loop {
            let end = tokio::select! {
                message = stream.next() => session.on_message(message),
                Some(command) = commands.recv() => {
                    session.on_command(command);
                    None
                }
                Some(event) = engine_events.recv() => {
                    if let EngineEvent::Failed(message) = event {
                        session.emit(CallEvent::Error(message));
                        session.begin_close();
                    }
                    None
                }
                _ = ticker.tick() => session.on_tick(Instant::now()),
            };
            if let Some(end) = end {
                break end;
            }
        };
        let (End::Confirmed { seconds, .. } | End::Unconfirmed { seconds, .. }) = &mut end;
        *seconds = seconds.or(session.seconds);
        session.audio.playback.flush();
        session.set_speaking(false);
        engine = session.audio.engine.take();
        // Dropping the session closes the outgoing queue, which ends the writer.
        drop(session);
        if timeout(HANGUP_TIMEOUT, &mut writer).await.is_err() {
            writer.abort();
        }
        end
    };
    if let Some(engine) = engine {
        engine.stopped().await;
    }
}

/// Resolves on [`Command::Stop`], remembering mute changes on the way.
async fn stop_requested(commands: &mut UnboundedReceiver<Command>, muted: &mut bool) {
    loop {
        match commands.recv().await {
            Some(Command::Mute(value)) => *muted = value,
            Some(Command::Present | Command::Update(_) | Command::ToolDone(_)) => {}
            Some(Command::Stop) | None => return,
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn connect(config: &LiveConfig) -> Result<Socket, String> {
    let locale = config.locale;
    let bad_url = || t(locale, "live.error.bad_url").to_owned();
    if !is_safe_target(&config.url, "wss") {
        return Err(bad_url());
    }
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| bad_url())?;
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", config.api_key.trim()))
        .map_err(|_| t(locale, "live.error.bad_api_key").to_owned())?;
    bearer.set_sensitive(true);
    request.headers_mut().insert(AUTHORIZATION, bearer);

    // Explicit provider, because the app may link more than one. `ring` is what
    // reqwest uses as well; the deprecation only concerns post-quantum support.
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| t(locale, "live.error.tls_failed").to_owned())?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let connecting =
        connect_async_tls_with_config(request, None, true, Some(Connector::Rustls(Arc::new(tls))));
    match timeout(CONNECT_TIMEOUT, connecting).await {
        Err(_) => Err(t(locale, "live.error.connect_timeout").into()),
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(WsError::Http(response))) => {
            let body = response.body().as_deref().unwrap_or_default();
            Err(http_error(locale, response.status().as_u16(), body))
        }
        Ok(Err(WsError::Io(_) | WsError::Tls(_))) => {
            Err(t(locale, "live.error.unreachable").into())
        }
        Ok(Err(_)) => Err(t(locale, "live.error.ws_refused").into()),
    }
}

fn http_error(locale: Locale, status: u16, body: &[u8]) -> String {
    let body: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let code = body["error"]["code"]
        .as_str()
        .and_then(safe_code)
        .map(|code| format!(", {code}"))
        .unwrap_or_default();
    let key = match status {
        401 => "live.error.http_401",
        403 => "live.error.http_403",
        429 => "live.error.http_429",
        500.. => "live.error.http_5xx",
        _ => "live.error.http_other",
    };
    let status_s = status.to_string();
    tf(
        locale,
        "live.error.http_detail",
        &[
            ("message", t(locale, key)),
            ("status", &status_s),
            ("code", &code),
        ],
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `session.start` sent.
    Starting,
    Running,
    /// Stop was requested. `session.close` goes out now, or right after a
    /// `session.started` that is still under way.
    Closing {
        started: bool,
    },
}

struct Channels {
    events: UnboundedSender<CallEvent>,
    /// Handed to update sinks and tool tasks.
    command_tx: UnboundedSender<Command>,
    /// Towards the WebSocket writer.
    out: UnboundedSender<Message>,
}

struct Audio {
    playback: Arc<Playback>,
    capture: Arc<Capture>,
    /// Absent with [`AudioMode::Null`].
    engine: Option<Engine>,
}

struct Session {
    api_key: String,
    locale: Locale,
    null_audio: bool,
    /// Headless checks only: a recording to send as the microphone.
    scripted: Option<Scripted>,
    host: Arc<dyn ToolHost>,
    channels: Channels,
    audio: Audio,

    phase: Phase,
    /// For `Starting` and `Closing`.
    deadline: Instant,
    muted: bool,
    next_id: u64,

    transcript: Vec<Fragment>,
    backend: Tracker,
    /// Response ids whose usage has already been emitted.
    counted_usage: HashSet<String>,
    /// Event ids of appends without a reply so far.
    appends: HashSet<String>,
    /// Silent background briefing sent once right after `session.started`.
    initial_thinking: Option<String>,
    /// Instant at which to send a silent expiry notice for the startup briefing,
    /// anchored at `Session::new` so connection/setup latency cannot delay expiry.
    briefing_expires_at: Option<Instant>,

    /// When the next silent block is due if no microphone audio arrives.
    next_silence: Instant,
    /// Input audio sent so far; our estimate of the session timeline.
    sent_ms: u64,
    detector: SpeechDetector,
    hold_until: Option<Instant>,

    speaking: bool,
    speaking_since_ms: u64,
    last_audible: Instant,
    idle: IdleTimer,

    seconds: Option<u64>,
    last_error: Option<(String, Instant)>,
    last_inbound: Instant,
    last_ping: Instant,

    /// Shared live diagnostics updated as audio and barge-in events occur.
    last_audio_event: Option<Instant>,
    diagnostics: Arc<AudioDiagnostics>,
}

impl Session {
    fn new(
        config: &LiveConfig,
        host: Arc<dyn ToolHost>,
        channels: Channels,
        audio: Audio,
        diagnostics: Arc<AudioDiagnostics>,
    ) -> Self {
        let now = Instant::now();
        let initial_thinking = config
            .initial_thinking
            .as_deref()
            .map(|text| fit_single_append(text, APPEND_TOKEN_BUDGET))
            .filter(|text| !text.is_empty());
        let briefing_expires_at = initial_thinking
            .as_ref()
            .and(config.initial_thinking_expires_at)
            .map(Instant::from_std);
        Self {
            api_key: config.api_key.trim().to_owned(),
            locale: config.locale,
            null_audio: config.audio == AudioMode::Null,
            scripted: (config.audio == AudioMode::Null)
                .then(Scripted::from_env)
                .flatten(),
            host,
            channels,
            audio,
            phase: Phase::Starting,
            deadline: now + START_TIMEOUT,
            muted: false,
            next_id: 0,
            transcript: Vec::new(),
            backend: Tracker::default(),
            counted_usage: HashSet::new(),
            appends: HashSet::new(),
            initial_thinking,
            briefing_expires_at,
            next_silence: now,
            sent_ms: 0,
            detector: SpeechDetector::default(),
            hold_until: None,
            speaking: false,
            speaking_since_ms: 0,
            last_audible: now,
            idle: IdleTimer::new(config.idle.clone(), now),
            seconds: None,
            last_error: None,
            last_inbound: now,
            last_ping: now,
            last_audio_event: None,
            diagnostics,
        }
    }

    #[cfg(test)]
    fn audio_stats(&self) -> AudioStats {
        self.diagnostics.snapshot(&self.audio.playback)
    }

    fn emit(&self, event: CallEvent) {
        let _ = self.channels.events.send(event);
    }

    /// Reports a problem, but not the same one over and over.
    fn emit_error(&mut self, message: String) {
        let now = Instant::now();
        if let Some((last, at)) = &self.last_error
            && *last == message
            && now - *at < REPEATED_ERROR
        {
            return;
        }
        self.last_error = Some((message.clone(), now));
        self.emit(CallEvent::Error(message));
    }

    fn event_id(&mut self, label: &str) -> String {
        self.next_id += 1;
        format!("t3voice_{label}_{}", self.next_id)
    }

    fn send(&self, event: serde_json::Value) {
        let _ = self.channels.out.send(Message::text(event.to_string()));
    }

    fn closing(&self) -> bool {
        matches!(self.phase, Phase::Closing { .. })
    }

    // ------------------------------------------------------------ commands

    fn on_command(&mut self, command: Command) {
        match command {
            Command::Stop => self.begin_close(),
            Command::Mute(muted) => {
                if self.muted == muted {
                    return;
                }
                self.muted = muted;
                self.detector.reset();
                self.note_activity("button");
                if self.phase == Phase::Running {
                    self.send_mute();
                }
            }
            Command::Present => self.note_activity("button"),
            Command::Update(update) => {
                if self.phase == Phase::Running {
                    // News from a followed thread: leave time to react to it.
                    if matches!(update, Update::Commentary(_)) {
                        self.note_activity("update");
                    }
                    self.send_update(update);
                }
            }
            Command::ToolDone(done) => {
                if self.phase == Phase::Running {
                    self.on_tool_done(done);
                }
            }
        }
    }

    fn send_mute(&mut self) {
        let id = self.event_id("mute");
        self.send(protocol::mute(self.muted, &id));
    }

    fn send_update(&mut self, update: Update) {
        let parts: Vec<Update> = match &update {
            // Documented: an empty thinking append cancels the automatic
            // spoken acknowledgement.
            Update::Thinking(text) if text.trim().is_empty() => {
                vec![Update::Thinking(String::new())]
            }
            Update::Thinking(text) => split_for_append(text)
                .into_iter()
                .map(Update::Thinking)
                .collect(),
            Update::Commentary(text) => split_for_append(text)
                .into_iter()
                .map(Update::Commentary)
                .collect(),
        };
        for part in parts {
            let id = self.event_id("append");
            self.send(protocol::append(&part, &id));
            self.appends.insert(id);
        }
    }

    fn begin_close(&mut self) {
        let started = match self.phase {
            Phase::Closing { .. } => return,
            Phase::Running => true,
            Phase::Starting => false,
        };
        self.phase = Phase::Closing { started };
        self.deadline = Instant::now() + CLOSE_TIMEOUT;
        self.audio.playback.flush();
        self.set_speaking(false);
        if let Some(engine) = &mut self.audio.engine {
            engine.request_stop();
        }
        if started {
            self.send_close();
        }
    }

    fn send_close(&mut self) {
        let id = self.event_id("close");
        self.send(protocol::close(&id));
    }

    // ------------------------------------------------------- server events

    fn on_message(&mut self, message: Option<Result<Message, WsError>>) -> Option<End> {
        self.last_inbound = Instant::now();
        let text = match message {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Close(frame))) => {
                let code = frame.map(|f| format!(" (code {})", u16::from(f.code)));
                return Some(self.lost(&code.unwrap_or_default()));
            }
            Some(Ok(_)) => return None,
            Some(Err(_)) | None => return Some(self.lost("")),
        };
        trace(&text);
        match serde_json::from_str(&text) {
            Ok(event) => self.on_event(event),
            Err(_) => {
                self.emit_error(t(self.locale, "live.error.unreadable_message").into());
                None
            }
        }
    }

    fn lost(&self, detail: &str) -> End {
        match self.phase {
            Phase::Closing { started: false } => End::stopped(),
            Phase::Starting => End::failed(
                "start_failed",
                tf(
                    self.locale,
                    "live.error.closed_before_start",
                    &[("detail", detail)],
                ),
            ),
            _ => End::failed(
                "connection_lost",
                tf(
                    self.locale,
                    "live.error.connection_lost",
                    &[("detail", detail)],
                ),
            ),
        }
    }

    fn on_event(&mut self, event: ServerEvent) -> Option<End> {
        match event {
            ServerEvent::Started { session } => self.on_started(session.id),
            ServerEvent::OutputAudio { delta } => self.on_audio(&delta),
            ServerEvent::InputTranscript(delta) => self.on_transcript(Speaker::User, delta),
            ServerEvent::OutputTranscript(delta) => self.on_transcript(Speaker::Assistant, delta),
            ServerEvent::DelegationCreated { delegation } => {
                if delegation.target == "responses" && self.phase == Phase::Running {
                    self.note_activity("delegation");
                    self.emit(CallEvent::Delegated {
                        delegation_id: delegation.id,
                    });
                }
            }
            ServerEvent::Backend {
                delegation_id,
                event,
            } => self.on_backend_event(delegation_id, event),
            ServerEvent::UsageUpdated { usage } => {
                if self.seconds.replace(usage.seconds) != Some(usage.seconds) {
                    self.emit(CallEvent::Usage {
                        seconds: usage.seconds,
                    });
                }
            }
            ServerEvent::Appended { client_event_id } => {
                if let Some(id) = client_event_id {
                    self.appends.remove(&id);
                }
            }
            ServerEvent::Closed { reason, usage } => {
                return Some(End::Confirmed {
                    reason: sanitize(&reason, &self.api_key),
                    seconds: usage.map(|usage| usage.seconds),
                });
            }
            ServerEvent::Error {
                error,
                client_event_id,
            } => return self.on_error(error, client_event_id),
            ServerEvent::Other => {}
        }
        None
    }

    fn on_started(&mut self, session_id: String) {
        match self.phase {
            Phase::Starting => {
                self.phase = Phase::Running;
                self.emit(CallEvent::Started { session_id });
                // What was captured before this moment is stale.
                self.audio.capture.clear();
                self.next_silence = Instant::now();
                self.idle.activity(self.next_silence);
                if self.muted {
                    self.send_mute();
                }
                if let Some(thinking) = self.initial_thinking.take() {
                    if self
                        .briefing_expires_at
                        .is_some_and(|at| self.next_silence >= at)
                    {
                        // Snapshot expired during mic setup or WebSocket handshake;
                        // skip sending stale context as fresh.
                        self.briefing_expires_at = None;
                    } else {
                        let id = self.event_id("briefing");
                        self.send(protocol::append(&Update::Thinking(thinking), &id));
                        self.appends.insert(id);
                    }
                }
            }
            Phase::Closing { started: false } => {
                self.phase = Phase::Closing { started: true };
                self.send_close();
            }
            _ => {}
        }
    }

    fn on_audio(&mut self, delta: &str) {
        self.on_audio_at(delta, Instant::now());
    }

    fn on_audio_at(&mut self, delta: &str, now: Instant) {
        if self.phase != Phase::Running {
            return;
        }
        // Record arrival gap before decoding so a malformed payload does not
        // merge two consecutive network arrival intervals into one.
        if let Some(prev) = self.last_audio_event {
            let gap_ms =
                u64::try_from(now.saturating_duration_since(prev).as_millis()).unwrap_or(u64::MAX);
            self.diagnostics.record_audio_gap_ms(gap_ms);
        }
        self.last_audio_event = Some(now);
        let Some(bytes) = protocol::decode_audio(delta) else {
            return self.emit_error(t(self.locale, "live.error.unreadable_audio").into());
        };
        if self.hold_until.is_some_and(|until| now < until) && self.detector.speaking() {
            return;
        }
        self.hold_until = None;
        // The service streams audio for the whole call, with exact silence
        // between utterances, so only audible audio counts as speaking.
        let audible = note_audio(&bytes) >= u64::from(AUDIBLE_PEAK);
        self.audio.playback.push_pcm16le(&bytes);
        if audible {
            self.last_audible = now;
            self.set_speaking(true);
        }
    }

    fn on_transcript(&mut self, speaker: Speaker, delta: TranscriptDelta) {
        if speaker == Speaker::User {
            if !delta.delta.trim().is_empty() {
                self.note_activity("speech");
            }
            // Second, slower barge-in signal: the server heard words that were
            // spoken after the current playback began.
            if self.speaking
                && !self.muted
                && delta.start_ms >= self.speaking_since_ms + TIMELINE_MARGIN_MS
                && delta.end_ms + FRESH_SPEECH_MS >= self.sent_ms
                && !delta.delta.trim().is_empty()
            {
                self.audio.playback.flush();
                self.diagnostics.record_transcript_barge_in();
            }
        }
        let fragment = Fragment {
            speaker,
            text: delta.delta,
            start_ms: delta.start_ms,
            end_ms: delta.end_ms,
        };
        self.transcript.push(fragment.clone());
        self.emit(CallEvent::Transcript(fragment));
    }

    // ---------------------------------------------------- Responses backend

    fn on_backend_event(&mut self, delegation_id: Option<String>, event: BackendEvent) {
        match event {
            BackendEvent::Created { response } => self.backend.created(response.id, delegation_id),
            BackendEvent::OutputItemDone {
                item:
                    OutputItem::FunctionCall {
                        call_id,
                        name,
                        arguments,
                    },
            } => {
                if self.phase == Phase::Running {
                    self.start_tool(ToolCall {
                        delegation_id,
                        call_id,
                        name,
                        arguments,
                        transcript: self.transcript.clone(),
                    });
                }
            }
            BackendEvent::Completed { response } => {
                self.emit_backend_usage(&response);
                self.on_backend_end(&response, delegation_id.as_deref());
            }
            BackendEvent::Incomplete { response } => {
                self.emit_backend_usage(&response);
                self.on_backend_end(&response, delegation_id.as_deref());
            }
            BackendEvent::Failed { response } => {
                self.emit_backend_usage(&response);
                self.on_backend_end(&response, delegation_id.as_deref());
                self.emit_backend_error(&response.error.unwrap_or_default());
            }
            BackendEvent::Error {
                code,
                message,
                error,
            } => {
                let error = error.unwrap_or(ErrorBody {
                    code,
                    message,
                    ..ErrorBody::default()
                });
                self.emit_backend_error(&error);
            }
            BackendEvent::OutputItemDone {
                item: OutputItem::Other,
            }
            | BackendEvent::Other => {}
        }
    }

    fn start_tool(&mut self, call: ToolCall) {
        let Some(response) = self
            .backend
            .call(&call.call_id, call.delegation_id.as_deref())
        else {
            return;
        };
        if self.idle.tool_started(Instant::now()) {
            self.idle_cancelled("tool");
        }
        let (name, call_id) = (call.name.clone(), call.call_id.clone());
        let args = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
        let id = |key: &str| {
            let value = args.as_ref()?.get(key)?.as_str()?;
            (value.len() <= 128
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)))
            .then(|| value.to_owned())
        };
        self.emit(CallEvent::ToolStarted {
            name: name.clone(),
            thread_id: id("threadId"),
            environment_id: id("environmentId"),
        });
        let host = self.host.clone();
        let commands = self.channels.command_tx.clone();
        let sink = Arc::new(LiveSink(commands.clone()));
        let locale = self.locale;
        tokio::spawn(async move {
            // Its own task, so that a panic still yields an output: without one
            // the backend would wait for the rest of the call.
            let output = tokio::spawn(async move { host.call(call, sink).await })
                .await
                .unwrap_or_else(|_| t(locale, "live.error.tool_stopped").into());
            let _ = commands.send(Command::ToolDone(ToolDone {
                response,
                call_id,
                name,
                output,
            }));
        });
    }

    fn on_tool_done(&mut self, done: ToolDone) {
        self.idle.tool_finished(Instant::now());
        let id = self.event_id("output");
        self.send(protocol::function_output(&done.call_id, &done.output, &id));
        self.emit(CallEvent::ToolFinished { name: done.name });
        if self.backend.answered(done.response) {
            self.continue_backend();
        }
    }

    fn emit_backend_usage(&mut self, response: &ResponseRef) {
        if let Some(usage) = &response.usage
            && self.counted_usage.insert(response.id.clone())
        {
            self.emit(CallEvent::BackendUsage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_tokens: usage.cached_tokens(),
            });
        }
    }

    fn on_backend_end(&mut self, response: &ResponseRef, delegation_id: Option<&str>) {
        if self.backend.ended(&response.id, delegation_id) && self.phase == Phase::Running {
            self.continue_backend();
        }
    }

    fn continue_backend(&mut self) {
        let id = self.event_id("continue");
        self.send(protocol::response_create(&id));
    }

    fn emit_backend_error(&mut self, error: &ErrorBody) {
        // Closing cuts off work that is still running; that is expected.
        if !self.closing() {
            let detail = self.describe(error);
            self.emit_error(tf(
                self.locale,
                "live.error.backend",
                &[("detail", &detail)],
            ));
        }
    }

    // -------------------------------------------------------------- errors

    /// Code and message, safe to show.
    fn describe(&self, error: &ErrorBody) -> String {
        let code = error
            .code
            .as_deref()
            .or(error.kind.as_deref())
            .and_then(safe_code)
            .unwrap_or_else(|| t(self.locale, "live.error.unknown_code"));
        let message = sanitize(error.message.as_deref().unwrap_or_default(), &self.api_key);
        format!("{code}: {message}")
    }

    fn on_error(&mut self, error: ErrorBody, outer_id: Option<String>) -> Option<End> {
        let detail = self.describe(&error);
        // Validated separately from `session.start`, also when it fails early:
        // the session stays open.
        if error.code.as_deref() == Some("responses_validation_failed") {
            self.emit_error(tf(
                self.locale,
                "live.error.backend_settings_rejected",
                &[("detail", &detail)],
            ));
            return None;
        }
        // Before `session.started` only `session.start` was sent.
        if self.phase == Phase::Starting {
            return Some(End::failed(
                "start_failed",
                tf(
                    self.locale,
                    "live.error.start_failed",
                    &[("detail", &detail)],
                ),
            ));
        }
        let rejected_append = error
            .client_event_id
            .or(outer_id)
            .is_some_and(|id| self.appends.remove(&id));
        if rejected_append {
            // Closing rejects whatever is still pending; that is expected.
            if !self.closing() {
                self.emit_error(tf(
                    self.locale,
                    "live.error.update_rejected",
                    &[("detail", &detail)],
                ));
            }
        } else {
            self.emit_error(tf(
                self.locale,
                "live.error.service_error",
                &[("detail", &detail)],
            ));
        }
        None
    }

    // -------------------------------------------------------------- timing

    fn on_tick(&mut self, now: Instant) -> Option<End> {
        if self.phase != Phase::Running && now >= self.deadline {
            return Some(match self.phase {
                Phase::Starting => {
                    End::failed("start_timeout", t(self.locale, "live.error.start_timeout"))
                }
                Phase::Closing { started: false } => End::stopped(),
                _ => End::Unconfirmed {
                    reason: "close_timeout",
                    error: None,
                    seconds: None,
                },
            });
        }
        if now - self.last_inbound >= SILENCE_TIMEOUT {
            return Some(self.lost(t(self.locale, "live.error.no_response_suffix")));
        }
        if now - self.last_ping >= PING_INTERVAL {
            self.last_ping = now;
            let _ = self.channels.out.send(Message::Ping(Vec::new().into()));
        }
        if self.phase == Phase::Running {
            self.track_briefing_expiry(now);
            self.pump_audio(now);
            self.track_speaking(now);
            self.track_idle(now);
        }
        None
    }

    fn track_briefing_expiry(&mut self, now: Instant) {
        if self.briefing_expires_at.is_some_and(|at| now >= at) {
            self.briefing_expires_at = None;
            let raw_priorities = t(self.locale, "briefing.priorities_prefix");
            let priorities_name = raw_priorities
                .split(['(', '（'])
                .next()
                .unwrap_or(raw_priorities)
                .trim();
            let notice_raw = tf(
                self.locale,
                "live.briefing.expired_notice",
                &[
                    ("overview", t(self.locale, "briefing.overview_prefix")),
                    ("priorities", priorities_name),
                ],
            );
            let notice = fit_single_append(&notice_raw, APPEND_TOKEN_BUDGET);
            let id = self.event_id("briefing_expired");
            self.send(protocol::append(&Update::Thinking(notice), &id));
            self.appends.insert(id);
        }
    }

    /// Sends what the microphone delivered, or paced silence without one.
    fn pump_audio(&mut self, now: Instant) {
        while let Some(block) = self.audio.capture.pop_block() {
            self.next_silence = now + CAPTURE_GAP;
            if self.muted {
                self.send_block(&[0; BLOCK_SAMPLES]);
                continue;
            }
            let was_speaking = self.detector.speaking();
            let speaking = self
                .detector
                .update(rms(&block), self.audio.playback.level());
            if speaking {
                self.note_activity("speech");
            }
            if speaking && !was_speaking && self.speaking {
                self.audio.playback.flush();
                self.diagnostics.record_local_barge_in();
                self.hold_until = Some(now + BARGE_IN_HOLD);
            }
            self.send_block(&block);
        }
        // After a hiccup (a suspended process) do not send a burst of silence.
        if now > self.next_silence + BLOCK * 50 {
            self.next_silence = now;
        }
        while self.next_silence <= now {
            self.next_silence += BLOCK;
            if self.null_audio {
                // Stand-in for the speaker: consume at playback speed.
                self.audio.playback.pull(&mut [0; BLOCK_SAMPLES]);
            }
            let mut block = [0; BLOCK_SAMPLES];
            if let Some(script) = &mut self.scripted {
                script.fill(self.sent_ms, &mut block);
            }
            self.send_block(&block);
        }
    }

    fn send_block(&mut self, block: &Block) {
        self.send(protocol::audio_append(block));
        self.sent_ms += BLOCK_MS;
    }

    /// Speaking lasts as long as speech is waiting to be played, not as long
    /// as audio arrives: the service may deliver faster than it is played,
    /// and a barge-in must work until the last word has sounded.
    fn track_speaking(&mut self, now: Instant) {
        if self.audio.playback.has_speech() {
            self.last_audible = now;
            self.set_speaking(true);
        } else if now - self.last_audible >= SPEAKING_HANGOVER {
            self.set_speaking(false);
        }
    }

    fn track_idle(&mut self, now: Instant) {
        match self.idle.step(now, self.speaking) {
            None => {}
            Some(Step::Warn) => {
                let Some(policy) = self.idle.policy().cloned() else {
                    return;
                };
                t3voice_core::logln!("idle warning: closes_in={:?}", policy.close_after);
                self.emit(CallEvent::IdleWarning {
                    closes_in: policy.close_after,
                });
                self.send_update(Update::Commentary(policy.notice));
            }
            Some(Step::Close) => {
                self.emit(CallEvent::IdleClosing);
                self.begin_close();
            }
        }
    }

    /// The user is there, or there is something for the user to react to.
    /// `by` names the signal in the log.
    fn note_activity(&mut self, by: &'static str) {
        if self.phase == Phase::Running && self.idle.activity(Instant::now()) {
            self.idle_cancelled(by);
        }
    }

    fn idle_cancelled(&self, by: &'static str) {
        t3voice_core::logln!("idle warning withdrawn: by={by}");
        self.emit(CallEvent::IdleCancelled);
    }

    fn set_speaking(&mut self, speaking: bool) {
        if self.speaking != speaking {
            self.speaking = speaking;
            self.speaking_since_ms = self.sent_ms;
            self.emit(CallEvent::Speaking(speaking));
        }
    }
}

/// Keeps working after the tool call returns. Once the session task is gone its
/// receiver is gone too, and updates vanish silently.
struct LiveSink(UnboundedSender<Command>);

impl UpdateSink for LiveSink {
    /// Always general session context: appends only accept the id of a client
    /// delegation, and this session has none.
    fn send(&self, _delegation_id: Option<&str>, update: Update) {
        let _ = self.0.send(Command::Update(update));
    }
}

/// A spoken request for a check without a microphone: `T3VOICE_INPUT_PCM` names
/// a raw 24 kHz mono PCM16 file, sent once from `T3VOICE_INPUT_AT_MS` (default
/// 6000) on the session timeline. Silence before and after.
struct Scripted {
    samples: Vec<i16>,
    position: usize,
    start_ms: u64,
}

impl Scripted {
    fn from_env() -> Option<Self> {
        let bytes = std::fs::read(std::env::var_os("T3VOICE_INPUT_PCM")?).ok()?;
        let samples = bytes
            .as_chunks()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect();
        let start_ms = std::env::var("T3VOICE_INPUT_AT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(6000);
        Some(Self {
            samples,
            position: 0,
            start_ms,
        })
    }

    fn fill(&mut self, sent_ms: u64, block: &mut Block) {
        if sent_ms < self.start_ms {
            return;
        }
        let rest = &self.samples[self.position.min(self.samples.len())..];
        let count = rest.len().min(block.len());
        block[..count].copy_from_slice(&rest[..count]);
        self.position += count;
    }
}

static AUDIO_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIO_PEAK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts received assistant audio (24 kHz PCM16, so 48 bytes per millisecond)
/// and its loudest sample (0..=32768), so that the close summary shows whether
/// the service sent speech or silence. See [`audio_dump`] for the optional copy.
fn note_audio(bytes: &[u8]) -> u64 {
    use std::sync::atomic::Ordering::Relaxed;
    AUDIO_BYTES.fetch_add(bytes.len() as u64, Relaxed);
    let peak = bytes
        .as_chunks()
        .0
        .iter()
        .map(|pair| u64::from(i16::from_le_bytes(*pair).unsigned_abs()))
        .max()
        .unwrap_or(0);
    AUDIO_PEAK.fetch_max(peak, Relaxed);
    if let Some(dump) = audio_dump() {
        use std::io::Write as _;
        let _ = dump
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_all(bytes);
    }
    peak
}

/// Logged once when the audio dump is switched on; it never names the file.
const DUMP_WARNING: &str = "LET OP: T3VOICE_DUMP_AUDIO staat aan. De stem van de assistent \
     wordt als ruwe PCM in een privébestand (0600) bewaard. Zet de variabele uit en \
     verwijder het bestand na de controle.";

/// The opt-in dump file: `T3VOICE_DUMP_AUDIO=<file>` appends the assistant's
/// raw PCM to that private file, for listening back after a check. Unset or
/// empty is off. Read once, so that a frame costs one atomic load when off.
fn audio_dump() -> Option<&'static std::sync::Mutex<std::fs::File>> {
    static DUMP: std::sync::OnceLock<Option<std::sync::Mutex<std::fs::File>>> =
        std::sync::OnceLock::new();
    DUMP.get_or_init(|| {
        let path = dump_path(std::env::var_os("T3VOICE_DUMP_AUDIO"))?;
        t3voice_core::logln!("{DUMP_WARNING}");
        let opened = t3voice_core::private_file::open_private(
            &path,
            t3voice_core::private_file::Start::Append,
        );
        opened
            .inspect_err(|error| t3voice_core::logln!("audio-dump staat uit: {error}"))
            .ok()
            .map(std::sync::Mutex::new)
    })
    .as_ref()
}

fn dump_path(value: Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    value.filter(|path| !path.is_empty()).map(Into::into)
}

/// One diagnostic line per server event with its type, and for backend events
/// the nested type, the output item and any error code and message. Audio and
/// transcript fragments are only counted, and summed up when the session
/// closes. Never audio, transcript text, arguments or tool output.
/// `T3VOICE_TRACE=0` turns it off.
fn trace(text: &str) {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static AUDIO: AtomicU64 = AtomicU64::new(0);
    static HEARD: AtomicU64 = AtomicU64::new(0);
    static SPOKEN: AtomicU64 = AtomicU64::new(0);
    if !*ON.get_or_init(|| std::env::var_os("T3VOICE_TRACE").is_none_or(|v| v != "0")) {
        return;
    }
    let Ok(event) = serde_json::from_str::<serde_json::Value>(text) else {
        return;
    };
    let field = |value: &serde_json::Value| value.as_str().unwrap_or("-").to_owned();
    let kind = field(&event["type"]);
    let line = match kind.as_str() {
        "session.usage.updated" => return,
        "session.output_audio.delta" => {
            AUDIO.fetch_add(1, Relaxed);
            return;
        }
        "session.input_transcript.delta" => {
            HEARD.fetch_add(1, Relaxed);
            return;
        }
        "session.output_transcript.delta" => {
            SPOKEN.fetch_add(1, Relaxed);
            return;
        }
        "session.started" => {
            for counter in [&AUDIO, &HEARD, &SPOKEN] {
                counter.store(0, Relaxed);
            }
            kind
        }
        "session.closed" => format!(
            "{kind} reason={} audio_events={} audio_ms={} audio_peak={} heard_fragments={} spoken_fragments={}",
            field(&event["reason"]),
            AUDIO.load(Relaxed),
            AUDIO_BYTES.swap(0, Relaxed) / 48,
            AUDIO_PEAK.swap(0, Relaxed),
            HEARD.load(Relaxed),
            SPOKEN.load(Relaxed),
        ),
        "response.event" => {
            let nested = &event["event"];
            let nested_kind = field(&nested["type"]);
            if nested_kind.ends_with(".delta") {
                return;
            }
            let item = &nested["item"];
            let error = if nested["error"].is_object() {
                &nested["error"]
            } else {
                &nested["response"]["error"]
            };
            format!(
                "response.event {nested_kind} item={} name={} status={} error={} {}",
                field(&item["type"]),
                field(&item["name"]),
                field(&nested["response"]["status"]),
                field(&error["code"]),
                redact_text(&field(&error["message"])),
            )
        }
        "error" => format!(
            "error code={} {}",
            field(&event["error"]["code"]),
            redact_text(&field(&event["error"]["message"]))
        ),
        "session.delegation.created" => {
            format!("{kind} target={}", field(&event["delegation"]["target"]))
        }
        _ => kind,
    };
    t3voice_core::logln!("trace: {line}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn the_audio_dump_is_off_unless_a_path_is_given() {
        assert_eq!(dump_path(None), None);
        assert_eq!(dump_path(Some("".into())), None);
        assert_eq!(
            dump_path(Some("/tmp/check.pcm".into())),
            Some("/tmp/check.pcm".into())
        );
    }

    #[test]
    fn the_dump_warning_names_no_file() {
        assert!(DUMP_WARNING.contains("T3VOICE_DUMP_AUDIO"));
        assert!(!DUMP_WARNING.contains('/'));
    }

    struct NoTools;

    #[async_trait::async_trait]
    impl ToolHost for NoTools {
        async fn call(&self, _: ToolCall, _: Arc<dyn UpdateSink>) -> String {
            String::new()
        }
    }

    /// A session with a pretend microphone: no socket, no devices.
    fn running() -> (Session, UnboundedReceiver<Message>) {
        let config = LiveConfig {
            api_key: "test".into(),
            url: String::new(),
            model: String::new(),
            voice: String::new(),
            instructions: String::new(),
            greeting: None,
            initial_thinking: None,
            initial_thinking_expires_at: None,
            backend: crate::Backend {
                model: String::new(),
                instructions: String::new(),
                tools: Vec::new(),
                reasoning_effort: None,
                service_tier: None,
            },
            audio: AudioMode::Device,
            idle: None,
            locale: Locale::En,
        };
        let (out, sent) = unbounded_channel();
        let channels = Channels {
            events: unbounded_channel().0,
            command_tx: unbounded_channel().0,
            out,
        };
        let audio = Audio {
            playback: Arc::default(),
            capture: Arc::default(),
            engine: None,
        };
        let mut session = Session::new(&config, Arc::new(NoTools), channels, audio, Arc::default());
        session.on_started("live_test".into());
        session.next_silence = Instant::now() + CAPTURE_GAP;
        (session, sent)
    }

    fn speak(session: &mut Session, level: i16, blocks: usize) {
        for _ in 0..blocks {
            session.audio.capture.push(&[level; BLOCK_SAMPLES]);
            session.pump_audio(Instant::now());
        }
    }

    fn second_of_audio() -> String {
        STANDARD.encode(1000i16.to_le_bytes().repeat(24_000))
    }

    #[tokio::test]
    async fn talking_over_the_assistant_drops_queued_and_trailing_audio() {
        let (mut session, _sent) = running();
        session.on_audio(&second_of_audio());
        assert!(session.speaking);
        speak(&mut session, 30, 20);
        assert!(
            !session.audio.playback.is_empty(),
            "a quiet room is not speech"
        );
        speak(&mut session, 3000, 12);
        assert!(session.audio.playback.is_empty());
        session.on_audio(&second_of_audio());
        assert!(
            session.audio.playback.is_empty(),
            "sent before the model noticed"
        );
        speak(&mut session, 30, 12);
        session.on_audio(&second_of_audio());
        assert!(!session.audio.playback.is_empty(), "the answer plays");
    }

    #[tokio::test]
    async fn a_muted_microphone_sends_silence_and_never_interrupts() {
        let (mut session, mut sent) = running();
        session.on_command(Command::Mute(true));
        session.on_audio(&second_of_audio());
        speak(&mut session, 3000, 20);
        assert!(!session.audio.playback.is_empty());
        let mute = sent.try_recv().unwrap().into_text().unwrap();
        assert!(mute.contains("session.input_audio.mute"));
        let silence = protocol::audio_append(&[0; BLOCK_SAMPLES]).to_string();
        for _ in 0..20 {
            assert_eq!(sent.try_recv().unwrap().into_text().unwrap(), silence);
        }
    }

    #[tokio::test]
    async fn only_an_unmuted_voice_withdraws_the_idle_warning() {
        let (mut session, _sent) = running();
        let (events, mut seen) = unbounded_channel();
        session.channels.events = events;
        let start = Instant::now();
        let policy = crate::IdlePolicy {
            warn_after: Duration::from_secs(180),
            close_after: Duration::from_secs(60),
            notice: "Nog iemand?".into(),
        };
        let closes_in = policy.close_after;
        session.idle = IdleTimer::new(Some(policy), start);
        let warn_at = start + Duration::from_secs(180);

        session.track_idle(warn_at);
        assert_eq!(seen.try_recv(), Ok(CallEvent::IdleWarning { closes_in }));
        // The warning itself is audible, and the room is not quite silent.
        session.on_audio(&second_of_audio());
        assert_eq!(seen.try_recv(), Ok(CallEvent::Speaking(true)));
        speak(&mut session, 30, 20);
        session.muted = true;
        speak(&mut session, 3000, 20);
        assert!(seen.try_recv().is_err(), "nobody spoke");
        session.muted = false;
        speak(&mut session, 3000, 12);
        assert_eq!(seen.try_recv(), Ok(CallEvent::IdleCancelled));
    }

    #[tokio::test]
    async fn audio_diagnostics_track_gaps_underruns_and_barge_ins() {
        let (mut session, _sent) = running();
        let chunk_200ms = STANDARD.encode(1000i16.to_le_bytes().repeat(4_800));
        let t0 = Instant::now();

        // Wait before the first audio event must be ignored.
        session.on_audio_at(&chunk_200ms, t0 + Duration::from_secs(5));
        assert_eq!(session.audio_stats().max_audio_gap_ms, 0);

        // A malformed audio delta still updates the arrival timestamp: 95 ms + 80 ms
        // must record max 95 ms, NOT a merged 175 ms gap.
        session.on_audio_at(
            "!!!not-base64!!!",
            t0 + Duration::from_secs(5) + Duration::from_millis(95),
        );
        assert_eq!(session.audio_stats().max_audio_gap_ms, 95);
        session.on_audio_at(
            &chunk_200ms,
            t0 + Duration::from_secs(5) + Duration::from_millis(95 + 80),
        );
        assert_eq!(session.audio_stats().max_audio_gap_ms, 95);

        // Subsequent larger gap updates the maximum, smaller gap keeps it.
        session.on_audio_at(
            &chunk_200ms,
            t0 + Duration::from_secs(5) + Duration::from_millis(95 + 80 + 240),
        );
        assert_eq!(session.audio_stats().max_audio_gap_ms, 240);
        session.on_audio_at(
            &chunk_200ms,
            t0 + Duration::from_secs(5) + Duration::from_millis(95 + 80 + 240 + 60),
        );
        assert_eq!(session.audio_stats().max_audio_gap_ms, 240);

        // Drain all queued speech until one speech underrun occurs (800 ms + 1 empty pull).
        let mut out = [0; BLOCK_SAMPLES];
        for _ in 0..41 {
            session.audio.playback.pull(&mut out);
        }
        let stats = session.audio_stats();
        assert_eq!(stats.underruns, 1);
        assert_eq!(stats.prebuffer_ms, 220);

        // Queue fresh speech and trigger a local SpeechDetector barge-in.
        session.on_audio_at(&second_of_audio(), t0 + Duration::from_secs(6));
        assert!(session.speaking);
        speak(&mut session, 3000, 12);
        assert_eq!(session.audio_stats().local_barge_ins, 1);
        assert_eq!(session.audio_stats().transcript_barge_ins, 0);

        // Clear local detector, queue fresh speech, and trigger a transcript barge-in.
        speak(&mut session, 30, 12);
        session.on_audio_at(&second_of_audio(), t0 + Duration::from_secs(7));
        assert!(session.speaking);
        let start_ms = session.speaking_since_ms + TIMELINE_MARGIN_MS;
        session.on_transcript(
            Speaker::User,
            TranscriptDelta {
                delta: "Wacht even".into(),
                start_ms,
                end_ms: session.sent_ms,
            },
        );
        let stats = session.audio_stats();
        assert_eq!(stats.local_barge_ins, 1);
        assert_eq!(stats.transcript_barge_ins, 1);
        assert_eq!(
            stats.underruns, 1,
            "barge-in flushes must not add underruns"
        );
    }
}
