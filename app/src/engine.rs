//! The call engine: owns the tokio runtime, the T3 link, and the live call.
//! The UI talks to it only through [`EngineHandle`].
//!
//! The types and signatures in this file are the contract between the GPUI
//! shell (`ui.rs`, `main.rs`) and the engine. `tokio::sync::watch` is
//! runtime-agnostic, so the UI can await `changed()` on GPUI's own executor.

use crate::prompts::{
    backend_instructions_with_memory_for, live_greeting, live_instructions,
    plain_live_instructions, with_thread_context,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use t3voice_core::secrets::{KEY_OPENAI, Keychain, SecretStore};
use t3voice_core::{
    Decider, Error, Locale, ProjectRef, Speaker, T3, ToolHost, active_locale, t, tf,
};
use t3voice_live::{AudioMode, Backend, CallEvent, LiveCall, LiveConfig, OpenAiDecider};
use t3voice_t3::{HostPolicy, IndexStore, LIVE_BRIEFING_MAX_CHARS, T3Client, T3Config, T3Host};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallPhase {
    #[default]
    Idle,
    Connecting,
    Active,
    Ending,
}

impl CallPhase {
    /// True while a call is connecting, active, or ending (i.e. anything other
    /// than `Idle`), used to pause background OpenAI/Notion network traffic.
    pub fn is_active_call(self) -> bool {
        self != Self::Idle
    }
}

fn sync_call_active(call_active: &AtomicBool, call_started: &Notify, phase: CallPhase) {
    let active = phase.is_active_call();
    call_active.store(active, Ordering::SeqCst);
    if active {
        call_started.notify_waiters();
    }
}

/// Semantic status of the call engine, so the UI never matches on translated strings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatusKind {
    #[default]
    Ready,
    Connecting,
    Listening,
    Speaking,
    Working,
    Formulating,
    Tool,
    IdleCountdown {
        seconds: u64,
    },
    Ending,
    EndingIdle,
    Ended,
    EndedIdle,
    StoppedError,
}

/// Everything the window shows. Plain data, cheap to clone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub locale: Locale,
    pub phase: CallPhase,
    pub status_kind: StatusKind,
    /// One short localized status line, for example "Listening" or "OpenAI key missing".
    pub status: String,
    /// One short localized line about the T3 Code link.
    pub t3: String,
    /// True when the T3 link needs the user to approve access in the browser.
    pub t3_needs_login: bool,
    /// Latest words heard from the user and spoken by the assistant.
    pub user_caption: String,
    pub assistant_caption: String,
    /// How long the call has been running, and once it has ended the billed
    /// seconds reported by the session.
    pub seconds: u64,
    /// True while `status` counts down to the end of a call nobody uses.
    pub idle_warning: bool,
    /// The microphone is off for this call. Read it through [`Snapshot::is_muted`].
    pub muted: bool,
    /// The thread this call, or the last one, was started from.
    pub thread: Option<ThreadContext>,
    /// One short localized line about the local thread index.
    pub index: String,
    /// True while the background thread index is refreshing.
    pub index_syncing: bool,
}

impl Snapshot {
    /// True when a call is running and hears only silence.
    pub fn is_muted(&self) -> bool {
        self.muted && self.phase != CallPhase::Idle
    }

    /// The status as shown to the user: says so when the microphone is off.
    pub fn status_line(&self) -> String {
        if !self.is_muted() {
            return self.status.clone();
        }
        if self.status_kind == StatusKind::Listening {
            t(self.locale, "status.mic_off").into()
        } else {
            tf(
                self.locale,
                "status.mic_off_with",
                &[("status", &self.status)],
            )
        }
    }
}

/// The T3 Code thread a call was started from. The ids end up in a prompt, so
/// only [`ThreadContext::new`] makes one, and it takes nothing but plain ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadContext {
    environment_id: String,
    thread_id: String,
}

impl ThreadContext {
    pub fn new(environment_id: String, thread_id: String) -> Option<Self> {
        let plain = |id: &str| {
            (1..=128).contains(&id.len())
                && id.starts_with(|c: char| c.is_ascii_alphanumeric())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        };
        (plain(&environment_id) && plain(&thread_id)).then_some(Self {
            environment_id,
            thread_id,
        })
    }

    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Start a call when idle, end it when connecting or active.
    ToggleCall,
    /// End a connecting or active call. Never starts one.
    EndCall,
    /// Microphone off (`true`) or on, for the running call only.
    SetMuted(bool),
    /// Microphone off or on, for the running call only.
    ToggleMute,
    /// Open the T3 Code approval page and wait for the credential.
    LoginT3,
    /// Stop the assistant's current speech locally. Also keeps a call open
    /// that was about to end because nobody used it.
    Interrupt,
    /// Refresh the local T3 Code thread index in the background.
    RefreshIndex,
}

pub(crate) enum Request {
    Command(Command),
    Start(Option<ThreadContext>, tokio::sync::oneshot::Sender<bool>),
}

impl Request {
    pub(crate) fn admit(self, phase: CallPhase) -> Option<(Command, Option<ThreadContext>)> {
        match self {
            Self::Command(command) => Some((command, None)),
            Self::Start(context, reply) => {
                let idle = phase == CallPhase::Idle;
                reply.send(idle).ok()?;
                idle.then_some((Command::ToggleCall, context))
            }
        }
    }
}

#[derive(Clone)]
pub struct EngineHandle {
    commands: mpsc::UnboundedSender<Request>,
    snapshots: watch::Receiver<Snapshot>,
}

impl EngineHandle {
    /// Starts the engine on its own thread and returns at once. Nothing here
    /// may delay the first frame: no network, Keychain, or audio work happens
    /// on the calling thread.
    pub fn spawn() -> Self {
        let locale = active_locale();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshots) = watch::channel(Snapshot {
            locale,
            status_kind: StatusKind::Ready,
            status: t(locale, "status.ready").into(),
            t3: t(locale, "t3_status.connecting").into(),
            ..Snapshot::default()
        });
        std::thread::Builder::new()
            .name("t3voice-engine".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("t3voice-io")
                    .build()
                    .expect("tokio runtime");
                runtime.block_on(run(command_rx, snapshot_tx));
            })
            .expect("engine thread");
        Self {
            commands,
            snapshots,
        }
    }

    /// A handle without an engine, for tests of what sits on top of it.
    #[cfg(test)]
    pub fn fake(
        commands: mpsc::UnboundedSender<Request>,
        snapshots: watch::Receiver<Snapshot>,
    ) -> Self {
        Self {
            commands,
            snapshots,
        }
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(Request::Command(command));
    }

    pub async fn start_call(&self, context: Option<ThreadContext>) -> Option<bool> {
        let (reply, result) = tokio::sync::oneshot::channel();
        self.commands.send(Request::Start(context, reply)).ok()?;
        result.await.ok()
    }

    /// Ends a running call and waits up to `wait` for it to close, so quitting
    /// does not leave a billed session open. Blocks the calling thread.
    pub fn shutdown(&self, wait: std::time::Duration) {
        let phase = self.snapshots.borrow().phase;
        if phase == CallPhase::Idle {
            return;
        }
        if phase != CallPhase::Ending {
            self.send(Command::ToggleCall);
        }
        let deadline = std::time::Instant::now() + wait;
        while self.snapshots.borrow().phase != CallPhase::Idle
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A receiver for state changes: `borrow()` for the current snapshot,
    /// `changed().await` to wait for the next one.
    pub fn snapshots(&self) -> watch::Receiver<Snapshot> {
        self.snapshots.clone()
    }
}

/// Development and test overrides. Production runs with none of them set.
pub struct Settings {
    pub live_url: String,
    pub api_base: String,
    pub t3_endpoint: String,
    pub audio: AudioMode,
    pub dry_run: bool,
    /// `T3VOICE_ALL_TOOLS=1` offers all non-excluded MCP tools instead of the
    /// curated voice toolset.
    pub all_tools: bool,
    /// The Responses model GPT-Live delegates to (`T3VOICE_BACKEND_MODEL`,
    /// default [`t3voice_live::DEFAULT_BACKEND_MODEL`]).
    pub backend_model: String,
    /// The Responses model used by the background thread-card summarizer
    /// (`T3VOICE_SUMMARIZER_MODEL`, default [`t3voice_live::DEFAULT_SUMMARIZER_MODEL`]).
    pub summarizer_model: String,
    /// `delegation.responses.service_tier` (`T3VOICE_SERVICE_TIER`).
    /// Defaults to `Some("priority")` (Fast mode) when unset. Set to `""` or
    /// `"none"` to omit the field, or to another tier such as `"default"`,
    /// `"auto"`, or `"flex"`.
    pub service_tier: Option<String>,
    /// Left to the model's default unless `T3VOICE_BACKEND_EFFORT` is set.
    pub backend_effort: Option<String>,
    /// `T3VOICE_OPENING` replaces the greeting instruction, so that a headless
    /// check can make the assistant start a task without a microphone.
    pub opening: Option<String>,
    /// Optional, off by default: compare Voice's ranking with T3 Core's in the
    /// background (`T3VOICE_CORE_SHADOW=1`, see [`crate::core_shadow`]).
    pub core_shadow: crate::core_shadow::CoreShadowSettings,
    /// How prompts address the owner: the profile's `owner_name`, else neutral.
    pub owner_name: t3voice_core::OwnerName,
    /// Active UI and spoken locale (`T3VOICE_LOCALE` > `profile.json` > system > `en`).
    pub locale: Locale,
}

impl Settings {
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Self {
            live_url: var("T3VOICE_LIVE_URL")
                .unwrap_or_else(|| t3voice_live::DEFAULT_LIVE_URL.into()),
            api_base: var("T3VOICE_API_BASE")
                .unwrap_or_else(|| t3voice_live::DEFAULT_API_BASE.into()),
            t3_endpoint: var("T3VOICE_T3_ENDPOINT")
                .unwrap_or_else(|| t3voice_t3::DEFAULT_ENDPOINT.into()),
            audio: if var("T3VOICE_AUDIO").as_deref() == Some("null") {
                AudioMode::Null
            } else {
                AudioMode::Device
            },
            dry_run: var("T3VOICE_DRY_RUN").as_deref() == Some("1"),
            all_tools: var("T3VOICE_ALL_TOOLS").as_deref() == Some("1"),
            backend_model: var("T3VOICE_BACKEND_MODEL")
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| t3voice_live::DEFAULT_BACKEND_MODEL.into()),
            summarizer_model: t3voice_live::summarizer_model_from_env(),
            service_tier: parse_service_tier(std::env::var("T3VOICE_SERVICE_TIER").ok().as_deref()),
            backend_effort: var("T3VOICE_BACKEND_EFFORT"),
            opening: var("T3VOICE_OPENING"),
            core_shadow: crate::core_shadow::CoreShadowSettings::from_env(),
            owner_name: crate::profile::owner_name(),
            locale: crate::profile::resolved_locale(),
        }
    }

    /// The real key leaves the Keychain only for OpenAI's own host. A URL
    /// override pointing anywhere else (a local mock) gets a placeholder.
    pub fn sends_real_key(&self) -> bool {
        is_openai(&self.live_url, "wss://") && is_openai(&self.api_base, "https://")
    }
}

/// Parses `T3VOICE_SERVICE_TIER`.
/// - Unset (`None`): defaults to [`t3voice_live::DEFAULT_SERVICE_TIER`] (`"priority"`).
/// - Empty, whitespace, or `"none"` (case-insensitive): `None` (omit `service_tier`).
/// - Any other value (e.g. `"default"`, `"auto"`, `"flex"`): `Some(trimmed)`.
fn parse_service_tier(value: Option<&str>) -> Option<String> {
    match value {
        None => Some(t3voice_live::DEFAULT_SERVICE_TIER.into()),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
    }
}

fn is_openai(url: &str, scheme: &str) -> bool {
    url.strip_prefix(scheme)
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .is_some_and(|authority| authority == "api.openai.com")
}

pub const MOCK_KEY: &str = "mock-key-not-a-secret";

pub fn t3_client(settings: &Settings, secrets: Arc<dyn SecretStore>) -> Arc<T3Client> {
    Arc::new(T3Client::new(
        T3Config {
            endpoint: settings.t3_endpoint.clone(),
            ..T3Config::default()
        },
        secrets,
    ))
}

/// Restricts private call-time memory (`memory_text`, `live_focus_line`) to
/// verified OpenAI endpoints (matching [`Settings::sends_real_key`]), so custom
/// or loopback `T3VOICE_LIVE_URL` targets never receive private `memory.md`.
fn memory_for_trust(real_key_allowed: bool, value: Option<String>) -> Option<String> {
    if real_key_allowed { value } else { None }
}

#[cfg(test)]
fn call_memory_for_settings(settings: &Settings, value: Option<String>) -> Option<String> {
    memory_for_trust(settings.sends_real_key(), value)
}

/// Restricts memory-derived focus projects to verified OpenAI endpoints (keeping
/// explicit `T3VOICE_FOCUS_PROJECTS` env overrides intact), so non-OpenAI live
/// targets cannot infer private focus projects from briefing/triage badges.
fn focus_projects_for_trust(
    real_key_allowed: bool,
    memory_focus_projects: &[String],
) -> Vec<String> {
    if real_key_allowed {
        crate::index_sync::effective_focus_projects(memory_focus_projects)
    } else {
        crate::index_sync::focus_projects_from_env()
    }
}

/// `(focus_projects, summarizer_context)` from one memory snapshot, scoped to
/// the call's trust mode: what live triage ranks with, and the card context
/// it expires stale cards against.
fn call_context_resolver(
    memory_cache: &Arc<crate::memory::MemoryCache>,
    settings: &Settings,
) -> t3voice_t3::TriageContextResolver {
    let memory_cache = memory_cache.clone();
    let summarizer_model = settings.summarizer_model.clone();
    let api_base = settings.api_base.clone();
    let real_key_allowed = settings.sends_real_key();
    let locale = settings.locale;
    Arc::new(move || {
        let (backend_text, _, memory_focus) = memory_cache.snapshot_for_call();
        let focus = focus_projects_for_trust(real_key_allowed, &memory_focus);
        let ctx = crate::index_sync::summarizer_context_key(
            &api_base,
            real_key_allowed,
            &summarizer_model,
            locale,
            backend_text,
        );
        (focus, Some(ctx))
    })
}

#[cfg(test)]
fn call_focus_projects_for_settings(
    settings: &Settings,
    memory_focus_projects: &[String],
) -> Vec<String> {
    focus_projects_for_trust(settings.sends_real_key(), memory_focus_projects)
}

/// Reads the OpenAI key off the async threads (the Keychain call spawns a process).
pub async fn openai_key(
    settings: &Settings,
    secrets: Arc<dyn SecretStore>,
) -> Result<String, String> {
    if !settings.sends_real_key() {
        return Ok(MOCK_KEY.into());
    }
    let locale = settings.locale;
    match tokio::task::spawn_blocking(move || secrets.get(KEY_OPENAI)).await {
        Ok(Ok(Some(key))) if !key.trim().is_empty() => Ok(key.trim().to_string()),
        Ok(Ok(_)) => Err(t(locale, "status.openai_key_missing").into()),
        Ok(Err(error)) => Err(error.display_for(locale)),
        Err(_) => Err(t(locale, "status.keychain_unreachable").into()),
    }
}

async fn connect_t3(
    t3: Arc<T3Client>,
    all_tools: bool,
    locale: Locale,
    snapshots: watch::Sender<Snapshot>,
    connected: mpsc::UnboundedSender<bool>,
) {
    loop {
        match t3.connect().await {
            Ok(info) => {
                let policy = HostPolicy {
                    dry_run: false,
                    all_tools,
                };
                let count = info
                    .tool_names
                    .iter()
                    .map(String::as_str)
                    .filter(|name| policy.is_offered(name))
                    .collect::<std::collections::HashSet<_>>()
                    .len();
                let count_s = count.to_string();
                snapshots.send_modify(|s| {
                    s.t3 = tf(locale, "t3_status.connected", &[("count", &count_s)]);
                    s.t3_needs_login = false;
                });
                let _ = connected.send(true);
                return;
            }
            Err(Error::AuthRequired(_)) => {
                snapshots.send_modify(|s| {
                    s.t3 = t(locale, "t3_status.login_needed").into();
                    s.t3_needs_login = true;
                });
                let _ = connected.send(false);
                return;
            }
            Err(Error::NotConnected(_)) => {
                snapshots.send_modify(|s| {
                    s.t3 = t(locale, "t3_status.unreachable").into();
                    s.t3_needs_login = false;
                });
                let _ = connected.send(false);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            Err(error) => {
                let detail = tail(&error.display_for(locale), 80);
                snapshots.send_modify(|s| {
                    s.t3 = tf(locale, "t3_status.error", &[("detail", &detail)]);
                    s.t3_needs_login = false;
                });
                let _ = connected.send(false);
                return;
            }
        }
    }
}

/// A call does not wait longer than this for the project list.
const PROJECTS_PATIENCE: Duration = Duration::from_secs(2);

/// The projects for the backend prompt. They only save a lookup, so a call
/// starts without them when T3 Code does not give them in time.
async fn projects_for_prompt(t3: &dyn T3, patience: Duration) -> Option<Vec<ProjectRef>> {
    let started = std::time::Instant::now();
    let projects = tokio::time::timeout(patience, t3.list_projects()).await;
    let elapsed = started.elapsed().as_millis();
    match projects {
        Ok(Ok(projects)) => {
            t3voice_core::logln!("call projects: {} in {elapsed} ms", projects.len());
            Some(projects)
        }
        Ok(Err(error)) => {
            t3voice_core::logln!("call projects: failed in {elapsed} ms: {error}");
            None
        }
        Err(_) => {
            t3voice_core::logln!("call projects: not there after {elapsed} ms");
            None
        }
    }
}

/// Loads the local thread index off the async worker threads and renders the
/// compact Layer 1 silent briefing for GPT-Live along with its absolute
/// freshness deadline (so connection/mic setup cannot shift expiry).
#[cfg(test)]
async fn load_live_briefing(
    locale: Locale,
    store: Option<&IndexStore>,
    focus_projects: &[String],
    focus_line: Option<&str>,
    expected_summarizer_context: Option<&str>,
) -> (Option<String>, Option<std::time::Instant>) {
    let focus_projects = focus_projects.to_vec();
    let focus_line = focus_line.map(str::to_owned);
    let expected_context = expected_summarizer_context.map(str::to_owned);
    let (briefing, expires_at, _) = load_live_briefing_with_resolver(locale, store, move || {
        (
            focus_projects.clone(),
            focus_line.clone(),
            expected_context.clone(),
            (),
        )
    })
    .await;
    (briefing, expires_at)
}

/// Loads the local thread index and resolves `(focus_projects, focus_line,
/// expected_summarizer_context, extra)` from the same fresh memory snapshot
/// inside the blocking read so a concurrent memory refresh cannot mix old and
/// new state between the briefing and the backend prompt.
async fn load_live_briefing_with_resolver<T, F>(
    locale: Locale,
    store: Option<&IndexStore>,
    resolve: F,
) -> (Option<String>, Option<std::time::Instant>, T)
where
    T: Default + Send + 'static,
    F: FnOnce() -> (Vec<String>, Option<String>, Option<String>, T) + Send + 'static,
{
    let Some(store) = store.cloned() else {
        let (_, _, _, extra) = resolve();
        return (None, None, extra);
    };
    tokio::task::spawn_blocking(move || {
        let mut index = store.load();
        let (focus_projects, focus_line, expected_context, extra) = resolve();
        index.expire_cards_for_context(expected_context.as_deref());
        let loaded_at = std::time::Instant::now();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let briefing = index.format_live_briefing_for_locale_and_context_at(
            locale,
            &focus_projects,
            focus_line.as_deref(),
            expected_context.as_deref(),
            LIVE_BRIEFING_MAX_CHARS,
            now_secs,
        );
        let text = (!briefing.trim().is_empty()).then_some(briefing);
        let expires_at = text
            .as_ref()
            .and_then(|_| index.fresh_remaining_secs(now_secs))
            .map(|secs| loaded_at + Duration::from_secs(secs));
        (text, expires_at, extra)
    })
    .await
    .unwrap_or_else(|_| (None, None, T::default()))
}

/// The last `max` characters, for captions and status lines.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        text.to_string()
    } else {
        let skipped: String = text.chars().skip(count - max + 1).collect();
        format!("…{}", skipped.trim_start())
    }
}

const CAPTION_CHARS: usize = 140;

/// Counts a running call in whole seconds. The duration and the idle countdown
/// share its tick, so that together they wake the window once per second.
struct Clock {
    started: Instant,
    ticker: Interval,
    /// When the call ends unless somebody uses it.
    closes_at: Option<Instant>,
}

impl Clock {
    fn start() -> Self {
        let started = Instant::now();
        let second = Duration::from_secs(1);
        let mut ticker = interval_at(started + second, second);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            started,
            ticker,
            closes_at: None,
        }
    }

    fn show(&self, s: &mut Snapshot) {
        s.seconds = self.started.elapsed().as_secs();
        s.idle_warning = self.closes_at.is_some() && s.phase == CallPhase::Active;
        if let Some(at) = self.closes_at.filter(|_| s.idle_warning) {
            let left = at.saturating_duration_since(Instant::now());
            s.status_kind = StatusKind::IdleCountdown {
                seconds: crate::idle::remaining_seconds(left),
            };
            s.status = crate::idle::countdown_for(s.locale, left);
        }
    }
}

/// Resolves every second of a running call, and never without one.
async fn tick(clock: &mut Option<Clock>) {
    match clock {
        Some(clock) => {
            clock.ticker.tick().await;
        }
        None => std::future::pending().await,
    }
}

#[derive(Default)]
struct BackendTokens {
    input: u64,
    output: u64,
    cached: u64,
}

async fn run(mut commands: mpsc::UnboundedReceiver<Request>, snapshots: watch::Sender<Snapshot>) {
    let settings = Settings::from_env();
    let locale = settings.locale;
    snapshots.send_modify(|s| {
        s.locale = locale;
        s.status_kind = StatusKind::Ready;
        s.status = t(locale, "status.ready").into();
        s.t3 = t(locale, "t3_status.connecting").into();
    });
    let secrets: Arc<dyn SecretStore> = Arc::new(Keychain::new());
    let t3 = t3_client(&settings, secrets.clone());
    let (t3_connected_tx, mut t3_connected_rx) = mpsc::unbounded_channel::<bool>();
    tokio::spawn(connect_t3(
        t3.clone(),
        settings.all_tools,
        locale,
        snapshots.clone(),
        t3_connected_tx.clone(),
    ));

    let call_active = Arc::new(AtomicBool::new(false));
    let call_started = Arc::new(Notify::new());
    let profile = crate::profile::Profile::load();
    let memory_cache = Arc::new(crate::memory::MemoryCache::from_env(
        profile.focus_aliases.clone(),
    ));
    let memory_sync = crate::memory::MemorySyncCoordinator::with_call_signal(
        call_active.clone(),
        call_started.clone(),
    );
    let notion_settings =
        crate::memory::NotionSyncSettings::from_env(profile.notion_memory_page_id.as_deref());
    if notion_settings.page_id.is_none() {
        t3voice_core::logln!("memory: geen Notion-pagina ingesteld; alleen lokale memory.md");
    }
    let (memory_focus_tx, mut memory_focus_rx) = mpsc::unbounded_channel::<()>();
    let mut last_memory_sync = Instant::now();
    // Load local `memory.md` and run optional Notion sync in the background so
    // the first frame is never delayed and calls read from RAM in < 1 ms.
    memory_sync.trigger(
        memory_cache.clone(),
        notion_settings.clone(),
        secrets.clone(),
        true,
        Some(memory_focus_tx.clone()),
    );

    // Each outcome carries the shadow comparison's mark from when its sync
    // started (empty when the comparison is off).
    let (index_tx, mut index_rx) =
        mpsc::unbounded_channel::<(crate::index_sync::SyncOutcome, crate::core_shadow::SyncMark)>();
    let mut index_state = crate::index_sync::IndexState::default();
    let index_coordinator = crate::index_sync::IndexCoordinator::with_call_signal(
        call_active.clone(),
        call_started.clone(),
    );
    // Off unless enabled: then nothing is built and nothing is ever sent.
    // It ranks with the same focus and card-context resolver as live triage.
    let core_shadow = crate::core_shadow::ShadowRunner::from_settings(
        &settings.core_shadow,
        secrets.clone(),
        IndexStore::from_env(),
        call_context_resolver(&memory_cache, &settings),
    );
    if core_shadow.is_enabled() {
        t3voice_core::logln!("core-shadow: aan (alleen vergelijken, Voice blijft leidend)");
    }
    let mut index_tick = interval_at(
        Instant::now() + crate::index_sync::AGE_TICK,
        crate::index_sync::AGE_TICK,
    );
    index_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let spawn_index_sync =
        |t3: &Arc<T3Client>,
         settings: &Settings,
         secrets: &Arc<dyn SecretStore>,
         memory_cache: &Arc<crate::memory::MemoryCache>,
         index_tx: &mpsc::UnboundedSender<(
            crate::index_sync::SyncOutcome,
            crate::core_shadow::SyncMark,
        )>,
         snapshots: &watch::Sender<Snapshot>,
         index_state: &crate::index_sync::IndexState| {
            // Before the sync reads anything: a change after this point is
            // not in what it saves.
            let shadow_mark = core_shadow.sync_started();
            let now = Instant::now();
            let line = index_state.status_line_for(now, settings.locale);
            snapshots.send_modify(|s| {
                s.index = line;
                s.index_syncing = true;
            });
            let (
                coordinator,
                t3,
                api_base,
                summarizer_model,
                owner_name,
                locale,
                real_key_allowed,
                secrets,
                memory_cache,
                index_tx,
            ) = (
                index_coordinator.clone(),
                t3.clone(),
                settings.api_base.clone(),
                settings.summarizer_model.clone(),
                settings.owner_name.clone(),
                settings.locale,
                settings.sends_real_key(),
                secrets.clone(),
                memory_cache.clone(),
                index_tx.clone(),
            );
            tokio::spawn(async move {
                let disk_cache = memory_cache.clone();
                let _ = tokio::task::spawn_blocking(move || disk_cache.load_from_disk()).await;
                if coordinator.is_call_active() {
                    let _ =
                        index_tx.send((crate::index_sync::SyncOutcome::paused(None), shadow_mark));
                    return;
                }
                let focus_cache = memory_cache.clone();
                let focus_resolver: crate::index_sync::FocusProjectsResolver =
                    Arc::new(move || {
                        crate::index_sync::effective_focus_projects(&focus_cache.focus_projects())
                    });
                let memory_resolver: crate::index_sync::MemoryContextResolver =
                    Arc::new(move || memory_cache.backend_text());
                let outcome = coordinator
                    .run_sync(
                        t3,
                        crate::index_sync::SyncConfig {
                            api_base,
                            summarizer_model,
                            real_key_allowed,
                            secrets,
                            focus_resolver,
                            memory_resolver,
                            owner_name,
                            locale,
                        },
                    )
                    .await;
                let _ = index_tx.send((outcome, shadow_mark));
            });
        };

    let on_call_idle = |force_index_refresh: bool,
                        index_state: &mut crate::index_sync::IndexState,
                        last_memory_sync: &mut Instant| {
        sync_call_active(&call_active, &call_started, CallPhase::Idle);
        if memory_sync.resume_if_paused() {
            *last_memory_sync = Instant::now();
        }
        let should_sync = if force_index_refresh {
            index_state.t3_connected && index_state.request_refresh(false)
        } else {
            index_state.take_pending_refresh(false)
        };
        if should_sync {
            spawn_index_sync(
                &t3,
                &settings,
                &secrets,
                &memory_cache,
                &index_tx,
                &snapshots,
                index_state,
            );
        }
        index_coordinator.resume_if_paused();
    };

    let (call_tx, mut call_events) = mpsc::unbounded_channel::<CallEvent>();
    let mut call: Option<LiveCall> = None;
    let mut last_error: Option<String> = None;
    // Tool lines from the host stay on screen while any tool is still running.
    let mut running_tools: usize = 0;
    let mut backend_tokens = BackendTokens::default();
    let mut clock: Option<Clock> = None;
    let mut history = None;
    let mut ended_by = "service";

    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                let phase = snapshots.borrow().phase;
                let Some((command, context)) = command.admit(phase) else { continue };
                match (command, phase) {
                    (Command::ToggleCall, CallPhase::Idle) => {
                        last_error = None;
                        sync_call_active(&call_active, &call_started, CallPhase::Connecting);
                        snapshots.send_modify(|s| {
                            s.phase = CallPhase::Connecting;
                            s.status_kind = StatusKind::Connecting;
                            s.status = t(locale, "status.connecting_live").into();
                            s.user_caption.clear();
                            s.assistant_caption.clear();
                            s.seconds = 0;
                            s.muted = false;
                            s.thread = context.clone();
                        });
                        match openai_key(&settings, secrets.clone()).await {
                            Ok(key) => {
                                let triage_context_resolver =
                                    call_context_resolver(&memory_cache, &settings);
                                let index_store = IndexStore::from_env();
                                let decider: Arc<dyn Decider> =
                                    Arc::new(OpenAiDecider::new(key.clone(), settings.api_base.clone()));
                                let status = snapshots.clone();
                                let host =
                                    T3Host::new(
                                        t3.clone(),
                                        decider,
                                        HostPolicy {
                                            dry_run: settings.dry_run,
                                            all_tools: settings.all_tools,
                                        },
                                        move |line| {
                                            status.send_modify(|s| {
                                                if s.phase == CallPhase::Active {
                                                    s.status_kind = StatusKind::Tool;
                                                    s.status = line;
                                                }
                                            });
                                        },
                                    )
                                    .with_locale(locale)
                                    .with_index(index_store.clone(), Vec::new())
                                    .with_triage_context_resolver(triage_context_resolver);
                                let host = Arc::new(match core_shadow.mutation_hook() {
                                    Some(hook) => host.with_mutation_hook(hook),
                                    None => host,
                                });
                                // The delegated model can only use what it is offered, so a
                                // call without the T3 Code tools would be a call that can do nothing.
                                match host.tool_specs().await {
                                    Ok(mut tools) => {
                                        // Diagnostic switches for narrowing down a problem with the service.
                                        if let Some(limit) = std::env::var("T3VOICE_TOOL_LIMIT").ok().and_then(|v| v.parse().ok()) {
                                            tools.truncate(limit);
                                        }
                                        let live_prompt = with_thread_context(locale, &settings.owner_name, match std::env::var("T3VOICE_LIVE_PROMPT").as_deref() {
                                            Ok("plain") => plain_live_instructions(locale, &settings.owner_name),
                                            _ => live_instructions(locale, &settings.owner_name),
                                        }, context.as_ref());
                                        let projects = projects_for_prompt(t3.as_ref(), PROJECTS_PATIENCE).await;
                                        // Resolve memory, focus line, focus projects, and
                                        // expected summarizer context from ONE atomic
                                        // memory snapshot inside the blocking index read
                                        // (after async MCP setup), restricting private
                                        // memory and memory-derived focus to verified
                                        // OpenAI endpoints.
                                        let briefing_memory_cache = memory_cache.clone();
                                        let briefing_model = settings.summarizer_model.clone();
                                        let briefing_api_base = settings.api_base.clone();
                                        let briefing_real_key = settings.sends_real_key();
                                        let (
                                            initial_thinking,
                                            initial_thinking_expires_at,
                                            (memory_text, live_focus_line),
                                        ) = load_live_briefing_with_resolver(
                                            locale,
                                            index_store.as_ref(),
                                            move || {
                                                let (snap_mem, snap_focus_line, snap_focus) =
                                                    briefing_memory_cache.snapshot_for_call();
                                                let focus = focus_projects_for_trust(
                                                    briefing_real_key,
                                                    &snap_focus,
                                                );
                                                let memory_text = memory_for_trust(
                                                    briefing_real_key,
                                                    snap_mem.clone(),
                                                );
                                                let focus_line = memory_for_trust(
                                                    briefing_real_key,
                                                    snap_focus_line,
                                                );
                                                let ctx =
                                                    crate::index_sync::summarizer_context_key(
                                                        &briefing_api_base,
                                                        briefing_real_key,
                                                        &briefing_model,
                                                        locale,
                                                        snap_mem,
                                                    );
                                                (
                                                    focus,
                                                    focus_line.clone(),
                                                    Some(ctx),
                                                    (memory_text, focus_line),
                                                )
                                            },
                                        )
                                        .await;
                                        t3voice_core::logln!(
                                            "call start: locale={} backend={} summarizer={} service_tier={} tools={} briefing_chars={} memory_chars={} memory_focus={}",
                                            locale.code(),
                                            settings.backend_model,
                                            settings.summarizer_model,
                                            settings.service_tier.as_deref().unwrap_or("none"),
                                            tools.len(),
                                            initial_thinking.as_deref().map_or(0, |b| b.chars().count()),
                                            memory_text.as_deref().map_or(0, |t| t.chars().count()),
                                            live_focus_line.is_some(),
                                        );
                                        running_tools = 0;
                                        backend_tokens = BackendTokens::default();
                                        ended_by = "service";
                                        history = crate::history::History::start(context.as_ref(), locale.code());
                                        call = Some(LiveCall::start(
                                            &tokio::runtime::Handle::current(),
                                            LiveConfig {
                                                api_key: key,
                                                url: settings.live_url.clone(),
                                                model: t3voice_live::DEFAULT_MODEL.into(),
                                                voice: t3voice_live::DEFAULT_VOICE.into(),
                                                instructions: live_prompt,
                                                greeting: Some(
                                                    settings.opening.clone().unwrap_or_else(|| {
                                                        live_greeting(locale, &settings.owner_name)
                                                    }),
                                                ),
                                                initial_thinking,
                                                initial_thinking_expires_at,
                                                audio: settings.audio,
                                                idle: crate::idle::from_env_for(locale),
                                                locale,
                                                backend: Backend {
                                                    model: settings.backend_model.clone(),
                                                    instructions: with_thread_context(
                                                        locale,
                                                        &settings.owner_name,
                                                        backend_instructions_with_memory_for(
                                                            locale,
                                                            &settings.owner_name,
                                                            projects.as_deref(),
                                                            memory_text.as_deref(),
                                                        ),
                                                        context.as_ref(),
                                                    ),
                                                    tools,
                                                    reasoning_effort: settings.backend_effort.clone(),
                                                    service_tier: settings.service_tier.clone(),
                                                },
                                            },
                                            host as Arc<dyn ToolHost>,
                                            call_tx.clone(),
                                        ));
                                    }
                                    Err(error) => {
                                        let detail = tail(&error.display_for(locale), 70);
                                        snapshots.send_modify(|s| {
                                            s.phase = CallPhase::Idle;
                                            s.status_kind = StatusKind::StoppedError;
                                            s.status = tf(
                                                locale,
                                                "status.tools_unavailable",
                                                &[("detail", &detail)],
                                            );
                                        });
                                        on_call_idle(false, &mut index_state, &mut last_memory_sync);
                                    }
                                }
                            }
                            Err(message) => {
                                snapshots.send_modify(|s| {
                                    s.phase = CallPhase::Idle;
                                    s.status_kind = StatusKind::StoppedError;
                                    s.status = message;
                                });
                                on_call_idle(false, &mut index_state, &mut last_memory_sync);
                            }
                        }
                    }
                    (
                        Command::ToggleCall | Command::EndCall,
                        CallPhase::Connecting | CallPhase::Active,
                    ) => {
                        ended_by = "user";
                        snapshots.send_modify(|s| {
                            s.phase = CallPhase::Ending;
                            s.idle_warning = false;
                            s.status_kind = StatusKind::Ending;
                            s.status = t(locale, "status.ending").into();
                        });
                        if let Some(call) = &call {
                            call.stop();
                        }
                    }
                    (Command::ToggleCall, CallPhase::Ending)
                    | (Command::EndCall, CallPhase::Idle | CallPhase::Ending) => {}
                    (
                        command @ (Command::ToggleMute | Command::SetMuted(_)),
                        CallPhase::Connecting | CallPhase::Active,
                    ) => {
                        if let Some(call) = &call {
                            let muted = match command {
                                Command::SetMuted(muted) => muted,
                                _ => !snapshots.borrow().muted,
                            };
                            call.set_muted(muted);
                            snapshots.send_modify(|s| s.muted = muted);
                        }
                    }
                    (
                        Command::ToggleMute | Command::SetMuted(_),
                        CallPhase::Idle | CallPhase::Ending,
                    ) => {}
                    (Command::Interrupt, _) => {
                        if let Some(call) = &call {
                            call.interrupt();
                        }
                    }
                    (Command::LoginT3, _) => {
                        snapshots.send_modify(|s| {
                            s.t3 = t(locale, "t3_status.approve_browser").into();
                        });
                        let (t3, snapshots, all_tools, connected_tx) = (
                            t3.clone(),
                            snapshots.clone(),
                            settings.all_tools,
                            t3_connected_tx.clone(),
                        );
                        tokio::spawn(async move {
                            match t3.login(true, &|_url| {}).await {
                                Ok(()) => connect_t3(t3, all_tools, locale, snapshots, connected_tx).await,
                                Err(error) => {
                                    let detail = tail(&error.display_for(locale), 80);
                                    snapshots.send_modify(|s| {
                                        s.t3 = tf(locale, "t3_status.error", &[("detail", &detail)]);
                                        s.t3_needs_login = true;
                                    });
                                }
                            }
                        });
                    }
                    (Command::RefreshIndex, phase) => {
                        let active = phase.is_active_call();
                        if !active {
                            last_memory_sync = Instant::now();
                        }
                        memory_sync.trigger(
                            memory_cache.clone(),
                            notion_settings.clone(),
                            secrets.clone(),
                            true,
                            Some(memory_focus_tx.clone()),
                        );
                        if index_state.request_refresh(active) {
                            spawn_index_sync(
                                &t3,
                                &settings,
                                &secrets,
                                &memory_cache,
                                &index_tx,
                                &snapshots,
                                &index_state,
                            );
                        }
                    }
                }
            }
            Some(connected) = t3_connected_rx.recv() => {
                let active = snapshots.borrow().phase.is_active_call();
                if connected {
                    if index_state.on_t3_connected(active) {
                        spawn_index_sync(
                            &t3,
                            &settings,
                            &secrets,
                            &memory_cache,
                            &index_tx,
                            &snapshots,
                            &index_state,
                        );
                    }
                } else {
                    index_state.on_t3_disconnected();
                }
            }
            Some((outcome, shadow_mark)) = index_rx.recv() => {
                let now = Instant::now();
                let active = snapshots.borrow().phase.is_active_call();
                if outcome.error.is_none() && !outcome.paused && outcome.count.is_some() {
                    core_shadow.after_index_refresh(shadow_mark);
                }
                let run_queued = index_state.on_finished(outcome, now);
                if run_queued && !active && index_state.request_refresh(false) {
                    spawn_index_sync(
                        &t3,
                        &settings,
                        &secrets,
                        &memory_cache,
                        &index_tx,
                        &snapshots,
                        &index_state,
                    );
                } else {
                    let line = index_state.status_line_for(now, locale);
                    snapshots.send_modify(|s| {
                        s.index = line;
                        s.index_syncing = index_state.syncing;
                    });
                }
            }
            Some(()) = memory_focus_rx.recv() => {
                let active = snapshots.borrow().phase.is_active_call();
                if index_state.request_refresh(active) {
                    spawn_index_sync(
                        &t3,
                        &settings,
                        &secrets,
                        &memory_cache,
                        &index_tx,
                        &snapshots,
                        &index_state,
                    );
                }
            }
            _ = index_tick.tick() => {
                let now = Instant::now();
                let active = snapshots.borrow().phase.is_active_call();
                if now.saturating_duration_since(last_memory_sync)
                    >= crate::memory::PERIODIC_SYNC_INTERVAL
                {
                    if !active {
                        last_memory_sync = now;
                    }
                    memory_sync.trigger(
                        memory_cache.clone(),
                        notion_settings.clone(),
                        secrets.clone(),
                        false,
                        Some(memory_focus_tx.clone()),
                    );
                }
                if index_state.periodic_due(now, active) {
                    if index_state.request_refresh(false) {
                        spawn_index_sync(
                            &t3,
                            &settings,
                            &secrets,
                            &memory_cache,
                            &index_tx,
                            &snapshots,
                            &index_state,
                        );
                    }
                } else {
                    if active && index_state.periodic_due(now, false) {
                        index_state.pending_refresh = true;
                    }
                    if index_state.last_synced.is_some() && !index_state.syncing {
                        let line = index_state.status_line_for(now, locale);
                        if snapshots.borrow().index != line {
                            snapshots.send_modify(|s| s.index = line);
                        }
                    }
                }
            }
            () = tick(&mut clock) => {
                if let Some(clock) = &clock {
                    snapshots.send_modify(|s| clock.show(s));
                }
            }
            event = call_events.recv() => {
                let Some(event) = event else { break };
                if let Some(record) = history.as_mut() {
                    record.observe(&event);
                }
                match event {
                    CallEvent::Connecting => {}
                    CallEvent::Started { .. } => {
                        clock = Some(Clock::start());
                        snapshots.send_modify(|s| {
                            // A stop requested while connecting stays in `Ending`.
                            if s.phase == CallPhase::Connecting {
                                s.phase = CallPhase::Active;
                                s.status_kind = StatusKind::Listening;
                                s.status = t(locale, "status.listening").into();
                            }
                        });
                    }
                    CallEvent::Transcript(fragment) => snapshots.send_modify(|s| {
                        let caption = match fragment.speaker {
                            Speaker::User => &mut s.user_caption,
                            Speaker::Assistant => &mut s.assistant_caption,
                        };
                        caption.push_str(&fragment.text);
                        *caption = tail(caption, CAPTION_CHARS);
                    }),
                    CallEvent::Speaking(speaking) => snapshots.send_modify(|s| {
                        // The countdown stays in view while the warning is spoken.
                        if s.phase == CallPhase::Active && running_tools == 0 && !s.idle_warning {
                            if speaking {
                                s.status_kind = StatusKind::Speaking;
                                s.status = t(locale, "status.speaking").into();
                            } else {
                                s.status_kind = StatusKind::Listening;
                                s.status = t(locale, "status.listening").into();
                            }
                        }
                    }),
                    CallEvent::Delegated { .. } => snapshots.send_modify(|s| {
                        if s.phase == CallPhase::Active && running_tools == 0 {
                            s.status_kind = StatusKind::Working;
                            s.status = t(locale, "status.working").into();
                        }
                    }),
                    CallEvent::ToolStarted { .. } => running_tools += 1,
                    CallEvent::ToolFinished { .. } => {
                        running_tools = running_tools.saturating_sub(1);
                        if running_tools == 0 {
                            snapshots.send_modify(|s| {
                                if s.phase == CallPhase::Active {
                                    s.status_kind = StatusKind::Formulating;
                                    s.status = t(locale, "status.formulating").into();
                                }
                            });
                        }
                    }
                    CallEvent::BackendUsage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                    } => {
                        backend_tokens.input += input_tokens;
                        backend_tokens.output += output_tokens;
                        backend_tokens.cached += cached_tokens;
                    }
                    // The window counts for itself; the final total comes with `Closed`.
                    CallEvent::Usage { .. } => {}
                    CallEvent::IdleWarning { closes_in } => {
                        if let Some(clock) = &mut clock {
                            clock.closes_at = Some(Instant::now() + closes_in);
                            snapshots.send_modify(|s| clock.show(s));
                        }
                    }
                    CallEvent::IdleCancelled => {
                        if let Some(clock) = &mut clock {
                            clock.closes_at = None;
                        }
                        snapshots.send_modify(|s| {
                            if std::mem::take(&mut s.idle_warning) {
                                s.status_kind = StatusKind::Listening;
                                s.status = t(locale, "status.listening").into();
                            }
                        });
                    }
                    CallEvent::IdleClosing => snapshots.send_modify(|s| {
                        if s.phase == CallPhase::Active {
                            ended_by = "idle";
                            s.phase = CallPhase::Ending;
                            s.status_kind = StatusKind::EndingIdle;
                            s.status = t(locale, "status.ending_idle").into();
                            s.idle_warning = false;
                        }
                    }),
                    CallEvent::Error(message) => {
                        t3voice_core::logln!(
                            "call error: {}",
                            t3voice_core::redact::redact_text(&message)
                        );
                        last_error = Some(tail(&message, 90));
                    }
                    CallEvent::Closed {
                        reason,
                        seconds,
                        confirmed,
                    } => {
                        let audio = call.as_ref().map(LiveCall::audio_stats).unwrap_or_default();
                        if let Some(record) = history.take() {
                            record.finish(seconds, ended_by, confirmed, audio.underruns);
                        }
                        call = None;
                        clock = None;
                        t3voice_core::logln!(
                            "call closed: reason={reason} ended_by={ended_by} seconds={seconds:?} confirmed={confirmed} \
                             backend_tokens_in={} backend_tokens_out={} backend_tokens_cached={} \
                             underruns={} max_audio_gap_ms={} prebuffer_ms={} barge_in_local={} barge_in_transcript={}",
                            backend_tokens.input,
                            backend_tokens.output,
                            backend_tokens.cached,
                            audio.underruns,
                            audio.max_audio_gap_ms,
                            audio.prebuffer_ms,
                            audio.local_barge_ins,
                            audio.transcript_barge_ins,
                        );
                        let error = last_error.take();
                        snapshots.send_modify(|s| {
                            let requested = s.phase == CallPhase::Ending;
                            s.phase = CallPhase::Idle;
                            s.idle_warning = false;
                            if let Some(seconds) = seconds {
                                s.seconds = seconds;
                            }
                            let (kind, text) = match error {
                                Some(error) if !requested || !confirmed => (
                                    StatusKind::StoppedError,
                                    tf(locale, "status.stopped_error", &[("error", &error)]),
                                ),
                                _ if requested && ended_by == "idle" => (
                                    StatusKind::EndedIdle,
                                    crate::idle::ended(locale).into(),
                                ),
                                _ if requested => {
                                    (StatusKind::Ended, t(locale, "status.ended").into())
                                }
                                _ => (
                                    StatusKind::StoppedError,
                                    tf(locale, "status.stopped_reason", &[("reason", &reason)]),
                                ),
                            };
                            s.status_kind = kind;
                            s.status = text;
                        });
                        on_call_idle(true, &mut index_state, &mut last_memory_sync);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(live_url: &str, api_base: &str) -> Settings {
        Settings {
            live_url: live_url.into(),
            api_base: api_base.into(),
            t3_endpoint: t3voice_t3::DEFAULT_ENDPOINT.into(),
            audio: AudioMode::Null,
            dry_run: true,
            all_tools: false,
            backend_model: t3voice_live::DEFAULT_BACKEND_MODEL.into(),
            summarizer_model: t3voice_live::DEFAULT_SUMMARIZER_MODEL.into(),
            service_tier: Some(t3voice_live::DEFAULT_SERVICE_TIER.into()),
            backend_effort: None,
            opening: None,
            core_shadow: crate::core_shadow::CoreShadowSettings::default(),
            owner_name: t3voice_core::OwnerName::default(),
            locale: Locale::Nl,
        }
    }

    #[test]
    fn service_tier_defaults_to_priority_and_respects_overrides() {
        assert_eq!(t3voice_live::DEFAULT_BACKEND_MODEL, "gpt-6.2-sol");
        assert_eq!(t3voice_live::DEFAULT_SERVICE_TIER, "priority");
        assert_eq!(parse_service_tier(None).as_deref(), Some("priority"));
        assert_eq!(parse_service_tier(Some("")), None);
        assert_eq!(parse_service_tier(Some("   ")), None);
        assert_eq!(parse_service_tier(Some("none")), None);
        assert_eq!(parse_service_tier(Some("NONE")), None);
        assert_eq!(
            parse_service_tier(Some("default")).as_deref(),
            Some("default")
        );
        assert_eq!(parse_service_tier(Some(" flex ")).as_deref(), Some("flex"));
        assert_eq!(
            parse_service_tier(Some("priority")).as_deref(),
            Some("priority")
        );
    }

    #[test]
    fn real_key_only_goes_to_openai() {
        assert!(
            settings(
                "wss://api.openai.com/v1/live/sessions",
                "https://api.openai.com"
            )
            .sends_real_key()
        );
        for (live, base) in [
            (
                "ws://127.0.0.1:9000/v1/live/sessions",
                "https://api.openai.com",
            ),
            (
                "wss://api.openai.com/v1/live/sessions",
                "http://127.0.0.1:9001",
            ),
            (
                "wss://api.openai.com.evil.test/v1/live/sessions",
                "https://api.openai.com",
            ),
            (
                "wss://evil.test/?x=api.openai.com",
                "https://api.openai.com",
            ),
            (
                "wss://api.openai.com@evil.test/v1",
                "https://api.openai.com",
            ),
        ] {
            let s = settings(live, base);
            assert!(!s.sends_real_key(), "{live} {base}");
            assert_eq!(
                call_memory_for_settings(&s, Some("Privé geheugen".into())),
                None,
                "private call memory must not leave for {live} / {base}"
            );
            assert!(
                !call_focus_projects_for_settings(&s, &["SecretFocusProject".into()])
                    .iter()
                    .any(|p| p == "SecretFocusProject"),
                "memory-derived focus projects must not leave for {live} / {base}"
            );
        }
        let openai = settings(
            "wss://api.openai.com/v1/live/sessions",
            "https://api.openai.com",
        );
        assert_eq!(
            call_memory_for_settings(&openai, Some("Privé geheugen".into())),
            Some("Privé geheugen".into())
        );
        assert!(
            call_focus_projects_for_settings(&openai, &["tidewater".into()])
                .iter()
                .any(|p| p == "tidewater")
        );
    }

    #[tokio::test]
    async fn mock_endpoints_never_read_the_keychain() {
        struct Panics;
        impl SecretStore for Panics {
            fn get(&self, _: &str) -> t3voice_core::Result<Option<String>> {
                panic!("keychain must not be read for a mock endpoint")
            }
            fn set(&self, _: &str, _: &str) -> t3voice_core::Result<()> {
                unreachable!()
            }
            fn delete(&self, _: &str) -> t3voice_core::Result<()> {
                unreachable!()
            }
        }
        let key = openai_key(
            &settings("ws://127.0.0.1:1/x", "http://127.0.0.1:1"),
            Arc::new(Panics),
        )
        .await;
        assert_eq!(key.as_deref(), Ok(MOCK_KEY));
    }

    struct FakeT3(Option<t3voice_core::Result<Vec<ProjectRef>>>);

    #[async_trait::async_trait]
    impl T3 for FakeT3 {
        async fn list_projects(&self) -> t3voice_core::Result<Vec<ProjectRef>> {
            match &self.0 {
                Some(result) => result.clone(),
                None => std::future::pending().await,
            }
        }
        async fn connect(&self) -> t3voice_core::Result<t3voice_core::T3Info> {
            unreachable!()
        }
        async fn list_threads(
            &self,
            _: Option<&str>,
            _: usize,
        ) -> t3voice_core::Result<Vec<t3voice_core::ThreadRef>> {
            unreachable!()
        }
        async fn read_thread(&self, _: &str) -> t3voice_core::Result<t3voice_core::ThreadDigest> {
            unreachable!()
        }
        async fn start_thread(
            &self,
            _: &str,
            _: &str,
        ) -> t3voice_core::Result<t3voice_core::ThreadRef> {
            unreachable!()
        }
        async fn send_to_thread(&self, _: &str, _: &str) -> t3voice_core::Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_missing_project_list_never_holds_up_a_call() {
        let patience = Duration::from_millis(20);
        let listed = FakeT3(Some(Ok(Vec::new())));
        assert_eq!(projects_for_prompt(&listed, patience).await, Some(vec![]));
        for broken in [FakeT3(Some(Err(Error::Network("x".into())))), FakeT3(None)] {
            assert_eq!(projects_for_prompt(&broken, patience).await, None);
        }
    }

    #[test]
    fn the_status_says_when_the_microphone_is_off() {
        let line = |locale: Locale, phase, muted, status_kind, status: &str| {
            Snapshot {
                locale,
                phase,
                muted,
                status_kind,
                status: status.into(),
                ..Snapshot::default()
            }
            .status_line()
        };
        assert_eq!(
            line(
                Locale::Nl,
                CallPhase::Active,
                false,
                StatusKind::Listening,
                "Luistert"
            ),
            "Luistert"
        );
        assert_eq!(
            line(
                Locale::Nl,
                CallPhase::Active,
                true,
                StatusKind::Listening,
                "Luistert"
            ),
            "Microfoon uit"
        );
        assert_eq!(
            line(
                Locale::Nl,
                CallPhase::Active,
                true,
                StatusKind::Speaking,
                "Spreekt"
            ),
            "Microfoon uit · Spreekt"
        );
        assert_eq!(
            line(
                Locale::Nl,
                CallPhase::Idle,
                true,
                StatusKind::Ready,
                "Klaar"
            ),
            "Klaar"
        );
        assert_eq!(
            line(
                Locale::En,
                CallPhase::Active,
                true,
                StatusKind::Listening,
                "Listening"
            ),
            "Mic off"
        );
        assert_eq!(
            line(
                Locale::En,
                CallPhase::Active,
                true,
                StatusKind::Speaking,
                "Speaking"
            ),
            "Mic off · Speaking"
        );
    }

    #[test]
    fn tail_keeps_the_end_and_respects_char_boundaries() {
        assert_eq!(tail("kort", 10), "kort");
        let long = "één twee drie vier vijf zes zeven";
        let cut = tail(long, 12);
        assert!(cut.starts_with('…') && cut.ends_with("zeven"));
        assert!(cut.chars().count() <= 12);
    }

    #[tokio::test]
    async fn live_briefing_loads_from_index_store_and_stays_under_token_limit() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use t3voice_t3::{CACHE_VERSION, IndexedThread, ThreadIndex};

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "t3voice-engine-briefing-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let store = IndexStore::new(dir.join("thread-index.json"));

        assert_eq!(
            load_live_briefing(Locale::Nl, None, &[], None, None).await,
            (None, None)
        );
        assert_eq!(
            load_live_briefing(Locale::Nl, Some(&store), &[], None, None).await,
            (None, None)
        );

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(now),
            threads: Vec::new(),
        };
        for i in 0..70 {
            index.threads.push(IndexedThread {
                pinned: None,
                thread_id: format!("thr-{i:03}"),
                project_id: Some("p1".into()),
                project_name: Some("T3 Voice".into()),
                title: format!("Taak nummer {i} met uitgebreide beschrijving"),
                status: if i < 3 { "waiting" } else { "running" }.into(),
                updated_at: format!("2026-12-17T10:{:02}:00Z", i % 60),
                last_read_updated_at: Some(format!("2026-12-17T10:{:02}:00Z", i % 60)),
                waiting_for_input: i < 3,
                pending_question: (i < 3).then(|| format!("Keuze nodig voor taak {i}?")),
                latest_run_status: None,
                pull_requests: Vec::new(),
                last_message_snippet: Some(format!("Voortgang van taak {i}")),
                card: None,
            });
        }
        store.save(&index).unwrap();

        let (briefing, expires_at) =
            load_live_briefing(Locale::Nl, Some(&store), &["T3 Voice".into()], None, None).await;
        let briefing = briefing.expect("non-empty briefing");
        let remaining = expires_at
            .expect("fresh briefing has deadline")
            .saturating_duration_since(std::time::Instant::now());
        assert!(remaining <= Duration::from_secs(600) && !remaining.is_zero());
        assert!(briefing.contains("70 open") && briefing.contains("wacht: 3"));
        let tokens = t3voice_live::estimated_tokens(&briefing);
        assert!(
            tokens <= t3voice_live::APPEND_TOKEN_BUDGET && briefing.len() <= 500,
            "briefing estimated tokens = {tokens}, bytes = {}\n{briefing}",
            briefing.len()
        );
        assert_eq!(
            t3voice_live::fit_single_append(&briefing, t3voice_live::APPEND_TOKEN_BUDGET),
            briefing,
            "live briefing must pass Session's single-append cap untouched"
        );

        // Regression: 5 Japanese waiting threads must never lose rows silently
        // when passed through Session's single-append cap.
        let jp_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(now),
            threads: (1..=5)
                .map(|i| IndexedThread {
                    pinned: None,
                    thread_id: format!("jp-{i}"),
                    project_id: Some("p-jp".into()),
                    project_name: Some("日本語プロジェクト".into()),
                    title: format!("日本語の長いタイトル番号{i}テスト"),
                    status: "waiting".into(),
                    updated_at: format!("2026-12-17T10:0{i}:00Z"),
                    last_read_updated_at: Some(format!("2026-12-17T10:0{i}:00Z")),
                    waiting_for_input: true,
                    pending_question: Some(format!("質問内容の確認をお願いします番号{i}")),
                    latest_run_status: None,
                    pull_requests: Vec::new(),
                    last_message_snippet: None,
                    card: None,
                })
                .collect(),
        };
        store.save(&jp_index).unwrap();
        let (jp_briefing, _) = load_live_briefing(Locale::Nl, Some(&store), &[], None, None).await;
        let jp_briefing = jp_briefing.expect("non-empty Japanese briefing");
        assert!(jp_briefing.len() <= 500);
        assert_eq!(
            t3voice_live::fit_single_append(&jp_briefing, t3voice_live::APPEND_TOKEN_BUDGET),
            jp_briefing,
            "Japanese briefing must never be silently truncated by Session"
        );
        let jp_rows = jp_briefing
            .lines()
            .filter(|line| line.starts_with("- "))
            .count();
        assert!(
            jp_rows == 5 || jp_briefing.contains(&format!("(+{} meer)", 5 - jp_rows)),
            "expected all 5 rows or explicit omission marker:\n{jp_briefing}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn call_active_flag_tracks_non_idle_phases() {
        let flag = AtomicBool::new(false);
        let notify = Notify::new();
        for (phase, expected) in [
            (CallPhase::Idle, false),
            (CallPhase::Connecting, true),
            (CallPhase::Active, true),
            (CallPhase::Ending, true),
            (CallPhase::Idle, false),
        ] {
            assert_eq!(phase.is_active_call(), expected);
            sync_call_active(&flag, &notify, phase);
            assert_eq!(flag.load(Ordering::SeqCst), expected);
        }
    }
}
